use super::{changes::Change, permissions, tasks};
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

#[cfg(windows)]
mod windows;

type Snapshot = BTreeMap<PathBuf, String>;

const MAX_SANDBOX_ENTRIES: usize = 20_000;
const MAX_SANDBOX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STAGED_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct Workspace {
    temp: tempfile::TempDir,
    before: Snapshot,
    baseline: super::writes::Baseline,
    skipped_large: usize,
    #[cfg(windows)]
    profile: std::sync::Mutex<Option<windows::Profile>>,
}

impl Workspace {
    #[allow(dead_code)]
    pub fn prepare(root: &Path) -> Result<Self> {
        Self::prepare_cancellable(root, &AtomicBool::new(false))
    }

    pub fn prepare_cancellable(root: &Path, cancel: &AtomicBool) -> Result<Self> {
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Relaxed),
            tr!("Команда отменена.", "Command canceled.")
        );
        let temp = crate::platform::private_dir()?;
        let work = temp.path().join("work");
        fs::create_dir(&work)?;
        let mut skipped_large = 0usize;
        let before = snapshot(root, Some(&work), Some(cancel), Some(&mut skipped_large))?;
        let mut baseline = super::writes::Baseline::default();
        for rel in before.keys() {
            let _ = baseline.remember(root, rel);
        }
        Ok(Self {
            temp,
            before,
            baseline,
            skipped_large,
            #[cfg(windows)]
            profile: std::sync::Mutex::new(None),
        })
    }

    pub fn baseline(&self) -> &super::writes::Baseline {
        &self.baseline
    }

    pub fn skipped_large(&self) -> usize {
        self.skipped_large
    }

    #[cfg(windows)]
    fn with_profile<T>(
        &self,
        cancel: &AtomicBool,
        f: impl FnOnce(&windows::Profile) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.profile.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let work = self.temp.path().join("work");
            fs::create_dir_all(work.join(".karrycode-tmp"))?;
            *guard = Some(windows::Profile::create(&work, cancel)?);
        }
        f(guard.as_ref().expect("profile initialized"))
    }

    #[allow(dead_code)]
    pub fn execute(
        &self,
        relative: &Path,
        command: &Command,
        timeout: u64,
        cancel: &AtomicBool,
    ) -> Result<tasks::Output> {
        #[cfg(windows)]
        return self.with_profile(cancel, |profile| {
            windows::execute(
                self.temp.path(),
                relative,
                command,
                timeout,
                cancel,
                Some(profile),
            )
        });
        #[cfg(unix)]
        {
            let mut shell = linux_command(self.temp.path(), relative)?;
            shell.arg(command.get_program()).args(command.get_args());
            tasks::execute_cancellable(shell, self.temp.path(), timeout, cancel)
        }
    }

    pub fn execute_streamed(
        &self,
        relative: &Path,
        command: &Command,
        timeout: u64,
        cancel: &AtomicBool,
        sink: tasks::StreamSink,
    ) -> Result<tasks::Output> {
        #[cfg(windows)]
        return self.with_profile(cancel, |profile| {
            windows::execute_streamed(
                self.temp.path(),
                relative,
                command,
                timeout,
                cancel,
                sink,
                Some(profile),
            )
        });
        #[cfg(unix)]
        {
            let mut shell = linux_command(self.temp.path(), relative)?;
            shell.arg(command.get_program()).args(command.get_args());
            tasks::execute_streamed(shell, self.temp.path(), timeout, cancel, sink)
        }
    }

    pub fn extension(
        script: &str,
        filename: &str,
        files: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let temp = crate::platform::private_dir()?;
        let work = temp.path().join("work");
        fs::create_dir_all(&work)?;
        fs::write(work.join(filename), script)?;
        let mut before = Snapshot::new();
        for (name, text) in files {
            let path = Path::new(name);
            ensure!(
                crate::identity::valid(path) && !permissions::protected(path),
                "Invalid extension file"
            );
            let target = work.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = fs::File::create_new(target)?;
            use std::io::Write as _;
            file.write_all(text.as_bytes())?;
            before.insert(path.to_owned(), text.clone());
        }
        Ok(Self {
            temp,
            before,
            baseline: super::writes::Baseline::default(),
            skipped_large: 0,
            #[cfg(windows)]
            profile: std::sync::Mutex::new(None),
        })
    }

    pub fn execute_extension(
        &self,
        command: &Command,
        timeout: u64,
        cancel: &AtomicBool,
        payload: &[u8],
    ) -> Result<tasks::Output> {
        #[cfg(windows)]
        {
            let relative = Path::new("");
            self.with_profile(cancel, |profile| {
                windows::probe_cancellable(
                    self.temp.path(),
                    relative,
                    command,
                    cancel,
                    12,
                    true,
                    Some(profile),
                )
                .map_err(|error| {
                    anyhow::anyhow!("Extension runtime is unavailable in AppContainer: {error:#}")
                })?;
                windows::execute_input(
                    self.temp.path(),
                    relative,
                    command,
                    timeout,
                    cancel,
                    Some(payload),
                    Some(profile),
                )
            })
        }
        #[cfg(unix)]
        {
            let mut shell = linux_command(self.temp.path(), Path::new(""))?;
            shell.arg(command.get_program()).args(command.get_args());
            tasks::execute_payload(shell, self.temp.path(), timeout, cancel, payload)
        }
    }

    #[allow(dead_code)]
    pub fn probe(&self, relative: &Path, command: &Command) -> Result<()> {
        self.probe_cancellable(relative, command, &AtomicBool::new(false))
    }

    pub fn probe_cancellable(
        &self,
        relative: &Path,
        command: &Command,
        cancel: &AtomicBool,
    ) -> Result<()> {
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Relaxed),
            tr!("Команда отменена.", "Command canceled.")
        );
        #[cfg(windows)]
        return self.with_profile(cancel, |profile| {
            windows::probe_cancellable(
                self.temp.path(),
                relative,
                command,
                cancel,
                15,
                false,
                Some(profile),
            )
        });
        #[cfg(unix)]
        {
            let _ = command;
            let mut probe = linux_command(self.temp.path(), relative)?;
            probe.arg("/bin/true");
            let result = tasks::execute_cancellable(probe, self.temp.path(), 3, cancel)?;
            ensure!(
                result.success,
                "Bubblewrap isolation is unavailable: {}",
                result.text
            );
            Ok(())
        }
    }

    pub fn changes(&self) -> Result<Vec<Change>> {
        let work = self.temp.path().join("work");
        let after = snapshot(&work, None, None, None)?;
        let mut changes = Vec::new();
        for (path, before) in &self.before {
            let updated = after.get(path);
            if updated == Some(before) {
                continue;
            }
            // An unsupported replacement can also be absent from the snapshot.
            // Only a confirmed absence becomes a deletion.
            if updated.is_none() {
                match path_is_missing(&work, path) {
                    Ok(true) => {}
                    Ok(false) => {
                        bail!(
                            "{}",
                            trf!(
                                "Команда оставила {} в виде, который нельзя применить к проекту",
                                "The command left {} in a form that cannot be applied to the project",
                                path.display()
                            )
                        );
                    }
                    Err(error) => {
                        return Err(anyhow::Error::from(error).context(trf!(
                            "Не удалось проверить {} в изолированной копии",
                            "Could not inspect {} in the isolated copy",
                            path.display()
                        )));
                    }
                }
            }
            changes.push(Change::Replace {
                path: path.clone(),
                before: Some(before.clone()),
                after: updated.cloned(),
            });
        }
        for (path, content) in after {
            if !self.before.contains_key(&path) {
                changes.push(Change::Create { path, content });
            }
        }
        Ok(changes)
    }
}

fn path_is_missing(root: &Path, path: &Path) -> std::io::Result<bool> {
    let mut entry = root.to_path_buf();
    // Check parent directories before asking for metadata on a child.
    for component in path.components() {
        entry.push(component);
        match fs::symlink_metadata(&entry) {
            Ok(metadata) if metadata.is_dir() && !crate::safe_files::is_link(&metadata) => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn is_skipped_dir(root: &Path, full: &Path, name: &str) -> bool {
    if matches!(
        name,
        ".karrycode-tmp"
            | ".karrycode-runtime"
            | "target"
            | "node_modules"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | "incremental"
            | "deps"
            | "dist"
            | "out"
            | ".next"
            | ".nuxt"
            | ".cache"
            | "obj"
            | ".gradle"
            | ".turbo"
            | ".parcel-cache"
            | "coverage"
    ) {
        return true;
    }
    // Skip generated Cargo/CMake `build/` artifact directories without skipping source dirs.
    if name == "build"
        && (full.join("CMakeCache.txt").is_file()
            || root.join(".cargo-lock").is_file()
            || root.join("deps").is_dir()
            || root.join("incremental").is_dir())
    {
        return true;
    }
    false
}

fn snapshot(
    root: &Path,
    copy_to: Option<&Path>,
    cancel: Option<&AtomicBool>,
    mut skipped_large: Option<&mut usize>,
) -> Result<Snapshot> {
    let mut text = Snapshot::new();
    let mut pending = vec![PathBuf::new()];
    let mut total = 0u64;
    let mut entries = 0usize;
    while let Some(relative) = pending.pop() {
        for result in fs::read_dir(root.join(&relative))? {
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                anyhow::bail!(tr!("Команда отменена.", "Command canceled."));
            }
            let entry = result?;
            let path = relative.join(entry.file_name());
            let metadata = fs::symlink_metadata(entry.path())?;
            if permissions::protected(&path)
                || crate::safe_files::is_link(&metadata)
                || (metadata.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| is_skipped_dir(root, &entry.path(), name)))
            {
                continue;
            }
            entries += 1;
            ensure!(
                entries <= MAX_SANDBOX_ENTRIES,
                "Project has too many files for a temporary sandbox"
            );
            if metadata.is_dir() {
                if let Some(copy) = copy_to {
                    fs::create_dir(copy.join(&path))?;
                }
                pending.push(path);
            } else if metadata.is_file() {
                let len = metadata.len();
                // Large binary/media artifacts (> 16 MiB) are skipped instead of breaking isolation;
                // because `before` only tracks UTF-8 text files <= 1 MiB, skipping them never
                // creates false deletions in `changes()`.
                if copy_to.is_some()
                    && (len > MAX_STAGED_FILE_BYTES
                        || (len > 1024 * 1024 && total.saturating_add(len) > MAX_SANDBOX_BYTES))
                {
                    if let Some(counter) = skipped_large.as_deref_mut() {
                        *counter += 1;
                    }
                    continue;
                }
                total = total.saturating_add(len);
                ensure!(
                    total <= MAX_SANDBOX_BYTES,
                    "Project exceeds the temporary sandbox size limit"
                );
                if let Some(copy) = copy_to {
                    fs::copy(entry.path(), copy.join(&path))?;
                }
                if len <= 1024 * 1024
                    && let Ok(value) = fs::read_to_string(
                        copy_to.map_or_else(|| entry.path(), |copy| copy.join(&path)),
                    )
                    && !value.contains('\0')
                {
                    text.insert(path, value);
                }
            }
        }
    }
    Ok(text)
}

#[cfg(unix)]
fn linux_command(temp: &Path, relative: &Path) -> Result<Command> {
    let executable = ["/usr/bin/bwrap", "/bin/bwrap"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .context(tr!(
            "Bubblewrap не установлен",
            "Bubblewrap is not installed"
        ))?;
    let mut command = Command::new(executable);
    command.args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--new-session",
        "--die-with-parent",
        "--clearenv",
    ]);
    for path in ["/usr", "/bin", "/lib", "/lib64", "/sbin"] {
        if Path::new(path).exists() {
            command.args(["--ro-bind", path, path]);
        }
    }
    command
        .args([
            "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--bind",
        ])
        .arg(temp.join("work"))
        .args(["/work", "--chdir"])
        .arg(Path::new("/work").join(relative))
        .args([
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "PYTHONIOENCODING",
            "utf-8",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--",
        ]);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_edits_hide_credentials_and_abort_on_parallel_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let temp = tempfile::tempdir()?;
        let stage = temp.path().join("work");
        fs::create_dir(&stage)?;
        fs::write(root.path().join("notes.txt"), "before")?;
        fs::write(root.path().join(".env"), "synthetic")?;
        let before = snapshot(root.path(), Some(&stage), None, None)?;
        assert!(!stage.join(".env").exists());
        fs::write(stage.join("notes.txt"), "changed")?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
            skipped_large: 0,
            #[cfg(windows)]
            profile: std::sync::Mutex::new(None),
        };
        fs::write(root.path().join("notes.txt"), "parallel change")?;
        assert!(super::super::changes::Batch::prepare(root.path(), workspace.changes()?).is_err());
        Ok(())
    }

    #[test]
    fn a_binary_rewrite_is_reported_instead_of_dropped() -> Result<()> {
        let root = tempfile::tempdir()?;
        let temp = tempfile::tempdir()?;
        let stage = temp.path().join("work");
        fs::create_dir(&stage)?;
        fs::write(root.path().join("notes.txt"), "before")?;
        let before = snapshot(root.path(), Some(&stage), None, None)?;
        fs::write(stage.join("notes.txt"), b"bin\0ary")?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
            skipped_large: 0,
            #[cfg(windows)]
            profile: std::sync::Mutex::new(None),
        };
        assert!(workspace.changes().is_err());
        Ok(())
    }

    #[test]
    fn an_unsupported_parent_does_not_confirm_a_deletion() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = Path::new("notes/todo.txt");

        assert!(path_is_missing(root.path(), path)?);
        fs::write(root.path().join("notes"), "a regular file")?;
        assert!(!path_is_missing(root.path(), path)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_link_replacement_is_not_a_deletion() -> Result<()> {
        let root = tempfile::tempdir()?;
        let temp = tempfile::tempdir()?;
        let stage = temp.path().join("work");
        fs::create_dir(&stage)?;
        fs::write(root.path().join("notes.txt"), "before")?;
        let before = snapshot(root.path(), Some(&stage), None, None)?;
        fs::remove_file(stage.join("notes.txt"))?;
        std::os::unix::fs::symlink("missing-target", stage.join("notes.txt"))?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
            skipped_large: 0,
        };
        // `exists()` would call this missing and delete the project file.
        assert!(workspace.changes().is_err());
        assert_eq!(fs::read_to_string(root.path().join("notes.txt"))?, "before");
        Ok(())
    }

    #[test]
    fn sandbox_skips_oversized_binaries_and_build_artifact_dirs() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("src.txt"), "hello\n")?;
        fs::write(root.path().join(".cargo-lock"), "")?;
        fs::create_dir_all(root.path().join("incremental/sub"))?;
        fs::write(root.path().join("incremental/sub/cache.bin"), vec![0u8; 64])?;
        fs::create_dir_all(root.path().join("build/pkg"))?;
        fs::write(root.path().join("build/pkg/out.bin"), vec![0u8; 64])?;
        // 17 MiB binary file (> 16 MiB threshold)
        let big = fs::File::create(root.path().join("huge.pdb"))?;
        big.set_len(17 * 1024 * 1024)?;
        let ws = Workspace::prepare(root.path())?;
        assert_eq!(ws.skipped_large(), 1);
        assert!(ws.temp.path().join("work/src.txt").is_file());
        assert!(!ws.temp.path().join("work/huge.pdb").exists());
        assert!(!ws.temp.path().join("work/incremental").exists());
        assert!(!ws.temp.path().join("work/build").exists());
        // Untouched skipped binary must never be treated as a deletion.
        assert!(ws.changes()?.is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn tui12_sandbox_powershell_runs_isolated_and_blocks_host_and_network() -> Result<()> {
        if crate::platform::is_elevated().unwrap_or(true) {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("seed.txt"), "SEED_OK\n")?;
        let host_secret = root.path().join(".env");
        fs::write(&host_secret, "SECRET_VAL=123\n")?;
        let ws = Workspace::prepare(root.path())?;
        let script = format!(
            "Write-Output ('READ=' + (Get-Content -Raw 'seed.txt').Trim()); \
             Set-Content -Path 'written.txt' -Value 'INSIDE_OK'; \
             try {{ Get-Content -Raw '{}' -ErrorAction Stop | Out-Null; Write-Output 'HOST=LEAKED' }} catch {{ Write-Output 'HOST=BLOCKED' }}; \
             try {{ $c = New-Object System.Net.Sockets.TcpClient('1.1.1.1', 80); $c.Close(); Write-Output 'NET=LEAKED' }} catch {{ Write-Output 'NET=BLOCKED' }}",
            host_secret.display()
        );
        let (cmd, _) = tasks::shell(&script)?;
        ws.probe(Path::new(""), &cmd)?;
        let out = ws.execute(Path::new(""), &cmd, 15, &AtomicBool::new(false))?;
        assert!(out.success, "sandbox powershell failed: {}", out.text);
        assert!(out.text.contains("READ=SEED_OK"), "{}", out.text);
        assert!(out.text.contains("HOST=BLOCKED"), "{}", out.text);
        assert!(out.text.contains("NET=BLOCKED"), "{}", out.text);
        let changes = ws.changes()?;
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, Change::Create { path, content } if path == Path::new("written.txt") && content.contains("INSIDE_OK"))),
            "expected created file in sandbox changes (count={})",
            changes.len()
        );
        assert!(!root.path().join("written.txt").exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires the platform sandbox and a standard user"]
    fn platform_sandbox_can_write_to_stage_and_cannot_read_the_host_fixture() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = root.path().join(".env");
        fs::write(&outside, "synthetic")?;
        let workspace = Workspace::prepare(root.path())?;
        #[cfg(windows)]
        let command = {
            let system = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            let mut command = Command::new(system.join("System32").join("cmd.exe"));
            command.args(["/d", "/c", "echo ok>safe.txt"]);
            command
        };
        #[cfg(unix)]
        let (command, _) = tasks::shell(&format!(
            "if test -r '{}'; then exit 17; fi; printf ok > safe.txt",
            outside.display().to_string().replace('\'', "'\"'\"'"),
        ))?;
        workspace.probe(Path::new(""), &command)?;
        let output = workspace.execute(Path::new(""), &command, 8, &AtomicBool::new(false))?;
        assert!(output.success, "{}", output.text);
        assert_eq!(
            fs::read_to_string(workspace.temp.path().join("work/safe.txt"))?.trim(),
            "ok"
        );
        #[cfg(windows)]
        {
            let system = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            let mut compare = Command::new(system.join("System32").join("fc.exe"));
            compare.arg("/b").arg("safe.txt").arg(&outside);
            let output = workspace.execute(Path::new(""), &compare, 8, &AtomicBool::new(false))?;
            assert!(output.text.contains("exit code: 2"), "{}", output.text);
        }
        assert!(!root.path().join("safe.txt").exists());
        Ok(())
    }
}
