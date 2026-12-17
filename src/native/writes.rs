use super::changes::{Batch, FileChange, checked_path};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
};

const MAX_TEXT_PREVIEW: u64 = 1024 * 1024;
const HASH_CHUNK: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::native) struct FileId {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::native) struct LocationKey(String);

impl LocationKey {
    fn from_resolved(abs: &Path) -> Self {
        let mut raw = abs.to_string_lossy().into_owned();
        if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
            raw = format!(r"\\{stripped}");
        } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            raw = stripped.to_owned();
        }
        let normalized = raw.replace('\\', "/");
        #[cfg(windows)]
        let normalized = normalized.to_lowercase();
        Self(normalized)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum Version {
    Absent,
    Present {
        id: FileId,
        sha256: [u8; 32],
        len: u64,
        text: Option<String>,
    },
}

impl Version {
    fn text_preview(&self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Present {
                text: Some(text), ..
            } => Some(text.clone()),
            Self::Present {
                text: None, len, ..
            } => Some(format!("<non-UTF-8 or >1 MiB file, {len} bytes>")),
        }
    }

    fn matches_expected_text(&self, expected: &Option<String>) -> bool {
        match (self, expected) {
            (Self::Absent, None) => true,
            (
                Self::Present {
                    text: Some(actual), ..
                },
                Some(want),
            ) => actual == want,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct Conflict {
    pub path: PathBuf,
    pub base: Option<String>,
    pub current: Option<String>,
    pub proposed: Option<String>,
    pub detail: String,
}

impl Conflict {
    pub(in crate::native) fn new(
        path: &Path,
        base: Option<String>,
        current: Option<String>,
        proposed: Option<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            base,
            current,
            proposed,
            detail: detail.into(),
        }
    }

    #[allow(dead_code)]
    pub(in crate::native) fn three_way_preview(&self) -> String {
        let fmt_opt = |value: &Option<String>| match value {
            Some(text) if text.is_empty() => tr!("(пустой файл)", "(empty file)").to_owned(),
            Some(text) => text.chars().take(4_000).collect(),
            None => tr!("(файл отсутствует)", "(file absent)").to_owned(),
        };
        trf!(
            "Конфликт версий: {}\n{}\n\n=== Основа (при чтении) ===\n{}\n\n=== Текущая версия на диске ===\n{}\n\n=== Предлагаемая правка ===\n{}",
            "Version conflict: {}\n{}\n\n=== Base (when read) ===\n{}\n\n=== Current version on disk ===\n{}\n\n=== Proposed edit ===\n{}",
            self.path.display(),
            self.detail,
            fmt_opt(&self.base),
            fmt_opt(&self.current),
            fmt_opt(&self.proposed)
        )
    }
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} ({})",
            tr!("Конфликт версий", "Version conflict"),
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for Conflict {}

#[cfg(windows)]
fn file_id_from_file(file: &fs::File) -> Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    ensure!(ok != 0, "Could not read Windows file identity");
    let inode = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Ok(FileId {
        device: info.dwVolumeSerialNumber as u64,
        inode,
    })
}

#[cfg(unix)]
fn file_id_from_file(file: &fs::File) -> Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(FileId {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

/// Resolves `rel` under `root`, rejecting protected paths and links/junctions on any component,
/// and canonicalizes the deepest existing ancestor so case and short-name aliases resolve stably.
fn resolve_location(root: &Path, rel: &Path) -> Result<(PathBuf, LocationKey)> {
    let canon_root = root.canonicalize()?;
    let abs = checked_path(&canon_root, rel)?;
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = existing
        .canonicalize()
        .unwrap_or_else(|_| existing.to_path_buf());
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    let key = LocationKey::from_resolved(&resolved);
    Ok((abs, key))
}

fn inspect_file(path: &Path) -> Result<Version> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !crate::safe_files::is_link(&meta),
                "Expected a regular file"
            );
            let mut file = fs::File::open(path)?;
            let id = file_id_from_file(&file)?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; HASH_CHUNK];
            let mut total: u64 = 0;
            let mut preview_bytes: Option<Vec<u8>> = Some(Vec::new());
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                hasher.update(slice);
                total = total.saturating_add(n as u64);
                if let Some(collected) = &mut preview_bytes {
                    if total <= MAX_TEXT_PREVIEW && !slice.contains(&0) {
                        collected.extend_from_slice(slice);
                    } else {
                        preview_bytes = None;
                    }
                }
            }
            let sha256: [u8; 32] = hasher.finalize().into();
            let text = preview_bytes.and_then(|bytes| String::from_utf8(bytes).ok());
            Ok(Version::Present {
                id,
                sha256,
                len: total,
                text,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Version::Absent),
        Err(error) => Err(error.into()),
    }
}

/// Captures per-tab read-time (or prepare-time if unread) file versions so stale writes are stopped
/// before the first file mutation.
#[derive(Clone, Debug, Default)]
pub(in crate::native) struct Baseline {
    by_location: HashMap<LocationKey, Version>,
    by_object: HashMap<FileId, Version>,
}

impl Baseline {
    /// Records the current version (absence, OS file identity, and full-file SHA-256) of `rel`.
    pub(in crate::native) fn remember(&mut self, root: &Path, rel: &Path) -> Result<()> {
        let (abs, loc) = resolve_location(root, rel)?;
        let version = inspect_file(&abs)?;
        self.insert_version(loc, version);
        Ok(())
    }

    /// Records the version of `rel` ONLY if neither its location nor its current OS file identity
    /// has already been recorded in this baseline (used at prepare time for unread files so a
    /// read-time baseline is never overwritten at confirmation time).
    pub(in crate::native) fn remember_if_absent(&mut self, root: &Path, rel: &Path) -> Result<()> {
        let (abs, loc) = resolve_location(root, rel)?;
        if self.by_location.contains_key(&loc) {
            return Ok(());
        }
        let version = inspect_file(&abs)?;
        if let Version::Present { id, .. } = &version
            && self.by_object.contains_key(id)
        {
            return Ok(());
        }
        self.insert_version(loc, version);
        Ok(())
    }

    /// Updates the baseline with the post-write versions of all files in an applied batch.
    pub(in crate::native) fn record_batch_after(&mut self, batch: &Batch) -> Result<()> {
        for file in batch.files() {
            self.remember(batch.root(), &file.path)?;
        }
        Ok(())
    }

    pub(in crate::native) fn clear(&mut self) {
        self.by_location.clear();
        self.by_object.clear();
    }

    pub(in crate::native) fn merge_missing_from(&mut self, other: &Baseline) {
        for (loc, ver) in &other.by_location {
            self.by_location
                .entry(loc.clone())
                .or_insert_with(|| ver.clone());
        }
        for (id, ver) in &other.by_object {
            self.by_object.entry(*id).or_insert_with(|| ver.clone());
        }
    }

    /// Returns relative display paths from `modified` that intersect files tracked in this baseline.
    pub(in crate::native) fn intersects_locations(&self, modified: &[LocationKey]) -> bool {
        modified
            .iter()
            .any(|loc| self.by_location.contains_key(loc))
    }

    fn insert_version(&mut self, loc: LocationKey, version: Version) {
        if let Version::Present { id, .. } = &version {
            self.by_object.insert(*id, version.clone());
        }
        self.by_location.insert(loc, version);
    }

    fn expected(&self, loc: &LocationKey, current: &Version) -> Option<&Version> {
        if let Some(found) = self.by_location.get(loc) {
            return Some(found);
        }
        if let Version::Present { id, .. } = current {
            return self.by_object.get(id);
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum Scope {
    #[allow(dead_code)]
    Tree(PathBuf),
    Global,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NormalizedScope {
    Tree(LocationKey),
    Global,
}

fn trim_trailing_slash(s: &str) -> &str {
    if s.len() > 1 && !(s.len() == 3 && s.as_bytes()[1] == b':' && s.as_bytes()[2] == b'/') {
        s.trim_end_matches('/')
    } else {
        s
    }
}

fn is_same_or_descendant(parent: &LocationKey, child: &LocationKey) -> bool {
    let p = trim_trailing_slash(&parent.0);
    let c = trim_trailing_slash(&child.0);
    if c == p {
        return true;
    }
    if p.ends_with('/') {
        c.starts_with(p)
    } else {
        c.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
    }
}

fn scopes_conflict(a: &NormalizedScope, b: &NormalizedScope) -> bool {
    match (a, b) {
        (NormalizedScope::Global, _) | (_, NormalizedScope::Global) => true,
        (NormalizedScope::Tree(pa), NormalizedScope::Tree(pb)) => {
            is_same_or_descendant(pa, pb) || is_same_or_descendant(pb, pa)
        }
    }
}

fn location_conflicts_scope(loc: &LocationKey, scope: &NormalizedScope) -> bool {
    match scope {
        NormalizedScope::Global => true,
        NormalizedScope::Tree(dir) => {
            is_same_or_descendant(dir, loc) || is_same_or_descendant(loc, dir)
        }
    }
}

fn normalize_scope(scope: Scope) -> Result<NormalizedScope> {
    match scope {
        Scope::Global => Ok(NormalizedScope::Global),
        Scope::Tree(path) => {
            let mut existing = path.as_path();
            let mut suffix: Vec<std::ffi::OsString> = Vec::new();
            while !existing.exists() {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
            let mut resolved = existing
                .canonicalize()
                .unwrap_or_else(|_| existing.to_path_buf());
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            Ok(NormalizedScope::Tree(LocationKey::from_resolved(&resolved)))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum LockKey {
    Location(LocationKey),
    Object(FileId),
}

#[derive(Default)]
struct CoordState {
    next_id: u64,
    locked_keys: HashSet<LockKey>,
    active_batches: Vec<(u64, Vec<LocationKey>)>,
    active_leases: Vec<(u64, NormalizedScope)>,
}

impl CoordState {
    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn batch_blocked(&self, keys: &[LockKey], locs: &[LocationKey]) -> bool {
        if keys.iter().any(|k| self.locked_keys.contains(k)) {
            return true;
        }
        self.active_leases
            .iter()
            .any(|(_, scope)| locs.iter().any(|loc| location_conflicts_scope(loc, scope)))
    }

    fn lease_blocked(&self, scope: &NormalizedScope) -> bool {
        if self
            .active_leases
            .iter()
            .any(|(_, held)| scopes_conflict(held, scope))
        {
            return true;
        }
        self.active_batches
            .iter()
            .any(|(_, locs)| locs.iter().any(|loc| location_conflicts_scope(loc, scope)))
    }
}

struct Coordinator {
    state: Mutex<CoordState>,
    cvar: Condvar,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self {
            state: Mutex::new(CoordState::default()),
            cvar: Condvar::new(),
        }
    }
}

/// Exclusive write lease for a directory tree or global host scope. Released automatically on `Drop`.
pub(in crate::native) struct Lease {
    coord: Arc<Coordinator>,
    id: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active_leases.retain(|(id, _)| *id != self.id);
        self.coord.cvar.notify_all();
    }
}

struct KeyGuard<'a> {
    coord: &'a Coordinator,
    id: u64,
    keys: Vec<LockKey>,
}

impl<'a> KeyGuard<'a> {
    fn acquire(coord: &'a Coordinator, keys: BTreeSet<LockKey>) -> Self {
        let list: Vec<LockKey> = keys.into_iter().collect();
        let locs: Vec<LocationKey> = list
            .iter()
            .filter_map(|k| match k {
                LockKey::Location(loc) => Some(loc.clone()),
                LockKey::Object(_) => None,
            })
            .collect();
        let mut state = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.batch_blocked(&list, &locs) {
            state = coord.cvar.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let id = state.alloc_id();
        for key in &list {
            state.locked_keys.insert(key.clone());
        }
        state.active_batches.push((id, locs));
        Self {
            coord,
            id,
            keys: list,
        }
    }

    fn try_acquire(coord: &'a Coordinator, keys: BTreeSet<LockKey>) -> Option<Self> {
        let list: Vec<LockKey> = keys.into_iter().collect();
        let locs: Vec<LocationKey> = list
            .iter()
            .filter_map(|k| match k {
                LockKey::Location(loc) => Some(loc.clone()),
                LockKey::Object(_) => None,
            })
            .collect();
        let mut state = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.batch_blocked(&list, &locs) {
            return None;
        }
        let id = state.alloc_id();
        for key in &list {
            state.locked_keys.insert(key.clone());
        }
        state.active_batches.push((id, locs));
        Some(Self {
            coord,
            id,
            keys: list,
        })
    }
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            state.locked_keys.remove(key);
        }
        state.active_batches.retain(|(id, _)| *id != self.id);
        self.coord.cvar.notify_all();
    }
}

/// Process-wide write coordinator enforcing sorted two-key locking (location + object identity),
/// directory/global exclusive leases, and read-version baseline verification before any mutation.
#[derive(Clone, Default)]
pub(in crate::native) struct Writes {
    coord: Arc<Coordinator>,
}

impl Writes {
    /// Non-blocking acquisition of an exclusive write lease for `scope`.
    /// Returns `Ok(None)` if any active lease or file batch overlaps `scope`.
    pub(in crate::native) fn try_exclusive(&self, scope: Scope) -> Result<Option<Lease>> {
        let normalized = normalize_scope(scope)?;
        let mut state = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.lease_blocked(&normalized) {
            return Ok(None);
        }
        let id = state.alloc_id();
        state.active_leases.push((id, normalized));
        Ok(Some(Lease {
            coord: Arc::clone(&self.coord),
            id,
        }))
    }

    pub(in crate::native) fn batch_locations(batch: &Batch) -> Result<Vec<LocationKey>> {
        let mut locs = Vec::with_capacity(batch.files().len());
        for file in batch.files() {
            let (_, loc) = resolve_location(batch.root(), &file.path)?;
            locs.push(loc);
        }
        Ok(locs)
    }

    fn collect_keys(batch: &Batch) -> Result<BTreeSet<LockKey>> {
        let mut keys = BTreeSet::new();
        for file in batch.files() {
            let (abs, loc) = resolve_location(batch.root(), &file.path)?;
            keys.insert(LockKey::Location(loc));
            if let Version::Present { id, .. } = inspect_file(&abs)? {
                keys.insert(LockKey::Object(id));
            }
        }
        Ok(keys)
    }

    fn verify_file(root: &Path, base: &Baseline, file: &FileChange) -> Result<()> {
        let (abs, loc) = resolve_location(root, &file.path)?;
        let current = inspect_file(&abs)?;
        if let Some(expected_base) = base.expected(&loc, &current)
            && expected_base != &current
        {
            return Err(Conflict::new(
                &file.path,
                expected_base.text_preview(),
                current.text_preview(),
                file.after.clone(),
                tr!(
                    "Файл изменился с момента чтения.",
                    "File changed since it was read."
                ),
            )
            .into());
        }
        if !current.matches_expected_text(&file.before) {
            return Err(Conflict::new(
                &file.path,
                file.before.clone(),
                current.text_preview(),
                file.after.clone(),
                tr!(
                    "Файл изменился с момента подготовки правки.",
                    "File changed since the edit was prepared."
                ),
            )
            .into());
        }
        Ok(())
    }

    /// Non-blocking variant of `apply`: returns `Ok(None)` immediately if a conflicting lease or
    /// file batch currently holds overlapping targets.
    #[allow(dead_code)]
    pub(in crate::native) fn try_apply(
        &self,
        base: &Baseline,
        batch: &Batch,
    ) -> Result<Option<Batch>> {
        ensure!(!batch.files().is_empty(), "Empty change batch");
        let mut desired = Self::collect_keys(batch)?;
        let _guard = loop {
            let Some(guard) = KeyGuard::try_acquire(&self.coord, desired.clone()) else {
                return Ok(None);
            };
            let rechecked = Self::collect_keys(batch)?;
            if rechecked == desired {
                break guard;
            }
            drop(guard);
            desired = rechecked;
        };
        for file in batch.files() {
            Self::verify_file(batch.root(), base, file)?;
        }
        batch
            .apply_ref_checked(|file| Self::verify_file(batch.root(), base, file))
            .map(Some)
    }

    /// Acquires sorted unique two-key locks, re-resolves all paths under lock, verifies every file
    /// against `base` and `batch` before the first write (and again right before each mutation),
    /// and returns the inverse undo `Batch` on success or a typed `Conflict` error on drift.
    pub(in crate::native) fn apply(&self, base: &Baseline, batch: &Batch) -> Result<Batch> {
        ensure!(!batch.files().is_empty(), "Empty change batch");
        let mut desired = Self::collect_keys(batch)?;
        let _guard = loop {
            let guard = KeyGuard::acquire(&self.coord, desired.clone());
            let rechecked = Self::collect_keys(batch)?;
            if rechecked == desired {
                break guard;
            }
            drop(guard);
            desired = rechecked;
        };

        // Pre-flight verify all files before the first disk write.
        for file in batch.files() {
            Self::verify_file(batch.root(), base, file)?;
        }

        // Apply with immediate re-verification before each individual write; rollback inside
        // `apply_ref_checked` checks current bytes against our written bytes so external edits
        // are never clobbered.
        batch.apply_ref_checked(|file| Self::verify_file(batch.root(), base, file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::changes::Change;
    use std::sync::Barrier;

    #[test]
    fn tui12_17_alias() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        std::fs::write(r.join("b"), "one")?;
        std::fs::hard_link(r.join("b"), r.join("alias"))?;
        let mut base = Baseline::default();
        for p in ["a", "b"] {
            base.remember(r, Path::new(p))?;
        }
        std::fs::write(r.join("alias"), "two")?;
        let batch = Batch::prepare(
            r,
            vec![
                Change::Create {
                    path: "a".into(),
                    content: "new".into(),
                },
                Change::Delete { path: "b".into() },
            ],
        )?;
        let err = Writes::default().apply(&base, &batch).err().unwrap();
        let conflict = err.downcast_ref::<Conflict>().expect("typed Conflict");
        assert_eq!(conflict.path, Path::new("b"));
        assert_eq!(conflict.base.as_deref(), Some("one"));
        assert_eq!(conflict.current.as_deref(), Some("two"));
        assert_eq!(conflict.proposed, None);
        assert!(!r.join("a").exists());
        assert_eq!(std::fs::read_to_string(r.join("b"))?, "two");
        Ok(())
    }

    #[test]
    fn tui12_17_create_in_previously_empty_slot_conflicts() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        let mut base = Baseline::default();
        base.remember(r, Path::new("fresh.txt"))?;
        let batch = Batch::prepare(
            r,
            vec![Change::Create {
                path: "fresh.txt".into(),
                content: "mine".into(),
            }],
        )?;
        // External creator populates the empty slot after prepare/baseline
        std::fs::write(r.join("fresh.txt"), "external")?;
        let err = Writes::default().apply(&base, &batch).err().unwrap();
        assert!(err.is::<Conflict>());
        assert_eq!(std::fs::read_to_string(r.join("fresh.txt"))?, "external");
        Ok(())
    }

    #[test]
    fn tui12_17_move_detects_source_and_destination_drift() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        std::fs::write(r.join("src.txt"), "alpha")?;
        let mut base = Baseline::default();
        base.remember(r, Path::new("src.txt"))?;
        base.remember(r, Path::new("dst.txt"))?;

        // 1. Source replaced after baseline
        let batch = Batch::prepare(
            r,
            vec![Change::Move {
                path: "src.txt".into(),
                to: "dst.txt".into(),
            }],
        )?;
        std::fs::write(r.join("src.txt"), "beta")?;
        assert!(Writes::default().apply(&base, &batch).is_err());
        assert!(!r.join("dst.txt").exists());
        assert_eq!(std::fs::read_to_string(r.join("src.txt"))?, "beta");

        // 2. Destination created after baseline
        base.remember(r, Path::new("src.txt"))?;
        let batch2 = Batch::prepare(
            r,
            vec![Change::Move {
                path: "src.txt".into(),
                to: "dst.txt".into(),
            }],
        )?;
        std::fs::write(r.join("dst.txt"), "occupied")?;
        assert!(Writes::default().apply(&base, &batch2).is_err());
        assert_eq!(std::fs::read_to_string(r.join("src.txt"))?, "beta");
        assert_eq!(std::fs::read_to_string(r.join("dst.txt"))?, "occupied");
        Ok(())
    }

    #[test]
    fn tui12_17_second_file_failure_rolls_back_first_only() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        let batch = Batch::prepare(
            r,
            vec![
                Change::Create {
                    path: "ok.txt".into(),
                    content: "first".into(),
                },
                Change::Create {
                    path: "block".into(),
                    content: "file".into(),
                },
                Change::Create {
                    path: "block/child.txt".into(),
                    content: "fail".into(),
                },
            ],
        )?;
        let mut base = Baseline::default();
        for p in ["ok.txt", "block", "block/child.txt"] {
            base.remember(r, Path::new(p))?;
        }
        assert!(Writes::default().apply(&base, &batch).is_err());
        assert!(!r.join("ok.txt").exists());
        assert!(!r.join("block").exists());
        Ok(())
    }

    #[test]
    fn tui12_17_edit_after_undo_preview_conflicts_and_preserves_undo() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        std::fs::write(r.join("doc.txt"), "v1")?;
        let writes = Writes::default();
        let mut base = Baseline::default();
        base.remember(r, Path::new("doc.txt"))?;
        let batch = Batch::prepare(
            r,
            vec![Change::Edit {
                path: "doc.txt".into(),
                before: "v1".into(),
                after: "v2".into(),
            }],
        )?;
        let undo = writes.apply(&base, &batch)?;
        let mut undo_base = Baseline::default();
        undo_base.record_batch_after(&batch)?;
        assert_eq!(std::fs::read_to_string(r.join("doc.txt"))?, "v2");

        // External edit arrives after undo preview was captured
        std::fs::write(r.join("doc.txt"), "v3-external")?;
        let err = writes.apply(&undo_base, &undo).err().unwrap();
        assert!(err.is::<Conflict>());
        // External edit untouched AND undo batch is still owned by caller!
        assert_eq!(std::fs::read_to_string(r.join("doc.txt"))?, "v3-external");
        assert!(undo.preview().contains("- v2"));
        Ok(())
    }

    #[test]
    fn tui12_17_concurrent_disjoint_batches_both_succeed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path().to_path_buf();
        std::fs::write(r.join("one.txt"), "a")?;
        std::fs::write(r.join("two.txt"), "b")?;
        let writes = Writes::default();
        let barrier = Arc::new(Barrier::new(2));

        let mut base1 = Baseline::default();
        base1.remember(&r, Path::new("one.txt"))?;
        let b1 = Batch::prepare(
            &r,
            vec![Change::Edit {
                path: "one.txt".into(),
                before: "a".into(),
                after: "a2".into(),
            }],
        )?;

        let mut base2 = Baseline::default();
        base2.remember(&r, Path::new("two.txt"))?;
        let b2 = Batch::prepare(
            &r,
            vec![Change::Edit {
                path: "two.txt".into(),
                before: "b".into(),
                after: "b2".into(),
            }],
        )?;

        let w1 = writes.clone();
        let bar1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            bar1.wait();
            w1.apply(&base1, &b1)
        });
        let w2 = writes.clone();
        let bar2 = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            bar2.wait();
            w2.apply(&base2, &b2)
        });

        assert!(t1.join().unwrap().is_ok());
        assert!(t2.join().unwrap().is_ok());
        assert_eq!(std::fs::read_to_string(r.join("one.txt"))?, "a2");
        assert_eq!(std::fs::read_to_string(r.join("two.txt"))?, "b2");
        Ok(())
    }

    #[test]
    fn tui12_18_tree() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        for p in ["app/src", "app2"] {
            std::fs::create_dir_all(d.path().join(p))?;
        }
        let w = Writes::default();
        let tree = |p: &str| Scope::Tree(d.path().join(p));
        let hold = w.try_exclusive(tree("app"))?.unwrap();
        assert!(w.try_exclusive(tree("app/src"))?.is_none());
        assert!(w.try_exclusive(tree("app2"))?.is_some());
        assert!(w.try_exclusive(Scope::Global)?.is_none());
        drop(hold);
        assert!(w.try_exclusive(Scope::Global)?.is_some());
        Ok(())
    }

    #[test]
    fn tui12_18_mutual_exclusion_both_directions_and_aliases() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        for p in ["app/src", "app2"] {
            std::fs::create_dir_all(d.path().join(p))?;
        }
        std::fs::write(d.path().join("app/src/main.rs"), "v1")?;
        std::fs::write(d.path().join("app2/other.rs"), "v1")?;

        let w = Writes::default();

        // 1. Lease -> Batch mutual exclusion (overlapping blocked, sibling allowed)
        let hold_app = w.try_exclusive(Scope::Tree(d.path().join("app")))?.unwrap();
        // Path alias (app/src/..) conflicts with held app lease
        assert!(
            w.try_exclusive(Scope::Tree(d.path().join("app").join("src").join("..")))?
                .is_none()
        );
        let mut base_in = Baseline::default();
        base_in.remember(&d.path().join("app"), Path::new("src/main.rs"))?;
        let batch_in = Batch::prepare(
            &d.path().join("app"),
            vec![Change::Edit {
                path: "src/main.rs".into(),
                before: "v1".into(),
                after: "v2".into(),
            }],
        )?;
        assert!(w.try_apply(&base_in, &batch_in)?.is_none());

        // Sibling directory batch proceeds concurrently while app lease is held!
        let mut base_out = Baseline::default();
        base_out.remember(&d.path().join("app2"), Path::new("other.rs"))?;
        let batch_out = Batch::prepare(
            &d.path().join("app2"),
            vec![Change::Edit {
                path: "other.rs".into(),
                before: "v1".into(),
                after: "v2".into(),
            }],
        )?;
        assert!(w.try_apply(&base_out, &batch_out)?.is_some());
        assert_eq!(
            std::fs::read_to_string(d.path().join("app2/other.rs"))?,
            "v2"
        );
        drop(hold_app);
        assert!(w.try_apply(&base_in, &batch_in)?.is_some());
        assert_eq!(
            std::fs::read_to_string(d.path().join("app/src/main.rs"))?,
            "v2"
        );

        // 2. Batch -> Lease mutual exclusion (reverse direction)
        let keys = Writes::collect_keys(&batch_in)?;
        let active_batch = KeyGuard::try_acquire(&w.coord, keys).unwrap();
        assert!(
            w.try_exclusive(Scope::Tree(d.path().join("app")))?
                .is_none()
        );
        assert!(w.try_exclusive(Scope::Global)?.is_none());
        // Sibling tree still succeeds while app batch is active
        assert!(
            w.try_exclusive(Scope::Tree(d.path().join("app2")))?
                .is_some()
        );
        drop(active_batch);
        assert!(w.try_exclusive(Scope::Global)?.is_some());
        Ok(())
    }

    #[test]
    fn tui12_18_lease_released_on_cancel_and_three_way_preview() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let w = Writes::default();
        {
            let _lease = w.try_exclusive(Scope::Global)?.unwrap();
            assert!(
                w.try_exclusive(Scope::Tree(d.path().to_path_buf()))?
                    .is_none()
            );
            // Simulating early return on launch error / cancellation drops `_lease`
        }
        assert!(w.try_exclusive(Scope::Global)?.is_some());

        let conflict = Conflict::new(
            Path::new("src/lib.rs"),
            Some("base_line".into()),
            Some("disk_line".into()),
            Some("proposed_line".into()),
            "drift",
        );
        let preview = conflict.three_way_preview();
        assert!(preview.contains("base_line"));
        assert!(preview.contains("disk_line"));
        assert!(preview.contains("proposed_line"));
        Ok(())
    }
}
