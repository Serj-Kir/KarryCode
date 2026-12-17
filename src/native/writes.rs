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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum LockKey {
    Location(LocationKey),
    Object(FileId),
}

#[derive(Default)]
struct CoordState {
    locked_keys: HashSet<LockKey>,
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

struct KeyGuard<'a> {
    coord: &'a Coordinator,
    keys: Vec<LockKey>,
}

impl<'a> KeyGuard<'a> {
    fn acquire(coord: &'a Coordinator, keys: BTreeSet<LockKey>) -> Self {
        let list: Vec<LockKey> = keys.into_iter().collect();
        let mut state = coord.state.lock().unwrap_or_else(|e| e.into_inner());
        while list.iter().any(|k| state.locked_keys.contains(k)) {
            state = coord.cvar.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        for key in &list {
            state.locked_keys.insert(key.clone());
        }
        Self { coord, keys: list }
    }
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            state.locked_keys.remove(key);
        }
        self.coord.cvar.notify_all();
    }
}

/// Process-wide write coordinator enforcing sorted two-key locking (location + object identity)
/// and read-version baseline verification before any file mutation.
#[derive(Clone, Default)]
pub(in crate::native) struct Writes {
    coord: Arc<Coordinator>,
}

impl Writes {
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
}
