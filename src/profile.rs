use crate::recent::RecentFolders;
use age::{Decryptor, Encryptor, scrypt, secrecy::SecretString};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

const MAX_SNAPSHOT: u64 = 2 * 1024 * 1024 * 1024;
const METADATA: &str = "snapshot.json";
const MAX_METADATA: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Snapshot {
    format: u32,
    id: String,
    revision: u64,
    #[serde(default, skip_serializing_if = "RecentFolders::is_empty")]
    recent: RecentFolders,
}

#[derive(Clone)]
struct Saved {
    revision: u64,
    slot: u8,
}

type BufferedFile = (PathBuf, Vec<u8>);

struct PendingSave {
    files: Vec<BufferedFile>,
    recent: RecentFolders,
}

struct SaverShared {
    pending: Option<PendingSave>,
    busy: bool,
    shutdown: bool,
    active: Option<Saved>,
    observed: [Option<String>; 2],
    last_error: Option<String>,
}

struct AsyncSaver {
    shared: Arc<(Mutex<SaverShared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncSaver {
    fn spawn(
        root: PathBuf,
        id: String,
        secret: SecretString,
        active: Option<Saved>,
        observed: [Option<String>; 2],
    ) -> Self {
        let shared = Arc::new((
            Mutex::new(SaverShared {
                pending: None,
                busy: false,
                shutdown: false,
                active,
                observed,
                last_error: None,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            let (lock, cvar) = &*worker_shared;
            loop {
                let (job, active_snap, observed_snap) = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.pending.is_none() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if let Some(job) = guard.pending.take() {
                        guard.busy = true;
                        (job, guard.active.clone(), guard.observed.clone())
                    } else {
                        return;
                    }
                };
                let outcome = commit_buffered_snapshot(
                    &root,
                    &id,
                    &secret,
                    active_snap.as_ref(),
                    &observed_snap,
                    &job.files,
                    &job.recent,
                );
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok((slot, revision, digest)) => {
                        guard.observed[slot as usize] = Some(digest);
                        guard.active = Some(Saved { revision, slot });
                        guard.last_error = None;
                    }
                    Err(error) => {
                        guard.last_error = Some(format!("{error:#}"));
                    }
                }
                guard.busy = false;
                cvar.notify_all();
            }
        });
        Self {
            shared,
            worker: Some(worker),
        }
    }

    fn enqueue(&self, job: PendingSave) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = Some(job);
        cvar.notify_all();
    }

    fn flush(&self) -> (Option<Saved>, [Option<String>; 2], Option<String>) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.pending.is_some() || guard.busy {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        (
            guard.active.clone(),
            guard.observed.clone(),
            guard.last_error.take(),
        )
    }

    fn take_error(&self) -> Option<String> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_error.take()
    }

    fn stop(mut self) -> (Option<Saved>, [Option<String>; 2], Option<String>) {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> (Option<Saved>, [Option<String>; 2], Option<String>) {
        let res = self.flush();
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        res
    }
}

impl Drop for AsyncSaver {
    fn drop(&mut self) {
        let _ = self.stop_inner();
    }
}

pub struct Profile {
    root: PathBuf,
    id: String,
    secret: SecretString,
    _lock: File,
    active: Option<Saved>,
    observed: [Option<String>; 2],
    saver: Option<AsyncSaver>,
    pub recent: RecentFolders,
    pub work: tempfile::TempDir,
}

impl Profile {
    pub fn open(root: &Path, interactive: bool) -> Result<Self> {
        Self::open_inner(root, interactive, false)
    }

    pub fn open_existing(root: &Path) -> Result<Self> {
        Self::open_inner(root, true, true)
    }

    fn open_inner(root: &Path, interactive: bool, existing_only: bool) -> Result<Self> {
        let marker = crate::identity::read_marker(root)?;
        let folder = root.join("profile");
        if !existing_only {
            fs::create_dir_all(&folder)?;
        }
        ensure!(
            !crate::safe_files::is_link(&fs::symlink_metadata(&folder)?),
            "{}",
            tr!(
                "Каталог профиля является ссылкой",
                "The profile folder is a link"
            )
        );
        crate::platform::protect(&folder)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join("session.lock"))?;
        lock.try_lock().context(tr!(
            "Профиль уже используется или том не поддерживает блокировку",
            "The profile is in use or the drive does not support file locking"
        ))?;
        let observed = [
            fingerprint(&slot_path(&folder, 0))?,
            fingerprint(&slot_path(&folder, 1))?,
        ];
        let fresh = observed.iter().all(Option::is_none);
        ensure!(
            !existing_only || !fresh,
            "{}",
            tr!(
                "Сохранённый снимок профиля не найден.",
                "No saved profile snapshot was found."
            )
        );
        ensure!(interactive || !fresh, "{}", crate::setup_first());
        let secret = crate::vault::unlock(&folder, &marker.id, fresh)?;
        let mut work = crate::platform::private_dir()?;
        let mut active: Option<Saved> = None;
        let mut recent = RecentFolders::default();
        let mut unreadable = false;
        for (slot, hash) in observed.iter().enumerate() {
            if hash.is_none() {
                continue;
            }
            let path = slot_path(&folder, slot);
            let candidate = crate::platform::private_dir()?;
            match extract(&path, &secret, &marker.id, Some(candidate.path())) {
                Ok(snapshot)
                    if active
                        .as_ref()
                        .is_none_or(|old| snapshot.revision > old.revision) =>
                {
                    work = candidate;
                    recent = snapshot.recent;
                    active = Some(Saved {
                        revision: snapshot.revision,
                        slot: slot as u8,
                    });
                }
                Ok(_) => {}
                Err(_) => unreadable = true,
            }
        }
        ensure!(
            fresh || active.is_some(),
            "{}",
            tr!(
                "Профиль не открылся. Проверь доступ к ключу или паролю профиля.",
                "Could not unlock the profile. Check access to its key or password."
            )
        );
        if unreadable {
            let warning = tr!(
                "Один снимок не читается. Доступен другой сохранённый снимок.",
                "One snapshot is unreadable. Another saved snapshot is available."
            );
            ensure!(
                interactive,
                "{warning} {}",
                tr!(
                    "Открой KarryCode интерактивно, чтобы подтвердить его использование.",
                    "Open KarryCode interactively to confirm using it."
                )
            );
            println!("{warning}");
            ensure!(
                crate::ask(tr!(
                    "Открыть доступный снимок? [y/N] ",
                    "Open the available snapshot? [y/N] "
                ))?
                .eq_ignore_ascii_case("y"),
                "{}",
                tr!("Разблокировка отменена", "Unlock canceled")
            );
        }
        Ok(Self {
            root: root.to_owned(),
            id: marker.id,
            secret,
            _lock: lock,
            active,
            observed,
            saver: None,
            recent,
            work,
        })
    }

    fn checked_folder(&self) -> Result<PathBuf> {
        ensure!(
            crate::identity::read_marker(&self.root)?.id == self.id,
            "{}",
            tr!(
                "Каталог открытого профиля изменился",
                "The open profile directory changed"
            )
        );
        let folder = self.root.join("profile");
        ensure!(
            !fs::symlink_metadata(&folder)?.file_type().is_symlink(),
            "{}",
            tr!(
                "Каталог профиля является ссылкой",
                "The profile folder is a link"
            )
        );
        Ok(folder)
    }

    fn lock_for_save(&self, folder: &Path) -> Result<File> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join("save.lock"))?;
        lock.try_lock().context(tr!(
            "Профиль уже сохраняется",
            "The profile is already being saved"
        ))?;
        self.check_observed(folder)?;
        Ok(lock)
    }

    fn check_observed(&self, folder: &Path) -> Result<()> {
        for (slot, old) in self.observed.iter().enumerate() {
            ensure!(
                fingerprint(&slot_path(folder, slot))? == *old,
                "{}",
                tr!(
                    "Профиль обновился в другом сеансе",
                    "Another session updated the profile"
                )
            );
        }
        Ok(())
    }

    fn next_revision(&self) -> Result<u64> {
        self.active
            .as_ref()
            .map_or(Some(1), |old| old.revision.checked_add(1))
            .context(tr!(
                "Переполнение номера снимка",
                "Snapshot revision overflow"
            ))
    }

    pub fn flush(&mut self) -> Result<()> {
        if let Some(saver) = &self.saver {
            let (active, observed, error) = saver.flush();
            self.active = active;
            self.observed = observed;
            if let Some(message) = error {
                bail!("{message}");
            }
        }
        Ok(())
    }

    pub fn take_background_error(&mut self) -> Option<String> {
        self.saver.as_ref().and_then(AsyncSaver::take_error)
    }

    /// Captures permitted files in memory (<1 ms) and encrypts/commits the snapshot on a
    /// single coalescing background worker thread so UI model/reasoning switches stay instant.
    pub fn save_background(&mut self) -> Result<()> {
        const MAX_BUFFERED: u64 = 64 * 1024 * 1024;
        let Some(files) = collect_buffered_files(self.work.path(), MAX_BUFFERED)? else {
            return self.save();
        };
        let saver = self.saver.get_or_insert_with(|| {
            AsyncSaver::spawn(
                self.root.clone(),
                self.id.clone(),
                self.secret.clone(),
                self.active.clone(),
                self.observed.clone(),
            )
        });
        saver.enqueue(PendingSave {
            files,
            recent: self.recent.clone(),
        });
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        self.flush()?;
        let folder = self.checked_folder()?;
        let _lock = self.lock_for_save(&folder)?;
        let (slot, revision) = match &self.active {
            Some(old) => (1 - old.slot, self.next_revision()?),
            None => (0, 1),
        };
        let path = slot_path(&folder, slot as usize);
        let mut draft = tempfile::NamedTempFile::new_in(&folder)?;
        write_snapshot(
            self.work.path(),
            &self.secret,
            &self.id,
            revision,
            &self.recent,
            draft.as_file_mut(),
        )?;
        draft.as_file().sync_all()?;
        let digest = fingerprint(draft.path())?.context(tr!(
            "Временная копия отсутствует",
            "Temporary snapshot is missing"
        ))?;
        let committed = draft.persist(&path)?;
        ensure!(
            fingerprint(&path)?.as_ref() == Some(&digest),
            "{}",
            tr!(
                "Записанный снимок не прошёл проверку",
                "The saved snapshot failed verification"
            )
        );
        self.observed[slot as usize] = Some(digest);
        committed.sync_all()?;
        crate::platform::sync_directory(&folder)?;
        self.active = Some(Saved { revision, slot });
        if let Some(saver) = &self.saver {
            let (lock, _) = &*saver.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = self.active.clone();
            guard.observed = self.observed.clone();
        }
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        let bg_err = if let Some(saver) = self.saver.take() {
            let (active, observed, err) = saver.stop();
            self.active = active;
            self.observed = observed;
            err
        } else {
            None
        };
        self.work.close()?;
        if let Some(message) = bg_err {
            bail!("{message}");
        }
        Ok(())
    }

    /// An unlocked, never-saved profile for tests that drive the agent loop.
    #[cfg(test)]
    pub fn scratch(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.to_owned(),
            id: "scratch".into(),
            secret: SecretString::from("x".repeat(43)),
            _lock: File::create(root.join("scratch.lock"))?,
            active: None,
            observed: [None, None],
            saver: None,
            recent: RecentFolders::default(),
            work: tempfile::tempdir()?,
        })
    }
}

fn slot_path(folder: &Path, slot: usize) -> PathBuf {
    folder.join(format!("snapshot-{slot}.age"))
}

fn fingerprint(path: &Path) -> Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_SNAPSHOT + 32 * 1024 * 1024,
        "{}",
        trf!(
            "Необычный файл снимка {}",
            "Unexpected snapshot file {}",
            path.display()
        )
    );
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(Some(format!("{:x}", digest.finalize())))
}

fn permitted(path: &Path) -> bool {
    if !crate::identity::valid(path) {
        return false;
    }
    let entries: Vec<_> = path.iter().filter_map(|part| part.to_str()).collect();
    if entries.iter().any(|name| {
        matches!(
            *name,
            "node_modules"
                | "cache"
                | "log"
                | "logs"
                | "repos"
                | ".sandbox"
                | "tmp"
                | "sock"
                | "sockets"
                | "bin"
        ) || name.ends_with(".sock")
            || name.ends_with(".log")
    }) {
        return false;
    }
    matches!(entries.first().copied(), Some("oc-state"))
}

fn append_files<W: Write>(
    tar: &mut tar::Builder<W>,
    base: &Path,
    relative: &Path,
    total: &mut u64,
) -> Result<()> {
    let mut children = fs::read_dir(base.join(relative))?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|child| child.file_name());
    for child in children {
        let path = relative.join(child.file_name());
        if !permitted(&path) {
            continue;
        }
        let kind = child.file_type()?;
        if kind.is_dir() {
            append_files(tar, base, &path, total)?;
        } else if kind.is_file() {
            let file = File::open(child.path())?;
            let size = file.metadata()?.len();
            *total = total
                .checked_add(size)
                .context(tr!("Слишком большой профиль", "The profile is too large"))?;
            ensure!(
                *total <= MAX_SNAPSHOT,
                "{}",
                tr!("Профиль превышает 2 ГиБ", "The profile exceeds 2 GiB")
            );
            let mut header = tar::Header::new_gnu();
            header.set_size(size);
            header.set_mode(0o600);
            tar.append_data(&mut header, path, file)?;
        }
    }
    Ok(())
}

fn collect_buffered_files(base: &Path, limit: u64) -> Result<Option<Vec<BufferedFile>>> {
    let mut files = Vec::new();
    let mut total = 0u64;
    if !collect_buffered_dir(base, Path::new(""), limit, &mut total, &mut files)? {
        return Ok(None);
    }
    Ok(Some(files))
}

fn collect_buffered_dir(
    base: &Path,
    relative: &Path,
    limit: u64,
    total: &mut u64,
    out: &mut Vec<BufferedFile>,
) -> Result<bool> {
    let mut children = fs::read_dir(base.join(relative))?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|child| child.file_name());
    for child in children {
        let path = relative.join(child.file_name());
        if !permitted(&path) {
            continue;
        }
        let kind = child.file_type()?;
        if kind.is_dir() {
            if !collect_buffered_dir(base, &path, limit, total, out)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            let bytes = fs::read(child.path())?;
            *total = total.saturating_add(bytes.len() as u64);
            if *total > limit {
                return Ok(false);
            }
            out.push((path, bytes));
        }
    }
    Ok(true)
}

fn commit_buffered_snapshot(
    root: &Path,
    id: &str,
    secret: &SecretString,
    active: Option<&Saved>,
    observed: &[Option<String>; 2],
    files: &[BufferedFile],
    recent: &RecentFolders,
) -> Result<(u8, u64, String)> {
    ensure!(
        crate::identity::read_marker(root)?.id == id,
        "{}",
        tr!(
            "Каталог открытого профиля изменился",
            "The open profile directory changed"
        )
    );
    let folder = root.join("profile");
    ensure!(
        !fs::symlink_metadata(&folder)?.file_type().is_symlink(),
        "{}",
        tr!(
            "Каталог профиля является ссылкой",
            "The profile folder is a link"
        )
    );
    let _lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(folder.join("save.lock"))?;
    _lock.try_lock().context(tr!(
        "Профиль уже сохраняется",
        "The profile is already being saved"
    ))?;
    for (slot, old) in observed.iter().enumerate() {
        ensure!(
            fingerprint(&slot_path(&folder, slot))? == *old,
            "{}",
            tr!(
                "Профиль обновился в другом сеансе",
                "Another session updated the profile"
            )
        );
    }
    let (slot, revision) = match active {
        Some(old) => (
            1 - old.slot,
            old.revision.checked_add(1).context(tr!(
                "Переполнение номера снимка",
                "Snapshot revision overflow"
            ))?,
        ),
        None => (0, 1),
    };
    let path = slot_path(&folder, slot as usize);
    let mut draft = tempfile::NamedTempFile::new_in(&folder)?;
    write_buffered_snapshot(files, secret, id, revision, recent, draft.as_file_mut())?;
    draft.as_file().sync_all()?;
    let digest = fingerprint(draft.path())?.context(tr!(
        "Временная копия отсутствует",
        "Temporary snapshot is missing"
    ))?;
    let committed = draft.persist(&path)?;
    ensure!(
        fingerprint(&path)?.as_ref() == Some(&digest),
        "{}",
        tr!(
            "Записанный снимок не прошёл проверку",
            "The saved snapshot failed verification"
        )
    );
    committed.sync_all()?;
    crate::platform::sync_directory(&folder)?;
    Ok((slot, revision, digest))
}

fn write_buffered_snapshot(
    files: &[BufferedFile],
    secret: &SecretString,
    id: &str,
    revision: u64,
    recent: &RecentFolders,
    output: &mut File,
) -> Result<()> {
    let mut snapshot = Snapshot {
        format: 1,
        id: id.to_owned(),
        revision,
        recent: recent.clone(),
    };
    let metadata = loop {
        let bytes = serde_json::to_vec(&snapshot)?;
        if bytes.len() <= MAX_METADATA {
            break bytes;
        }
        ensure!(
            !snapshot.recent.is_empty(),
            "{}",
            tr!(
                "Слишком большие метаданные профиля",
                "Profile metadata is too large"
            )
        );
        snapshot.recent.forget_oldest();
    };
    let mut recipient = scrypt::Recipient::new(secret.clone());
    recipient.set_work_factor(18);
    let encryptor = Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?;
    let encrypted = encryptor.wrap_output(BufWriter::new(output))?;
    let mut archive = tar::Builder::new(encrypted);
    let mut header = tar::Header::new_gnu();
    header.set_size(metadata.len() as u64);
    header.set_mode(0o600);
    archive.append_data(&mut header, METADATA, metadata.as_slice())?;
    let mut total = 0u64;
    for (relative, bytes) in files {
        let size = bytes.len() as u64;
        total = total
            .checked_add(size)
            .context(tr!("Слишком большой профиль", "The profile is too large"))?;
        ensure!(
            total <= MAX_SNAPSHOT,
            "{}",
            tr!("Профиль превышает 2 ГиБ", "The profile exceeds 2 GiB")
        );
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o600);
        archive.append_data(&mut header, relative, bytes.as_slice())?;
    }
    archive.into_inner()?.finish()?.flush()?;
    Ok(())
}

fn write_snapshot(
    work: &Path,
    secret: &SecretString,
    id: &str,
    revision: u64,
    recent: &RecentFolders,
    output: &mut File,
) -> Result<()> {
    let mut snapshot = Snapshot {
        format: 1,
        id: id.to_owned(),
        revision,
        recent: recent.clone(),
    };
    let metadata = loop {
        let bytes = serde_json::to_vec(&snapshot)?;
        if bytes.len() <= MAX_METADATA {
            break bytes;
        }
        ensure!(
            !snapshot.recent.is_empty(),
            "{}",
            tr!(
                "Слишком большие метаданные профиля",
                "Profile metadata is too large"
            )
        );
        snapshot.recent.forget_oldest();
    };
    let mut recipient = scrypt::Recipient::new(secret.clone());
    recipient.set_work_factor(18);
    let encryptor = Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?;
    let encrypted = encryptor.wrap_output(BufWriter::new(output))?;
    let mut archive = tar::Builder::new(encrypted);
    let mut header = tar::Header::new_gnu();
    header.set_size(metadata.len() as u64);
    header.set_mode(0o600);
    archive.append_data(&mut header, METADATA, metadata.as_slice())?;
    append_files(&mut archive, work, Path::new(""), &mut 0)?;
    archive.into_inner()?.finish()?.flush()?;
    Ok(())
}

fn extract(
    path: &Path,
    secret: &SecretString,
    id: &str,
    destination: Option<&Path>,
) -> Result<Snapshot> {
    let mut age_identity = scrypt::Identity::new(secret.clone());
    age_identity.set_max_work_factor(18);
    let decryptor = Decryptor::new_buffered(BufReader::new(File::open(path)?))?;
    let decrypted = decryptor.decrypt(std::iter::once(&age_identity as &dyn age::Identity))?;
    let mut archive = tar::Archive::new(decrypted);
    let mut entries = archive.entries()?;
    let metadata = entries
        .next()
        .context(tr!("Пустой снимок", "Empty snapshot"))??;
    ensure!(
        metadata.path()? == Path::new(METADATA) && metadata.size() <= MAX_METADATA as u64,
        "{}",
        tr!("Неизвестный формат снимка", "Unknown snapshot format")
    );
    let metadata: Snapshot = serde_json::from_reader(metadata)?;
    ensure!(
        metadata.format == 1 && metadata.id == id && metadata.revision > 0,
        "{}",
        tr!(
            "Снимок относится к другому комплекту",
            "The snapshot belongs to another bundle"
        )
    );
    let mut size = 0_u64;
    let mut seen = HashSet::new();
    for entry in entries {
        let mut entry = entry?;
        let relative = entry.path()?.into_owned();
        ensure!(
            entry.header().entry_type().is_file() && permitted(&relative),
            "{}",
            tr!("Недопустимый путь в профиле", "Invalid path in the profile")
        );
        let key = relative.to_string_lossy().to_lowercase();
        ensure!(
            seen.insert(key),
            "{}",
            tr!("Повтор пути в снимке", "Duplicate path in the snapshot")
        );
        size = size
            .checked_add(entry.size())
            .context(tr!("Слишком большой профиль", "The profile is too large"))?;
        ensure!(
            size <= MAX_SNAPSHOT && seen.len() <= 100_000,
            "{}",
            tr!("Слишком большой профиль", "The profile is too large")
        );
        let copied = if let Some(destination) = destination {
            let output = destination.join(relative);
            fs::create_dir_all(
                output
                    .parent()
                    .context(tr!("Недопустимый путь", "Invalid path"))?,
            )?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)?;
            io::copy(&mut entry, &mut file)?
        } else {
            io::copy(&mut entry, &mut io::sink())?
        };
        ensure!(
            copied == entry.size(),
            "{}",
            tr!("Оборванный файл в снимке", "Truncated file in the snapshot")
        );
    }
    // Reading through EOF also authenticates ciphertext after the tar end marker.
    let mut decrypted = archive.into_inner();
    let mut tail = (&mut decrypted).take(4097);
    let remaining = io::copy(&mut tail, &mut io::sink())?;
    if remaining > 4096 {
        bail!(
            "{}",
            tr!(
                "Лишние данные после снимка",
                "Unexpected data after the snapshot"
            )
        )
    }
    Ok(metadata)
}

#[cfg(test)]
pub(crate) fn restore_test_agent_state(legacy: &[u8]) -> Result<tempfile::TempDir> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("oc-state/karrycode-agent/state.json");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, legacy)?;

    let secret = SecretString::from("synthetic migration password".to_owned());
    let destination = tempfile::tempdir()?;
    let snapshot = destination.path().join("legacy.age");
    write_snapshot(
        source.path(),
        &secret,
        "migration-test",
        1,
        &RecentFolders::default(),
        &mut File::create(&snapshot)?,
    )?;
    extract(
        &snapshot,
        &secret,
        "migration-test",
        Some(destination.path()),
    )?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_profile_roundtrip_rejects_wrong_identity_and_truncated_data() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("source");
        fs::create_dir_all(work.join("codex"))?;
        fs::create_dir_all(work.join("oc-data/opencode"))?;
        fs::create_dir_all(work.join("tmp"))?;
        fs::create_dir_all(work.join("oc-state/karrycode-agent"))?;
        fs::write(
            work.join("oc-state/karrycode-agent/state.json"),
            b"synthetic-agent-state",
        )?;
        fs::write(work.join("codex/auth.json"), b"synthetic-token")?;
        fs::write(work.join("oc-data/opencode/opencode.db"), b"synthetic-db")?;
        fs::write(work.join("tmp/private.txt"), b"session scratch")?;
        let secret = SecretString::from("a synthetic password for the test".to_owned());
        let file = dir.path().join("snapshot.age");
        write_snapshot(
            &work,
            &secret,
            "test-marker",
            3,
            &RecentFolders::default(),
            &mut File::create(&file)?,
        )?;
        let destination = dir.path().join("output");
        fs::create_dir(&destination)?;
        let snapshot = extract(&file, &secret, "test-marker", Some(&destination))?;
        assert_eq!(snapshot.revision, 3);
        assert!(snapshot.recent.is_empty());
        assert!(!destination.join("codex").exists());
        assert!(!destination.join("oc-data").exists());
        assert_eq!(
            fs::read(destination.join("oc-state/karrycode-agent/state.json"))?,
            b"synthetic-agent-state"
        );
        assert!(!destination.join("tmp").exists());
        assert!(extract(&file, &secret, "other-marker", None).is_err());
        let bytes = fs::read(&file)?;
        assert!(!bytes.windows(15).any(|bytes| bytes == b"synthetic-token"));
        fs::write(&file, &bytes[..bytes.len() - 17])?;
        assert!(extract(&file, &secret, "test-marker", None).is_err());
        Ok(())
    }

    #[test]
    fn archive_paths_stay_within_expected_profile() {
        for value in [
            "../codex/auth.json",
            "oc-data/../other/file",
            "tmp/key",
            "oc-data/opencode/log/last.log",
            "/codex/auth.json",
            "oc-config/opencode/node_modules/p/file",
        ] {
            assert!(!permitted(Path::new(value)), "{value}");
        }
        assert!(!permitted(Path::new("oc-data/opencode/opencode.db-wal")));
        assert!(permitted(Path::new("oc-state/karrycode-agent/state.json")));
    }

    #[test]
    fn save_background_coalesces_and_flushes_encrypted_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        crate::identity::init(root)?;
        let marker = crate::identity::read_marker(root)?;
        let folder = root.join("profile");
        fs::create_dir_all(&folder)?;
        let secret = SecretString::from("synthetic async saver password".to_owned());
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join("session.lock"))?;
        let work = tempfile::tempdir()?;
        let state_file = work.path().join("oc-state/karrycode-agent/state.json");
        fs::create_dir_all(state_file.parent().unwrap())?;

        let mut profile = Profile {
            root: root.to_owned(),
            id: marker.id.clone(),
            secret: secret.clone(),
            _lock: lock,
            active: None,
            observed: [None, None],
            saver: None,
            recent: RecentFolders::default(),
            work,
        };

        // Rapid burst of interactive saves must return immediately without blocking on scrypt.
        fs::write(&state_file, b"v1")?;
        let start = std::time::Instant::now();
        profile.save_background()?;
        fs::write(&state_file, b"v2")?;
        profile.save_background()?;
        fs::write(&state_file, b"v3")?;
        profile.save_background()?;
        let enqueue_ms = start.elapsed().as_millis();
        assert!(
            enqueue_ms < 500,
            "save_background should return immediately, took {enqueue_ms}ms"
        );

        // Flush waits for the background worker and commits v3 cleanly.
        profile.flush()?;
        assert!(profile.take_background_error().is_none());
        let slot = profile.active.as_ref().expect("active slot").slot as usize;
        let out = dir.path().join("out-v3");
        fs::create_dir(&out)?;
        let snap = extract(&slot_path(&folder, slot), &secret, &marker.id, Some(&out))?;
        assert!(snap.revision >= 1);
        assert_eq!(
            fs::read(out.join("oc-state/karrycode-agent/state.json"))?,
            b"v3"
        );

        // Mixing sync save() then background save() then close() preserves slot/observed sync.
        fs::write(&state_file, b"v4-sync")?;
        profile.save()?;
        fs::write(&state_file, b"v5-async")?;
        profile.save_background()?;
        let rev_before_close = profile.active.as_ref().unwrap().revision;
        profile.close()?;

        // Verify the newest snapshot on disk is v5-async with revision > rev_before_close.
        let mut best: Option<(u64, Vec<u8>)> = None;
        for s in 0..2 {
            let path = slot_path(&folder, s);
            if !path.exists() {
                continue;
            }
            let dest = dir.path().join(format!("check-{s}"));
            fs::create_dir(&dest)?;
            let meta = extract(&path, &secret, &marker.id, Some(&dest))?;
            let bytes = fs::read(dest.join("oc-state/karrycode-agent/state.json"))?;
            if best.as_ref().is_none_or(|(rev, _)| meta.revision > *rev) {
                best = Some((meta.revision, bytes));
            }
        }
        let (final_rev, final_bytes) = best.expect("at least one saved slot");
        assert!(final_rev > rev_before_close);
        assert_eq!(final_bytes, b"v5-async");
        Ok(())
    }
}
