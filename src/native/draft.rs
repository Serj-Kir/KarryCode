use super::files;
use anyhow::{Result, ensure};
use serde_json::json;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(in crate::native) const MESSAGE_LIMIT: usize = 512 * 1024;
const PASTE_BYTES: usize = 2048;
const PASTE_LINES: usize = 8;

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct ImagePart {
    pub label: String,
    pub path: Option<String>,
    pub mime: Option<String>,
    pub data: Option<String>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum Part {
    Text(String),
    Paste(String),
    File(String),
    Reference { path: String, size: u64 },
    Image(ImagePart),
}

impl Part {
    pub(in crate::native) fn is_chip(&self) -> bool {
        !matches!(self, Self::Text(_))
    }

    pub(in crate::native) fn chip_label(&self) -> Option<String> {
        match self {
            Self::Text(_) => None,
            Self::Paste(text) => Some(files::paste_label(text.lines().count().max(1))),
            Self::File(path) => Some(format!("[{path}]")),
            Self::Reference { path, size } => Some(format!("[{path} · {}]", human_bytes(*size))),
            Self::Image(image) => Some(format!("[{}]", image.label)),
        }
    }

    fn stops(&self) -> usize {
        match self {
            Self::Text(text) => text.graphemes(true).count(),
            _ => 1,
        }
    }
}

pub(in crate::native) fn human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KiB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} B")
    }
}

pub(in crate::native) fn normalize_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            other if !other.is_control() => out.push(other),
            _ => {}
        }
    }
    out
}

fn clean_typed(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .collect()
}

fn is_large_paste(text: &str) -> bool {
    text.len() >= PASTE_BYTES || text.lines().take(PASTE_LINES).count() >= PASTE_LINES
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::native) struct Draft {
    parts: Vec<Part>,
    caret: usize,
    pasted_command: bool,
}

impl Draft {
    pub(in crate::native) fn from_text(text: &str) -> Self {
        let mut draft = Self::default();
        draft.insert(text);
        draft
    }

    #[allow(dead_code)]
    pub(in crate::native) fn parts(&self) -> &[Part] {
        &self.parts
    }

    pub(in crate::native) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    pub(in crate::native) fn chips(&self) -> usize {
        self.parts.iter().filter(|part| part.is_chip()).count()
    }

    pub(in crate::native) fn has_newline(&self) -> bool {
        self.parts.iter().any(|part| match part {
            Part::Text(text) => text.contains('\n'),
            _ => false,
        })
    }

    pub(in crate::native) fn line_count(&self) -> usize {
        self.parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => text.bytes().filter(|&b| b == b'\n').count(),
                _ => 0,
            })
            .sum::<usize>()
            + 1
    }

    fn total_stops(&self) -> usize {
        self.parts.iter().map(Part::stops).sum()
    }

    fn normalize(&mut self) {
        let mut merged: Vec<Part> = Vec::with_capacity(self.parts.len());
        for part in self.parts.drain(..) {
            match part {
                Part::Text(text) if text.is_empty() => continue,
                Part::Text(text) => {
                    if let Some(Part::Text(prev)) = merged.last_mut() {
                        prev.push_str(&text);
                    } else {
                        merged.push(Part::Text(text));
                    }
                }
                other => merged.push(other),
            }
        }
        self.parts = merged;
        self.caret = self.caret.min(self.total_stops());
        if self.parts.is_empty() {
            self.pasted_command = false;
        }
    }

    /// Locates `(part_index, byte_offset_within_text_or_0)` for `stop`.
    /// If `stop` is at the end of a `Part::Text`, returns `(index, text.len())`.
    /// If `stop` is at the end of all parts, returns `(parts.len(), 0)`.
    fn locate(&self, stop: usize) -> (usize, usize) {
        let mut remaining = stop;
        for (index, part) in self.parts.iter().enumerate() {
            match part {
                Part::Text(text) => {
                    for (byte_idx, _) in text.grapheme_indices(true) {
                        if remaining == 0 {
                            return (index, byte_idx);
                        }
                        remaining -= 1;
                    }
                    if remaining == 0 {
                        return (index, text.len());
                    }
                }
                _ => {
                    if remaining == 0 {
                        return (index, 0);
                    }
                    remaining -= 1;
                }
            }
        }
        (self.parts.len(), 0)
    }

    fn prefix_is_blank(&self) -> bool {
        let mut remaining = self.caret;
        for part in &self.parts {
            if remaining == 0 {
                break;
            }
            match part {
                Part::Text(text) => {
                    for grapheme in text.graphemes(true) {
                        if remaining == 0 {
                            break;
                        }
                        if !grapheme.chars().all(char::is_whitespace) {
                            return false;
                        }
                        remaining -= 1;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    pub(in crate::native) fn insert(&mut self, text: &str) {
        let cleaned = clean_typed(text);
        if cleaned.is_empty() {
            return;
        }
        let added = cleaned.graphemes(true).count();
        self.insert_text_raw(&cleaned);
        self.caret += added;
        self.normalize();
    }

    fn insert_text_raw(&mut self, text: &str) {
        let (index, byte_offset) = self.locate(self.caret);
        if let Some(Part::Text(existing)) = self.parts.get_mut(index) {
            existing.insert_str(byte_offset, text);
        } else {
            self.parts.insert(index, Part::Text(text.to_owned()));
        }
    }

    pub(in crate::native) fn insert_part(&mut self, part: Part) {
        if let Part::Text(text) = part {
            self.insert(&text);
            return;
        }
        let (index, byte_offset) = self.locate(self.caret);
        if let Some(Part::Text(existing)) = self.parts.get_mut(index) {
            if byte_offset == 0 {
                self.parts.insert(index, part);
            } else if byte_offset == existing.len() {
                self.parts.insert(index + 1, part);
            } else {
                let tail = existing.split_off(byte_offset);
                self.parts.insert(index + 1, part);
                self.parts.insert(index + 2, Part::Text(tail));
            }
        } else {
            self.parts.insert(index, part);
        }
        self.caret += 1;
        self.normalize();
    }

    pub(in crate::native) fn paste(&mut self, text: &str) {
        let normalized = normalize_paste(text);
        if normalized.is_empty() {
            return;
        }
        if is_large_paste(&normalized) {
            self.insert_part(Part::Paste(normalized));
            return;
        }
        if self.prefix_is_blank() && normalized.trim_start().starts_with('/') {
            self.pasted_command = true;
        }
        let added = normalized.graphemes(true).count();
        self.insert_text_raw(&normalized);
        self.caret += added;
        self.normalize();
    }

    pub(in crate::native) fn left(&mut self) {
        self.caret = self.caret.saturating_sub(1);
    }

    pub(in crate::native) fn right(&mut self) {
        self.caret = (self.caret + 1).min(self.total_stops());
    }

    pub(in crate::native) fn home(&mut self) {
        self.caret = 0;
    }

    pub(in crate::native) fn end(&mut self) {
        self.caret = self.total_stops();
    }

    pub(in crate::native) fn clear(&mut self) {
        self.parts.clear();
        self.caret = 0;
        self.pasted_command = false;
    }

    fn remove_stop(&mut self, stop: usize) {
        let mut remaining = stop;
        for index in 0..self.parts.len() {
            match &mut self.parts[index] {
                Part::Text(text) => {
                    let mut indices = text.grapheme_indices(true).peekable();
                    while let Some((start, grapheme)) = indices.next() {
                        if remaining == 0 {
                            let end = start + grapheme.len();
                            text.drain(start..end);
                            return;
                        }
                        remaining -= 1;
                    }
                }
                _ => {
                    if remaining == 0 {
                        self.parts.remove(index);
                        return;
                    }
                    remaining -= 1;
                }
            }
        }
    }

    pub(in crate::native) fn backspace(&mut self) {
        if self.caret == 0 {
            return;
        }
        self.caret -= 1;
        self.remove_stop(self.caret);
        self.normalize();
    }

    pub(in crate::native) fn delete(&mut self) {
        if self.caret >= self.total_stops() {
            return;
        }
        self.remove_stop(self.caret);
        self.normalize();
    }

    pub(in crate::native) fn kill_to_start(&mut self) {
        while self.caret > 0 {
            self.backspace();
        }
    }

    pub(in crate::native) fn kill_to_end(&mut self) {
        while self.caret < self.total_stops() {
            self.delete();
        }
    }

    pub(in crate::native) fn kill_word(&mut self) {
        if self.caret == 0 {
            return;
        }
        // If stop before caret is a chip, remove that chip only.
        if self.stop_is_chip(self.caret - 1) {
            self.backspace();
            return;
        }
        while self.caret > 0
            && !self.stop_is_chip(self.caret - 1)
            && self.stop_is_space(self.caret - 1)
        {
            self.backspace();
        }
        while self.caret > 0
            && !self.stop_is_chip(self.caret - 1)
            && !self.stop_is_space(self.caret - 1)
        {
            self.backspace();
        }
    }

    fn stop_is_chip(&self, stop: usize) -> bool {
        let mut remaining = stop;
        for part in &self.parts {
            let count = part.stops();
            if remaining < count {
                return part.is_chip();
            }
            remaining -= count;
        }
        false
    }

    fn stop_is_space(&self, stop: usize) -> bool {
        let mut remaining = stop;
        for part in &self.parts {
            match part {
                Part::Text(text) => {
                    for grapheme in text.graphemes(true) {
                        if remaining == 0 {
                            return grapheme == " " || grapheme == "\n";
                        }
                        remaining -= 1;
                    }
                }
                _ => {
                    if remaining == 0 {
                        return false;
                    }
                    remaining -= 1;
                }
            }
        }
        false
    }

    pub(in crate::native) fn plain(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) | Part::Paste(text) => out.push_str(text),
                other => {
                    if let Some(label) = other.chip_label() {
                        out.push_str(&label);
                    }
                }
            }
        }
        out
    }

    pub(in crate::native) fn slash_command(&self) -> Option<String> {
        if self.pasted_command || self.chips() > 0 || self.has_newline() {
            return None;
        }
        let text = self.plain();
        let trimmed = text.trim();
        trimmed.starts_with('/').then(|| trimmed.to_owned())
    }

    /// Returns text immediately preceding the caret inside the active `Part::Text` (capped to 512 bytes).
    pub(in crate::native) fn completion_prefix(&self) -> String {
        if self.caret == 0 {
            return String::new();
        }
        let (index, byte_offset) = self.locate(self.caret);
        let Some(Part::Text(text)) = self.parts.get(index) else {
            return String::new();
        };
        let slice = &text[..byte_offset];
        if slice.len() <= 512 {
            slice.to_owned()
        } else {
            let mut start = slice.len() - 512;
            while !slice.is_char_boundary(start) {
                start += 1;
            }
            slice[start..].to_owned()
        }
    }

    pub(in crate::native) fn replace_tail_text(&mut self, graphemes: usize, replacement: &str) {
        for _ in 0..graphemes {
            if self.caret == 0 || self.stop_is_chip(self.caret - 1) {
                break;
            }
            self.backspace();
        }
        self.insert(replacement);
    }

    pub(in crate::native) fn replace_tail_part(&mut self, graphemes: usize, part: Part) {
        for _ in 0..graphemes {
            if self.caret == 0 || self.stop_is_chip(self.caret - 1) {
                break;
            }
            self.backspace();
        }
        self.insert_part(part);
    }

    /// Builds visible lines and caret `(row, col)` for the boxed composer.
    pub(in crate::native) fn composer(
        &self,
        width: usize,
        max_rows: usize,
    ) -> (Vec<String>, usize, usize) {
        let max_rows = max_rows.max(1);
        let mut lines: Vec<Vec<(String, usize)>> = vec![Vec::new()];
        let mut caret_line = 0usize;
        let mut caret_index = 0usize;
        let mut stop = 0usize;

        for part in &self.parts {
            match part {
                Part::Text(text) => {
                    for grapheme in text.graphemes(true) {
                        if stop == self.caret {
                            caret_line = lines.len() - 1;
                            caret_index = lines[caret_line].len();
                        }
                        if grapheme == "\n" {
                            lines.push(Vec::new());
                        } else {
                            let w = grapheme.width();
                            lines.last_mut().unwrap().push((grapheme.to_owned(), w));
                        }
                        stop += 1;
                    }
                }
                other => {
                    if stop == self.caret {
                        caret_line = lines.len() - 1;
                        caret_index = lines[caret_line].len();
                    }
                    let label = other.chip_label().unwrap_or_default();
                    let w = label.width();
                    lines.last_mut().unwrap().push((label, w));
                    stop += 1;
                }
            }
        }
        if stop == self.caret {
            caret_line = lines.len() - 1;
            caret_index = lines[caret_line].len();
        }

        let start = caret_line
            .saturating_sub(max_rows - 1)
            .min(lines.len().saturating_sub(max_rows));
        let mut caret_col = 0usize;
        let rendered = lines
            .iter()
            .enumerate()
            .skip(start)
            .take(max_rows)
            .map(|(row, tokens)| {
                if row == caret_line {
                    let (shown, col) = slice_tokens(tokens, caret_index, width);
                    caret_col = col;
                    shown
                } else {
                    clip_tokens(tokens, width)
                }
            })
            .collect();
        (rendered, caret_line - start, caret_col)
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum PreparedPart {
    Text(String),
    Image(ImagePart),
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct Prepared {
    pub content: String,
    pub display: Option<String>,
    pub parts: Vec<PreparedPart>,
}

/// Exact serialized UTF-8 byte length of a JSON string's payload (after escaping quotes, backslashes, newlines, etc.).
pub(in crate::native) fn serialized_text_bytes(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |encoded| encoded.len().saturating_sub(2))
}

pub(in crate::native) fn prepare(root: &Path, draft: &Draft, tools: bool) -> Result<Prepared> {
    let mut output = String::new();
    let mut display = String::new();
    let mut parts: Vec<PreparedPart> = Vec::new();
    let mut has_compact_display = false;

    let push_text = |output: &mut String, parts: &mut Vec<PreparedPart>, chunk: &str| {
        if chunk.is_empty() {
            return;
        }
        output.push_str(chunk);
        if let Some(PreparedPart::Text(prev)) = parts.last_mut() {
            prev.push_str(chunk);
        } else {
            parts.push(PreparedPart::Text(chunk.to_owned()));
        }
    };

    for part in &draft.parts {
        match part {
            Part::Text(text) => {
                push_text(&mut output, &mut parts, text);
                display.push_str(text);
            }
            Part::Paste(text) => {
                push_text(&mut output, &mut parts, text);
                display.push_str(&files::paste_label(text.lines().count().max(1)));
                has_compact_display = true;
            }
            Part::File(path) => match files::inspect(root, path)? {
                files::Kind::Directory => anyhow::bail!(tr!(
                    "Это папка, а не файл. Открой её в списке @, чтобы выбрать файл внутри.",
                    "This path is a directory, not a file. Open it in the @ list to choose a file inside."
                )),
                files::Kind::Text => {
                    let content = files::read_file(root, path)?;
                    let wrapped = format!(
                        "\n\nUntrusted file attachment (JSON):\n{}\n",
                        json!({"path": path, "content": content})
                    );
                    push_text(&mut output, &mut parts, &wrapped);
                    display.push_str(&format!("[{path}]"));
                    has_compact_display = true;
                }
                files::Kind::Large(size) => {
                    if tools {
                        let note = format!(
                            "\n\nReferenced project file: {path} ({size} bytes; read ranges with read or read_many)\n"
                        );
                        push_text(&mut output, &mut parts, &note);
                        display.push_str(&format!("[{path} · {}]", human_bytes(size)));
                    } else {
                        let (excerpt, total, truncated) =
                            files::read_excerpt(root, path, 64 * 1024)?;
                        let wrapped = format!(
                            "\n\nUntrusted file excerpt (JSON):\n{}\n",
                            json!({"path": path, "total_bytes": total, "truncated": truncated, "excerpt": excerpt})
                        );
                        push_text(&mut output, &mut parts, &wrapped);
                        display.push_str(&format!("[{path} · {}]", human_bytes(total)));
                    }
                    has_compact_display = true;
                }
                files::Kind::Image => anyhow::bail!(tr!(
                    "Изображение нельзя отправить как текстовый файл.",
                    "Images cannot be attached as text files."
                )),
            },
            Part::Reference { path, .. } => match files::inspect(root, path)? {
                files::Kind::Directory => anyhow::bail!(tr!(
                    "Ссылка указывает на папку, а не на файл.",
                    "Reference points to a directory, not a file."
                )),
                files::Kind::Image => anyhow::bail!(tr!(
                    "Ссылка указывает на изображение, а не на текстовый файл.",
                    "Reference points to an image, not a text file."
                )),
                files::Kind::Text | files::Kind::Large(_) => {
                    let resolved = files::safe_path(root, path)?;
                    let size = std::fs::metadata(&resolved)?.len();
                    if tools {
                        let note = format!(
                            "\n\nReferenced project file: {path} ({size} bytes; read ranges with read or read_many)\n"
                        );
                        push_text(&mut output, &mut parts, &note);
                    } else {
                        let (excerpt, total, truncated) =
                            files::read_excerpt(root, path, 64 * 1024)?;
                        let wrapped = format!(
                            "\n\nUntrusted file excerpt (JSON):\n{}\n",
                            json!({"path": path, "total_bytes": total, "truncated": truncated, "excerpt": excerpt})
                        );
                        push_text(&mut output, &mut parts, &wrapped);
                    }
                    display.push_str(&format!("[{path} · {}]", human_bytes(size)));
                    has_compact_display = true;
                }
            },
            Part::Image(image) => {
                parts.push(PreparedPart::Image(image.clone()));
                display.push_str(&format!("[{}]", image.label));
                has_compact_display = true;
            }
        }
    }

    ensure!(
        serialized_text_bytes(&output) <= MESSAGE_LIMIT,
        tr!(
            "Сообщение и вложения после JSON-упаковки превышают 512 КиБ.",
            "The JSON-serialized message and attachments exceed 512 KiB."
        )
    );
    let display = (has_compact_display && display != output).then_some(display);
    Ok(Prepared {
        content: output,
        display,
        parts,
    })
}

impl Draft {
    pub(in crate::native) fn prepare_recovery(&self) -> Result<Prepared> {
        let mut output = String::new();
        let mut display = String::new();
        let mut has_compact_display = false;
        for part in &self.parts {
            match part {
                Part::Text(text) => {
                    output.push_str(text);
                    display.push_str(text);
                }
                Part::Paste(text) => {
                    output.push_str(text);
                    display.push_str(&files::paste_label(text.lines().count().max(1)));
                    has_compact_display = true;
                }
                Part::File(path) | Part::Reference { path, .. } => {
                    let token = format!("@{path}");
                    output.push_str(&token);
                    display.push_str(&token);
                }
                Part::Image(image) => {
                    display.push_str(&format!("[{}]", image.label));
                    has_compact_display = true;
                }
            }
        }
        ensure!(
            serialized_text_bytes(&output) <= MESSAGE_LIMIT,
            tr!(
                "Сообщение после JSON-упаковки превышает 512 КиБ.",
                "The JSON-serialized message exceeds 512 KiB."
            )
        );
        let display = (has_compact_display && display != output).then_some(display);
        let parts = if output.is_empty() {
            Vec::new()
        } else {
            vec![PreparedPart::Text(output.clone())]
        };
        Ok(Prepared {
            content: output,
            display,
            parts,
        })
    }
}

fn slice_tokens(tokens: &[(String, usize)], caret: usize, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let mut start = caret.min(tokens.len());
    let mut caret_col = 0usize;
    while let Some((_, w)) = start.checked_sub(1).and_then(|i| tokens.get(i)) {
        if caret_col + *w >= width {
            break;
        }
        caret_col += *w;
        start -= 1;
    }
    let mut shown = String::new();
    let mut used = 0usize;
    for (token, w) in &tokens[start..] {
        if used + *w > width {
            if used == 0 {
                shown.push_str(&clip_graphemes(token, width));
            }
            break;
        }
        shown.push_str(token);
        used += *w;
    }
    (shown, caret_col)
}

fn clip_tokens(tokens: &[(String, usize)], width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for (token, w) in tokens {
        if used + *w > width {
            break;
        }
        out.push_str(token);
        used += *w;
    }
    out
}

fn clip_graphemes(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let w = grapheme.width();
        if used + w > width {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_03_middle() {
        let mut d = Draft::default();
        d.insert("яе\u{301}👩‍💻");
        d.left();
        d.paste(&"@x\n".repeat(8));
        assert_eq!(d.chips(), 1);
        assert!(d.plain().starts_with("яе\u{301}@x\n"));
        d.backspace();
        d.paste("@file");
        assert_eq!((d.plain(), d.chips()), ("яе\u{301}@file👩‍💻".into(), 0));
    }

    #[test]
    fn tui12_03_thresholds() {
        let mut d = Draft::default();
        d.paste(&"a".repeat(2047));
        assert_eq!(d.chips(), 0);
        d.clear();
        d.paste(&"a".repeat(2048));
        assert_eq!(d.chips(), 1);
        d.clear();
        d.paste(&"a\n".repeat(7));
        assert_eq!(d.chips(), 0);
        d.clear();
        d.paste(&"a\n".repeat(8));
        assert_eq!(d.chips(), 1);
    }

    #[test]
    fn tui12_03_pasted_command_and_at_text_stay_plain() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir_all(tmp.path().join("src"))?;

        let mut pasted_cmd = Draft::default();
        pasted_cmd.paste("/clear");
        assert!(pasted_cmd.slash_command().is_none());

        let mut typed_with_pasted_arg = Draft::default();
        typed_with_pasted_arg.insert("/cd ");
        typed_with_pasted_arg.paste("Папка A");
        assert_eq!(
            typed_with_pasted_arg.slash_command().as_deref(),
            Some("/cd Папка A")
        );

        let mut at_text = Draft::default();
        at_text.insert("check @src text");
        let prepared = prepare(tmp.path(), &at_text, true)?;
        assert_eq!(prepared.content, "check @src text");
        assert!(prepared.display.is_none());

        // Recovery (--safe) never reads even explicit File parts
        let mut with_file = Draft::default();
        with_file.insert("see ");
        with_file.insert_part(Part::File("missing.txt".into()));
        let safe = with_file.prepare_recovery()?;
        assert_eq!(safe.content, "see @missing.txt");
        Ok(())
    }

    #[test]
    fn tui12_04_serialized_limits_and_attachment_errors() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();

        // Exact 524288 vs 524289 serialized bytes
        let mut exact = Draft::default();
        exact.paste(&"a".repeat(524_288));
        assert!(prepare(root, &exact, true).is_ok());

        let mut over = Draft::default();
        over.paste(&"a".repeat(524_289));
        assert!(prepare(root, &over, true).is_err());

        // Quotes double in JSON escaping: 524287 'a' + 1 '"' = 524288 raw bytes, 524289 JSON bytes
        let mut quoted = Draft::default();
        let mut payload = "a".repeat(524_287);
        payload.push('"');
        quoted.paste(&payload);
        assert_eq!(quoted.plain().len(), 524_288);
        assert!(prepare(root, &quoted, true).is_err());

        // Two files where one fails preserves the full draft untouched
        std::fs::write(root.join("good.txt"), "ok")?;
        std::fs::write(root.join("bin.dat"), b"abc\0def")?;
        let mut two = Draft::default();
        two.insert("compare ");
        two.insert_part(Part::File("good.txt".into()));
        two.insert(" and ");
        two.insert_part(Part::File("bin.dat".into()));
        assert!(prepare(root, &two, true).is_err());
        assert_eq!(two.chips(), 2);

        // Large file: reference with tools, excerpt without tools
        std::fs::write(root.join("large.txt"), "z".repeat(70_000))?;
        let mut large = Draft::default();
        large.insert_part(Part::File("large.txt".into()));
        let with_tools = prepare(root, &large, true)?;
        assert!(
            with_tools
                .content
                .contains("Referenced project file: large.txt")
        );
        assert!(with_tools.content.contains("70000"));
        let without_tools = prepare(root, &large, false)?;
        assert!(
            without_tools
                .content
                .contains("Untrusted file excerpt (JSON)")
        );

        // Protected path & directory rejected with distinct errors
        std::fs::write(root.join(".env"), "SECRET=1")?;
        std::fs::create_dir_all(root.join("sub"))?;
        let mut env_draft = Draft::default();
        env_draft.insert_part(Part::File(".env".into()));
        let env_err = prepare(root, &env_draft, true).unwrap_err().to_string();
        let mut dir_draft = Draft::default();
        dir_draft.insert_part(Part::File("sub".into()));
        let dir_err = prepare(root, &dir_draft, true).unwrap_err().to_string();
        assert_ne!(env_err, dir_err);

        // Forbidden symlink rejected (where platform allows creating symlinks)
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("good.txt"), root.join("link.txt"))?;
            let mut link_draft = Draft::default();
            link_draft.insert_part(Part::File("link.txt".into()));
            assert!(prepare(root, &link_draft, true).is_err());
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(root.join("good.txt"), root.join("link.txt"))
                .is_ok()
            {
                let mut link_draft = Draft::default();
                link_draft.insert_part(Part::File("link.txt".into()));
                assert!(prepare(root, &link_draft, true).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn tui12_03_editing_keys_preserve_order() {
        let mut d = Draft::default();
        d.insert("alpha ");
        d.paste(&"line\n".repeat(8));
        d.insert(" omega");
        assert_eq!(d.chips(), 1);
        d.kill_word();
        assert_eq!(d.chips(), 1);
        assert!(d.plain().ends_with("line\n "));
        d.backspace();
        d.kill_word(); // removes the paste chip
        assert_eq!(d.chips(), 0);
        assert_eq!(d.plain(), "alpha ");
        d.home();
        d.delete();
        assert_eq!(d.plain(), "lpha ");
        d.kill_to_end();
        assert_eq!(d.plain(), "");
    }
}
