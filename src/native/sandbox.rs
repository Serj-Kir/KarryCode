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

pub(super) struct Workspace {
    temp: tempfile::TempDir,
    before: Snapshot,
    baseline: super::writes::Baseline,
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
        let before = snapshot(root, Some(&work), Some(cancel))?;
        let mut baseline = super::writes::Baseline::default();
        for rel in before.keys() {
            let _ = baseline.remember(root, rel);
        }
        Ok(Self {
            temp,
            before,
            baseline,
        })
    }

    pub fn baseline(&self) -> &super::writes::Baseline {
        &self.baseline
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
        return windows::execute(self.temp.path(), relative, command, timeout, cancel);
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
        return windows::execute_streamed(
            self.temp.path(),
            relative,
            command,
            timeout,
            cancel,
            sink,
        );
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
            windows::probe_cancellable(self.temp.path(), relative, command, cancel, 12, true)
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
            )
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
        return windows::probe_cancellable(self.temp.path(), relative, command, cancel, 15, false);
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
        let after = snapshot(&work, None, None)?;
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

fn snapshot(root: &Path, copy_to: Option<&Path>, cancel: Option<&AtomicBool>) -> Result<Snapshot> {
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
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        matches!(
                            name,
                            ".karrycode-tmp"
                                | ".karrycode-runtime"
                                | "target"
                                | "node_modules"
                                | ".venv"
                                | "__pycache__"
                                | ".pytest_cache"
                        )
                    })
            {
                continue;
            }
            entries += 1;
            ensure!(
                entries <= 8_000,
                "Project has too many files for a temporary sandbox"
            );
            if metadata.is_dir() {
                if let Some(copy) = copy_to {
                    fs::create_dir(copy.join(&path))?;
                }
                pending.push(path);
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
                ensure!(
                    total <= 128 * 1024 * 1024,
                    "Project exceeds the temporary sandbox size limit"
                );
                if let Some(copy) = copy_to {
                    fs::copy(entry.path(), copy.join(&path))?;
                }
                if metadata.len() <= 1024 * 1024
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
        let before = snapshot(root.path(), Some(&stage), None)?;
        assert!(!stage.join(".env").exists());
        fs::write(stage.join("notes.txt"), "changed")?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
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
        let before = snapshot(root.path(), Some(&stage), None)?;
        fs::write(stage.join("notes.txt"), b"bin\0ary")?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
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
        let before = snapshot(root.path(), Some(&stage), None)?;
        fs::remove_file(stage.join("notes.txt"))?;
        std::os::unix::fs::symlink("missing-target", stage.join("notes.txt"))?;
        let workspace = Workspace {
            temp,
            before,
            baseline: super::super::writes::Baseline::default(),
        };
        // `exists()` would call this missing and delete the project file.
        assert!(workspace.changes().is_err());
        assert_eq!(fs::read_to_string(root.path().join("notes.txt"))?, "before");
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
