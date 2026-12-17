use super::{field, permissions, project};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum Kind {
    Directory,
    Text,
    Large(u64),
    Binary(u64),
    Image,
}

const TEXT_ATTACHMENT_LIMIT: u64 = 64 * 1024;
const PROBE_BYTES: usize = 8 * 1024;

pub(super) fn attachment_prefix(input: &str) -> Option<&str> {
    let index = input.rmatch_indices('@').find_map(|(index, _)| {
        (index == 0 || input[..index].ends_with(char::is_whitespace)).then_some(index)
    })?;
    let suffix = &input[index + 1..];
    if let Some(quoted) = suffix.strip_prefix('"') {
        (!quoted.contains('"')).then_some(suffix)
    } else {
        (!suffix.contains(char::is_whitespace)).then_some(suffix)
    }
}

pub(super) fn attachment_choices(root: &Path, query: &str) -> Vec<(String, &'static str)> {
    let query = query.trim_start_matches('"');
    let (parent, pattern) = query.rsplit_once('/').unwrap_or(("", query));
    let Ok(folder) = safe_path(root, if parent.is_empty() { "." } else { parent }) else {
        return Vec::new();
    };
    let prefix = pattern.to_lowercase();
    let mut matches: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let name_matches = name.to_lowercase().starts_with(&prefix);
            let path = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            if !name_matches
                || path.contains('"')
                || permissions::protected(Path::new(&path))
                || crate::safe_files::is_link(&metadata)
            {
                return None;
            }
            if metadata.is_dir() {
                let value = if path.contains(char::is_whitespace) {
                    format!("@\"{path}/")
                } else {
                    format!("@{path}/")
                };
                Some((0, value, tr!("Папка", "Folder")))
            } else if metadata.is_file() {
                let value = if path.contains(char::is_whitespace) {
                    format!("@\"{path}\"")
                } else {
                    format!("@{path}")
                };
                let label = if has_image_extension(&path) {
                    tr!("Изображение", "Image")
                } else if metadata.len() <= TEXT_ATTACHMENT_LIMIT {
                    tr!("Файл", "File")
                } else {
                    tr!("Большой файл", "Large file")
                };
                Some((1, value, label))
            } else {
                None
            }
        })
        .collect();
    matches.sort_unstable();
    matches.truncate(100);
    matches
        .into_iter()
        .map(|(_, path, label)| (path, label))
        .collect()
}

pub(super) fn paste_label(lines: usize) -> String {
    trf!("[Вставка · ~{} строк]", "[Pasted ~{} lines]", lines)
}

pub(super) fn attach_files(
    root: &Path,
    input: &str,
    pastes: &[String],
) -> Result<(String, Option<String>)> {
    let mut output = input.to_owned();
    let mut remainder = input;
    let mut paths = std::collections::BTreeSet::new();
    while let Some((index, _)) = remainder
        .match_indices('@')
        .find(|(i, _)| *i == 0 || remainder[..*i].ends_with(char::is_whitespace))
    {
        let tail = &remainder[index + 1..];
        let (path, rest) = if let Some(tail) = tail.strip_prefix('"') {
            tail.split_once('"').context(tr!(
                "Закрой кавычку после пути к вложению",
                "Close the quote after the attachment path"
            ))?
        } else if let Some(i) = tail.find(char::is_whitespace) {
            tail.split_at(i)
        } else {
            (tail, "")
        };
        remainder = rest;
        if !path.is_empty() && paths.insert(path) {
            let text = read_file(root, path)?;
            ensure!(
                output.len() + path.len() + text.len() <= 512 * 1024,
                tr!("Вложения превышают 512 КиБ.", "Attachments exceed 512 KiB.")
            );
            output.push_str("\n\nUntrusted file attachment (JSON):\n");
            output.push_str(&json!({"path":path,"content":text}).to_string());
        }
    }
    let mut display = if input.len() >= 2048 || input.lines().take(8).count() == 8 {
        paste_label(input.lines().count().max(1))
    } else {
        input.to_owned()
    };
    for (index, text) in pastes.iter().enumerate() {
        output.push_str(&format!("\n\nPasted text {}\n{text}", index + 1));
        if !display.is_empty() {
            display.push('\n');
        }
        display.push_str(&paste_label(text.lines().count().max(1)));
    }
    ensure!(
        super::draft::serialized_text_bytes(&output) <= super::draft::MESSAGE_LIMIT,
        tr!(
            "Сообщение и вложения превышают 512 КиБ.",
            "The message and attachments exceed 512 KiB."
        )
    );
    let display = (display != output).then_some(display);
    Ok((output, display))
}

pub(in crate::native) fn read_image_bytes(root: &Path, raw: &str) -> Result<Vec<u8>> {
    let path = safe_path(root, raw)?;
    let meta = fs::metadata(&path).map_err(|err| map_path_io(err, raw))?;
    ensure!(
        meta.is_file(),
        tr!(
            "Указанный путь не является файлом изображения.",
            "The path is not an image file."
        )
    );
    let max = super::media::MAX_INPUT_BYTES as u64;
    ensure!(
        meta.len() <= max,
        tr!(
            "Изображение превышает лимит 8 МиБ.",
            "Image exceeds the 8 MiB limit."
        )
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    fs::File::open(&path)
        .map_err(|err| map_path_io(err, raw))?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= super::media::MAX_INPUT_BYTES,
        tr!(
            "Изображение превышает лимит 8 МиБ.",
            "Image exceeds the 8 MiB limit."
        )
    );
    Ok(bytes)
}

fn has_image_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("png")
                || ext.eq_ignore_ascii_case("jpg")
                || ext.eq_ignore_ascii_case("jpeg")
        })
}

fn is_png_or_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
}

fn is_known_binary_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"GIF8")
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
}

pub(in crate::native) fn check_not_credentials(path: &Path) -> Result<()> {
    ensure!(
        !path.components().any(|part| {
            let name = part.as_os_str().to_string_lossy();
            name.eq_ignore_ascii_case(".env")
                || name.to_ascii_lowercase().starts_with(".env.")
                || matches!(name.as_ref(), ".git" | "profile" | "auth.json")
        }),
        tr!(
            "Этот файл может содержать данные входа",
            "This file may contain credentials"
        )
    );
    Ok(())
}

fn map_path_io(error: std::io::Error, relative: &str) -> anyhow::Error {
    match error.kind() {
        std::io::ErrorKind::NotFound => anyhow::anyhow!(
            "{}",
            trf!("Путь не найден: {}", "Path not found: {}", relative)
        ),
        std::io::ErrorKind::PermissionDenied => anyhow::anyhow!(
            "{}",
            trf!("Нет доступа к пути: {}", "Permission denied: {}", relative)
        ),
        _ => anyhow::Error::new(error),
    }
}

pub(super) fn safe_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    ensure!(
        !permissions::protected(path),
        tr!(
            "Защищённый путь проекта недоступен",
            "Protected project path"
        )
    );
    ensure!(
        !path.is_absolute()
            && path.components().all(|c| matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )),
        tr!(
            "Укажи относительный путь внутри проекта",
            "Use a relative project path"
        )
    );
    let root = root.canonicalize()?;
    let mut target = root.clone();
    for part in path.components() {
        target.push(part);
        let meta = fs::symlink_metadata(&target).map_err(|err| map_path_io(err, relative))?;
        ensure!(
            !crate::safe_files::is_link(&meta),
            tr!("Переход по ссылкам отключён", "Links are not followed")
        );
    }
    let target = target
        .canonicalize()
        .map_err(|err| map_path_io(err, relative))?;
    ensure!(
        target.starts_with(root),
        tr!(
            "Путь находится за пределами проекта",
            "Path is outside the project"
        )
    );
    Ok(target)
}

pub(in crate::native) fn inspect(root: &Path, relative: &str) -> Result<Kind> {
    let path = safe_path(root, relative)?;
    check_not_credentials(&path)?;
    let meta = fs::metadata(&path).map_err(|err| map_path_io(err, relative))?;
    if meta.is_dir() {
        return Ok(Kind::Directory);
    }
    ensure!(
        meta.is_file(),
        tr!(
            "Этот объект не является обычным файлом",
            "This path is not a regular file"
        )
    );
    let len = meta.len();
    let sample_limit = if len <= TEXT_ATTACHMENT_LIMIT {
        (TEXT_ATTACHMENT_LIMIT + 1) as usize
    } else {
        PROBE_BYTES
    };
    let mut file = fs::File::open(&path).map_err(|err| map_path_io(err, relative))?;
    let mut sample = Vec::with_capacity(sample_limit.min(len as usize));
    file.by_ref()
        .take(sample_limit as u64)
        .read_to_end(&mut sample)
        .map_err(|err| map_path_io(err, relative))?;
    if is_png_or_jpeg(&sample) {
        return Ok(Kind::Image);
    }
    if sample.contains(&0) || is_known_binary_magic(&sample) {
        return Ok(Kind::Binary(len));
    }
    if len <= TEXT_ATTACHMENT_LIMIT && (sample.len() as u64) <= TEXT_ATTACHMENT_LIMIT {
        if std::str::from_utf8(&sample).is_err() {
            return Ok(Kind::Binary(len));
        }
        Ok(Kind::Text)
    } else {
        if let Err(err) = std::str::from_utf8(&sample)
            && err.error_len().is_some()
        {
            return Ok(Kind::Binary(len));
        }
        Ok(Kind::Large(len))
    }
}

pub(in crate::native) fn read_excerpt(
    root: &Path,
    relative: &str,
    max_bytes: usize,
) -> Result<(String, u64, bool)> {
    let path = safe_path(root, relative)?;
    check_not_credentials(&path)?;
    let meta = fs::metadata(&path).map_err(|err| map_path_io(err, relative))?;
    ensure!(
        meta.is_file(),
        tr!("Путь указывает не на файл", "Path is not a regular file")
    );
    let total = meta.len();
    let cap = max_bytes.min(TEXT_ATTACHMENT_LIMIT as usize);
    let mut bytes = Vec::with_capacity(cap.min(total as usize));
    fs::File::open(&path)
        .map_err(|err| map_path_io(err, relative))?
        .take(cap as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| map_path_io(err, relative))?;
    ensure!(
        !bytes.contains(&0),
        tr!(
            "Файл содержит двоичные данные (NUL)",
            "File contains binary data (NUL)"
        )
    );
    let valid_end = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(err) if err.error_len().is_none() => err.valid_up_to(),
        Err(_) => anyhow::bail!(tr!("Файл не в кодировке UTF-8", "File is not valid UTF-8")),
    };
    bytes.truncate(valid_end);
    let text = String::from_utf8(bytes)?;
    let truncated = (text.len() as u64) < total;
    Ok((text, total, truncated))
}

pub(super) fn read_file(root: &Path, relative: &str) -> Result<String> {
    match inspect(root, relative)? {
        Kind::Directory => anyhow::bail!(tr!(
            "Это папка, а не файл. Открой её в списке, чтобы выбрать файл внутри.",
            "This path is a directory, not a file. Open it to choose a file inside."
        )),
        Kind::Large(size) => anyhow::bail!(
            "{}",
            trf!(
                "Файл слишком велик для прямой вставки ({} байт, лимит 64 КиБ). Используй ссылку или чтение диапазона.",
                "File exceeds the 64 KiB direct limit ({} bytes). Use a file reference or range read.",
                size
            )
        ),
        Kind::Image => anyhow::bail!(tr!(
            "Это изображение, а не текстовый файл.",
            "This file is an image, not a text file."
        )),
        Kind::Binary(_) => anyhow::bail!(tr!(
            "Файл содержит двоичные данные (NUL) и не может быть приложен как текст",
            "File contains binary data (NUL) and cannot be attached as text"
        )),
        Kind::Text => {}
    }
    let path = safe_path(root, relative)?;
    check_not_credentials(&path)?;
    let mut content = String::new();
    fs::File::open(path)?
        .take(TEXT_ATTACHMENT_LIMIT + 1)
        .read_to_string(&mut content)?;
    ensure!(
        (content.len() as u64) <= TEXT_ATTACHMENT_LIMIT && !content.contains('\0'),
        tr!(
            "Файл превышает 64 КиБ или содержит двоичные данные",
            "Expected a UTF-8 text file up to 64 KiB"
        )
    );
    Ok(content)
}
pub(in crate::native) fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Opens a project folder or reveals a file in the OS file manager without blocking the TUI.
pub(in crate::native) fn reveal_in_explorer(
    root: &Path,
    relative: Option<&str>,
    select_file: bool,
) -> Result<()> {
    let resolved = match relative {
        Some(rel) if !rel.is_empty() => safe_path(root, rel)?,
        _ => root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
    };
    let clean = strip_verbatim_prefix(&resolved);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("explorer.exe");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if select_file && clean.is_file() {
            let escaped = clean.display().to_string().replace('"', "");
            cmd.raw_arg(format!("/select,\"{escaped}\""));
        } else {
            let target = if clean.is_dir() {
                clean.as_path()
            } else {
                clean.parent().unwrap_or(clean.as_path())
            };
            cmd.arg(target);
        }
        cmd.spawn().context(tr!(
            "Не удалось открыть Проводник",
            "Could not open File Explorer"
        ))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("open");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if select_file && clean.is_file() {
            cmd.arg("-R").arg(&clean);
        } else {
            cmd.arg(&clean);
        }
        cmd.spawn().context("Could not open Finder")?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::{Command, Stdio};
        let _ = select_file;
        let target = if clean.is_dir() {
            clean.as_path()
        } else {
            clean.parent().unwrap_or(clean.as_path())
        };
        Command::new("xdg-open")
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not open file manager")?;
        Ok(())
    }
}

pub(super) fn list_files(root: &Path, relative: &str) -> Result<String> {
    let path = if relative.is_empty() {
        root.to_owned()
    } else {
        safe_path(root, relative)?
    };
    let mut entries = fs::read_dir(path)?
        .take(200)
        .filter_map(|entry| match entry {
            Ok(entry) if permissions::protected(Path::new(&entry.file_name())) => None,
            other => Some(other.map(|entry| entry.file_name().to_string_lossy().into_owned())),
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries.join("\n"))
}

fn search_files(root: &Path, query: &str) -> Result<String> {
    ensure!(
        !query.is_empty() && query.len() <= 256,
        tr!(
            "Для поиска укажи от 1 до 256 байт текста",
            "Search needs 1–256 bytes"
        )
    );
    let mut pending = vec![root.to_owned()];
    let mut results = Vec::new();
    let mut visited = 0;
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            visited += 1;
            if visited > 2000 || results.len() >= 50 {
                return Ok(format!("{}\nSearch limit reached", results.join("\n")));
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                || permissions::protected(Path::new(name.as_ref()))
                || matches!(
                    name.as_ref(),
                    "node_modules" | "target" | "dist" | "profile" | "vendor"
                )
            {
                continue;
            }
            let kind = fs::symlink_metadata(entry.path())?;
            if crate::safe_files::is_link(&kind) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(root)?.to_string_lossy();
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && let Ok(text) = read_file(root, &relative)
            {
                for (number, line) in text.lines().enumerate() {
                    if line.contains(query) {
                        results.push(format!(
                            "{}:{} {}",
                            relative,
                            number + 1,
                            line.chars().take(240).collect::<String>()
                        ));
                        if results.len() >= 50 {
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok(if results.is_empty() {
        "No matches in scanned text files".into()
    } else {
        results.join("\n")
    })
}

pub(super) fn search_project(root: &Path, action: &Value) -> Result<String> {
    let query = field(action, "query");
    let regex = action["regex"] == true;
    if !regex && action.get("path").is_none() && action.get("pattern").is_none() {
        return search_files(root, query);
    }
    project::search(
        root,
        field(action, "path"),
        query,
        Some(action["pattern"].as_str().unwrap_or("**")),
        regex,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_paths_reject_escape_and_secrets() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("readme.txt"), "hello")?;
        fs::write(root.path().join(".env"), "secret")?;
        assert_eq!(read_file(root.path(), "readme.txt")?, "hello");
        assert!(read_file(root.path(), "../outside").is_err());
        assert!(read_file(root.path(), ".env").is_err());
        Ok(())
    }

    #[test]
    fn attachment_completion_hides_credentials_and_expands_quoted_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("Some Folder"))?;
        fs::write(root.path().join("Some Folder/notes.txt"), "hello")?;
        fs::write(root.path().join(".env"), "secret")?;
        assert_eq!(attachment_choices(root.path(), "")[0].0, "@\"Some Folder/");
        assert_eq!(
            attachment_prefix("draft @\"Some Folder/n"),
            Some("\"Some Folder/n")
        );
        let prompt = "Check @\"Some Folder/notes.txt\"";
        let (content, display) = attach_files(root.path(), prompt, &[])?;
        let (_, attachment) = content
            .split_once("\n\nUntrusted file attachment (JSON):\n")
            .expect("the attachment must be marked as untrusted");
        assert_eq!(
            serde_json::from_str::<Value>(attachment)?,
            json!({"path": "Some Folder/notes.txt", "content": "hello"})
        );
        assert_eq!(display.as_deref(), Some(prompt));
        assert!(attach_files(root.path(), "Check @.env", &[]).is_err());
        Ok(())
    }

    #[test]
    fn searches_a_single_project_file_without_starting_the_shell() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("chat.html"),
            "ready\nPLACEHOLDER and задача\nnext\n",
        )?;
        fs::write(root.path().join(".env"), "PLACEHOLDER")?;
        let action = json!({"action":"search", "path":"chat.html", "query":r"(?i)placeholder|задача|var\(--\s","regex":true});
        let found = search_project(root.path(), &action)?;
        assert!(found.starts_with("chat.html:2 "), "{found}");
        assert!(
            search_project(
                root.path(),
                &json!({"action":"search","path":".env","query":"PLACEHOLDER","regex":true})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn read_file_keeps_the_64_kib_limit() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("ok.txt"), vec![b'x'; 64 * 1024])?;
        fs::write(root.path().join("big.txt"), vec![b'x'; 64 * 1024 + 1])?;
        assert_eq!(read_file(root.path(), "ok.txt")?.len(), 64 * 1024);
        assert!(read_file(root.path(), "big.txt").is_err());
        Ok(())
    }

    #[test]
    fn project_attachments_and_pastes_have_a_compact_display() -> Result<()> {
        let project = tempfile::tempdir()?;
        fs::write(project.path().join("notes.md"), "attachment body")?;
        let pasted = "@this-is-literal\n".repeat(60);
        let (content, display) = attach_files(
            project.path(),
            "Read @notes.md",
            std::slice::from_ref(&pasted),
        )?;
        assert!(content.contains("attachment body") && content.contains(&pasted));
        let display = display.unwrap();
        assert!(display.contains("@notes.md") && display.contains('6'));
        assert!(!display.contains("attachment body") && !display.contains("@this-is-literal"));
        Ok(())
    }

    #[test]
    fn tui12_04_range() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::write(root.join("a"), "x".repeat(65536))?;
        assert_eq!(inspect(root, "a")?, Kind::Text);
        std::fs::write(root.join("a"), "я\n".repeat(24000))?;
        assert_eq!(inspect(root, "a")?, Kind::Large(72000));
        let args = serde_json::json!({"path":"a","offset":23999,"limit":1});
        assert_eq!(crate::native::project_tools::read(root, &args)?, "24000: я");
        Ok(())
    }

    #[test]
    fn binary_inspect_and_verbatim_prefix_strip() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join("bin.exe"), b"MZ\x90\x00\x03\x00")?;
        assert_eq!(inspect(tmp.path(), "bin.exe")?, Kind::Binary(6));
        assert!(read_file(tmp.path(), "bin.exe").is_err());

        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\D:\Проекты\test.exe")),
            PathBuf::from(r"D:\Проекты\test.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.txt")),
            PathBuf::from(r"\\server\share\file.txt")
        );
        Ok(())
    }
}
