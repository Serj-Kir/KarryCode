//! Incremental sanitization, decoding, and secret masking for live command output.

const MAX_ESC_LEN: usize = 4096;
const MAX_CLIXML_BUF: usize = 256 * 1024;
const REDACTED: &str = "[REDACTED]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Undecided,
    Utf8,
    Utf16Le,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    SkipOne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClixmlMode {
    Undecided,
    Plain,
    Active,
}

/// Stateful per-stream decoder and sanitizer that handles chunk boundaries cleanly:
/// split UTF-8/UTF-16 sequences, split CSI/OSC escape sequences, PowerShell CLIXML,
/// and secrets split across consecutive reads.
pub(in crate::native) struct Scrubber {
    secrets: Vec<String>,
    max_secret_len: usize,
    encoding: Encoding,
    raw_buf: Vec<u8>,
    high_surrogate: Option<u16>,
    esc_state: EscState,
    esc_len: usize,
    pending_cr: bool,
    clixml_mode: ClixmlMode,
    clixml_buf: String,
    clixml_emitted_any: bool,
    text_buf: String,
}

impl Scrubber {
    pub(in crate::native) fn new(secrets: &[&str]) -> Self {
        let mut clean_secrets: Vec<String> = secrets
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        clean_secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        clean_secrets.dedup();
        let max_secret_len = clean_secrets.iter().map(String::len).max().unwrap_or(0);
        Self {
            secrets: clean_secrets,
            max_secret_len,
            encoding: Encoding::Undecided,
            raw_buf: Vec::new(),
            high_surrogate: None,
            esc_state: EscState::Normal,
            esc_len: 0,
            pending_cr: false,
            clixml_mode: ClixmlMode::Undecided,
            clixml_buf: String::new(),
            clixml_emitted_any: false,
            text_buf: String::new(),
        }
    }

    pub(in crate::native) fn push(&mut self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        self.raw_buf.extend_from_slice(bytes);
        if self.encoding == Encoding::Undecided {
            if self.raw_buf.len() < 3 {
                // Wait unless we already know it cannot match either BOM.
                let could_be_utf16 =
                    self.raw_buf[0] == 0xFF && (self.raw_buf.len() < 2 || self.raw_buf[1] == 0xFE);
                let could_be_utf8_bom =
                    self.raw_buf[0] == 0xEF && (self.raw_buf.len() < 2 || self.raw_buf[1] == 0xBB);
                if could_be_utf16 || could_be_utf8_bom {
                    return String::new();
                }
            }
            self.decide_encoding();
        }
        let decoded = self.decode_available(false);
        self.ingest_decoded(&decoded, false);
        self.flush_text(false)
    }

    pub(in crate::native) fn finish(&mut self) -> String {
        if self.encoding == Encoding::Undecided {
            self.decide_encoding();
        }
        let decoded = self.decode_available(true);
        self.ingest_decoded(&decoded, true);
        if self.pending_cr {
            self.pending_cr = false;
            self.push_sanitized_char('\n');
        }
        if self.clixml_mode == ClixmlMode::Undecided && !self.clixml_buf.is_empty() {
            let buffered = std::mem::take(&mut self.clixml_buf);
            if buffered.starts_with("#< CLIXML") {
                self.clixml_mode = ClixmlMode::Active;
                let parsed = clixml(&buffered);
                self.text_buf.push_str(&parsed);
            } else {
                self.clixml_mode = ClixmlMode::Plain;
                self.text_buf.push_str(&buffered);
            }
        } else if self.clixml_mode == ClixmlMode::Active && !self.clixml_buf.is_empty() {
            let buffered = std::mem::take(&mut self.clixml_buf);
            let parsed = clixml(&buffered);
            if !parsed.is_empty() {
                if self.clixml_emitted_any && !self.text_buf.ends_with('\n') {
                    self.text_buf.push('\n');
                }
                self.text_buf.push_str(&parsed);
            }
        }
        self.flush_text(true)
    }

    fn decide_encoding(&mut self) {
        if self.raw_buf.starts_with(&[0xFF, 0xFE]) {
            self.encoding = Encoding::Utf16Le;
            self.raw_buf.drain(..2);
        } else if self.raw_buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.encoding = Encoding::Utf8;
            self.raw_buf.drain(..3);
        } else {
            self.encoding = Encoding::Utf8;
        }
    }

    fn decode_available(&mut self, finishing: bool) -> String {
        let mut out = String::new();
        match self.encoding {
            Encoding::Undecided | Encoding::Utf8 => {
                let mut offset = 0usize;
                while offset < self.raw_buf.len() {
                    match std::str::from_utf8(&self.raw_buf[offset..]) {
                        Ok(valid) => {
                            out.push_str(valid);
                            offset = self.raw_buf.len();
                        }
                        Err(err) => {
                            let valid_len = err.valid_up_to();
                            if valid_len > 0 {
                                // SAFETY: `valid_up_to()` guarantees valid UTF-8.
                                let slice =
                                    std::str::from_utf8(&self.raw_buf[offset..offset + valid_len])
                                        .unwrap_or("");
                                out.push_str(slice);
                                offset += valid_len;
                            }
                            if let Some(bad_len) = err.error_len() {
                                out.push('\u{FFFD}');
                                offset += bad_len;
                            } else if finishing {
                                out.push('\u{FFFD}');
                                offset = self.raw_buf.len();
                            } else {
                                break;
                            }
                        }
                    }
                }
                self.raw_buf.drain(..offset);
            }
            Encoding::Utf16Le => {
                let usable = (self.raw_buf.len() / 2) * 2;
                let mut i = 0usize;
                while i < usable {
                    let unit = u16::from_le_bytes([self.raw_buf[i], self.raw_buf[i + 1]]);
                    i += 2;
                    if let Some(high) = self.high_surrogate.take() {
                        if (0xDC00..=0xDFFF).contains(&unit) {
                            let code = 0x10000
                                + (((u32::from(high) - 0xD800) << 10) | (u32::from(unit) - 0xDC00));
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        } else if (0xD800..=0xDBFF).contains(&unit) {
                            out.push('\u{FFFD}');
                            self.high_surrogate = Some(unit);
                        } else {
                            out.push('\u{FFFD}');
                            out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
                        }
                    } else if (0xD800..=0xDBFF).contains(&unit) {
                        self.high_surrogate = Some(unit);
                    } else if (0xDC00..=0xDFFF).contains(&unit) {
                        out.push('\u{FFFD}');
                    } else {
                        out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
                    }
                }
                self.raw_buf.drain(..usable);
                if finishing {
                    // Ignore trailing incomplete single byte (matching Windows UTF-16 LE truncation).
                    self.raw_buf.clear();
                    if self.high_surrogate.take().is_some() {
                        out.push('\u{FFFD}');
                    }
                }
            }
        }
        out
    }

    fn ingest_decoded(&mut self, text: &str, finishing: bool) {
        for ch in text.chars() {
            match self.esc_state {
                EscState::Normal => match ch {
                    '\x1b' => {
                        self.esc_state = EscState::Esc;
                        self.esc_len = 0;
                    }
                    '\r' => {
                        if self.pending_cr {
                            self.push_sanitized_char('\n');
                        }
                        self.pending_cr = true;
                    }
                    '\n' => {
                        self.pending_cr = false;
                        self.push_sanitized_char('\n');
                    }
                    '\t' => {
                        if self.pending_cr {
                            self.pending_cr = false;
                            self.push_sanitized_char('\n');
                        }
                        self.push_sanitized_char('\t');
                    }
                    c if c.is_control() => {}
                    c => {
                        if self.pending_cr {
                            self.pending_cr = false;
                            self.push_sanitized_char('\n');
                        }
                        self.push_sanitized_char(c);
                    }
                },
                EscState::Esc => match ch {
                    '[' => {
                        self.esc_state = EscState::Csi;
                        self.esc_len = 0;
                    }
                    ']' | 'P' | '^' | '_' => {
                        self.esc_state = EscState::Osc;
                        self.esc_len = 0;
                    }
                    '(' | ')' | '*' | '+' => {
                        self.esc_state = EscState::SkipOne;
                        self.esc_len = 0;
                    }
                    _ => {
                        self.esc_state = EscState::Normal;
                        self.esc_len = 0;
                    }
                },
                EscState::Csi => {
                    self.esc_len += 1;
                    if ('@'..='~').contains(&ch) || self.esc_len >= MAX_ESC_LEN {
                        self.esc_state = EscState::Normal;
                        self.esc_len = 0;
                    }
                }
                EscState::Osc => {
                    self.esc_len += 1;
                    if ch == '\x07' || self.esc_len >= MAX_ESC_LEN {
                        self.esc_state = EscState::Normal;
                        self.esc_len = 0;
                    } else if ch == '\x1b' {
                        self.esc_state = EscState::OscEsc;
                    }
                }
                EscState::OscEsc => {
                    if ch == '\\' || self.esc_len >= MAX_ESC_LEN {
                        self.esc_state = EscState::Normal;
                        self.esc_len = 0;
                    } else if ch != '\x1b' {
                        self.esc_state = EscState::Osc;
                    }
                }
                EscState::SkipOne => {
                    self.esc_state = EscState::Normal;
                    self.esc_len = 0;
                }
            }
        }
        if finishing {
            self.esc_state = EscState::Normal;
            self.esc_len = 0;
        }
    }

    fn push_sanitized_char(&mut self, ch: char) {
        match self.clixml_mode {
            ClixmlMode::Plain => self.text_buf.push(ch),
            ClixmlMode::Undecided => {
                self.clixml_buf.push(ch);
                const PREFIX: &str = "#< CLIXML";
                if self.clixml_buf.starts_with(PREFIX) {
                    self.clixml_mode = ClixmlMode::Active;
                } else if !PREFIX.starts_with(&self.clixml_buf) {
                    self.clixml_mode = ClixmlMode::Plain;
                    self.text_buf.push_str(&self.clixml_buf);
                    self.clixml_buf.clear();
                }
            }
            ClixmlMode::Active => {
                if self.clixml_buf.len() < MAX_CLIXML_BUF {
                    self.clixml_buf.push(ch);
                }
                self.drain_clixml_records();
            }
        }
    }

    fn drain_clixml_records(&mut self) {
        while let Some(end_idx) = self.clixml_buf.find("</S>") {
            let chunk_end = end_idx + 4;
            let prefix_slice = &self.clixml_buf[..chunk_end];
            if let Some(start_tag) = prefix_slice.rfind("<S S=\"") {
                let inner = &prefix_slice[start_tag + 6..end_idx];
                if let Some((stream, value)) = inner.split_once("\">")
                    && matches!(
                        stream,
                        "Error" | "Warning" | "Verbose" | "Debug" | "Information"
                    )
                {
                    if self.clixml_emitted_any && !self.text_buf.ends_with('\n') {
                        self.text_buf.push('\n');
                    }
                    self.text_buf.push_str(&decode_clixml_value(value));
                    self.clixml_emitted_any = true;
                }
            }
            self.clixml_buf.drain(..chunk_end);
        }
    }

    fn flush_text(&mut self, finishing: bool) -> String {
        if self.text_buf.is_empty() {
            return String::new();
        }
        if !self.secrets.is_empty() {
            for secret in &self.secrets {
                if self.text_buf.contains(secret.as_str()) {
                    self.text_buf = self.text_buf.replace(secret.as_str(), REDACTED);
                }
            }
        }
        if finishing || self.max_secret_len <= 1 {
            return std::mem::take(&mut self.text_buf);
        }
        let hold_from = self.secret_prefix_tail_start();
        if hold_from == 0 {
            return String::new();
        }
        let remainder = self.text_buf.split_off(hold_from);
        std::mem::replace(&mut self.text_buf, remainder)
    }

    /// Returns the byte index where a potential partial secret match starts at the end of `text_buf`.
    fn secret_prefix_tail_start(&self) -> usize {
        let len = self.text_buf.len();
        let max_tail = (self.max_secret_len.saturating_sub(1)).min(len);
        let mut start = len.saturating_sub(max_tail);
        while start < len && !self.text_buf.is_char_boundary(start) {
            start += 1;
        }
        for (offset, _) in self.text_buf[start..].char_indices() {
            let candidate = &self.text_buf[start + offset..];
            if self
                .secrets
                .iter()
                .any(|secret| secret.starts_with(candidate))
            {
                return start + offset;
            }
        }
        len
    }
}

/// Sanitizes a one-shot string (command text, arguments, errors, or summaries).
pub(in crate::native) fn scrub_text(text: &str, secrets: &[String]) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let mut scrubber = Scrubber::new(&refs);
    let mut out = scrubber.push(text.as_bytes());
    out.push_str(&scrubber.finish());
    out
}

/// Collects known API keys and sensitive environment values for command/output redaction.
pub(in crate::native) fn collect_secrets(state: &super::State) -> Vec<String> {
    let mut out = Vec::new();
    for conn in &state.connections {
        let key = conn.key.trim();
        if key.len() >= 4 {
            out.push(key.to_owned());
        }
    }
    if let Some(brave) = state.web.brave_key.as_deref().map(str::trim)
        && brave.len() >= 4
    {
        out.push(brave.to_owned());
    }
    for (name, val) in std::env::vars() {
        let upper = name.to_ascii_uppercase();
        if (upper.contains("KEY")
            || upper.contains("TOKEN")
            || upper.contains("SECRET")
            || upper.contains("PASSWORD"))
            && val.len() >= 6
        {
            out.push(val);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn decode_clixml_value(value: &str) -> String {
    value
        .replace("_x000D__x000A_", "\n")
        .replace("_x000A_", "\n")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

pub(in crate::native) fn clixml(input: &str) -> String {
    let Some((plain, xml)) = input.split_once("<Objs") else {
        return input.to_owned();
    };
    let mut text = plain.trim_start_matches("#< CLIXML").trim().to_owned();
    for part in xml.split("<S S=\"").skip(1) {
        let Some((stream, value)) = part.split_once("\">") else {
            continue;
        };
        let Some((value, _)) = value.split_once("</S>") else {
            continue;
        };
        if matches!(
            stream,
            "Error" | "Warning" | "Verbose" | "Debug" | "Information"
        ) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&decode_clixml_value(value));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_13_split() {
        let mut s = Scrubber::new(&["fixture-secret"]);
        let mut shown = s.push(b"\xd1");
        shown += &s.push(b"\x8f\x1b[3");
        shown += &s.push(b"1m fixture-se");
        shown += &s.push(b"cret\n");
        shown += &s.finish();
        assert!(shown.contains('я') && !shown.contains('\u{fffd}'));
        assert!(!shown.contains("fixture-") && !shown.contains('\x1b'));
    }

    #[test]
    fn tui12_13_osc_utf16_clixml_and_command_scrubbing() {
        // Split OSC sequence + secret split across chunks
        let mut osc = Scrubber::new(&["tok_998877"]);
        let mut out = osc.push(b"ok\x1b]0;hidden-ti");
        out += &osc.push(b"tle\x07 tok_99");
        out += &osc.push(b"8877 done");
        out += &osc.finish();
        assert_eq!(out, "ok [REDACTED] done");

        // Split UTF-16 LE with BOM, Cyrillic, and surrogate emoji
        let mut raw = vec![0xFFu8, 0xFE];
        for unit in "Привет 🌿\n".encode_utf16() {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        raw.push(0xFF); // incomplete trailing odd byte must be ignored
        let mut u16_scrub = Scrubber::new(&[]);
        let mut decoded = String::new();
        for chunk in raw.chunks(3) {
            decoded.push_str(&u16_scrub.push(chunk));
        }
        decoded.push_str(&u16_scrub.finish());
        assert_eq!(decoded, "Привет 🌿\n");

        // CLIXML preserves errors, strips progress, and still redacts secrets
        let xml = "#< CLIXML\n<Objs><S S=\"progress\">Loading</S><S S=\"Error\">Bad key: sec-42_x000D__x000A_</S></Objs>";
        let mut cli = Scrubber::new(&["sec-42"]);
        let mut cli_out = cli.push(&xml.as_bytes()[..20]);
        cli_out += &cli.push(&xml.as_bytes()[20..]);
        cli_out += &cli.finish();
        assert!(cli_out.contains("Bad key: [REDACTED]"));
        assert!(!cli_out.contains("Loading"));
        assert!(!cli_out.contains("sec-42"));

        // One-shot command scrubbing strips escapes and secrets
        let masked = scrub_text(
            "curl -H 'Authorization: Bearer my-key-123' \x1b[31mhttps://example.test",
            &["my-key-123".into()],
        );
        assert!(!masked.contains("my-key-123"));
        assert!(!masked.contains('\x1b'));
        assert!(masked.contains("[REDACTED]"));
    }
}
