//! Full-screen console for the built-in agent.
//!
//! Layout, top to bottom: the mark and session header, the conversation,
//! the boxed prompt, then the slash menu, the live spinner or the status line.
//! The screen follows the agent console design and keeps every existing
//! interaction: history, `/` menu, F2 tool details, scrollback and the
//! suspend/resume handshake used while a reviewed edit or a task runs.

mod details;
mod input;
mod layout;
#[cfg(test)]
mod legacy_tests;
mod models;
mod overview;
mod picker;
mod render;
mod selection;
pub(super) mod theme;

use super::{
    Message,
    draft::{Draft, Part},
    permissions::DialogMode,
};
use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
    terminal::{
        self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen,
    },
};
pub(super) use models::{ModelAction, ModelEdit, ReasoningPick};
use render::{Line, Style};
use selection::{Selection, Viewport};
use std::{
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const CTX_TOKENS: u32 = 128_000;
const INPUT_LIMIT: usize = 64 * 1024;
#[cfg(windows)]
const PASTE_LIMIT: usize = super::draft::MESSAGE_LIMIT;

/// Commands offered by the slash menu. Descriptions are localized.
#[cfg(test)]
fn commands() -> Vec<(&'static str, &'static str)> {
    super::catalog::find("", super::catalog::Scope::normal())
        .into_iter()
        .map(|entry| (entry.key, entry.hint))
        .collect()
}

#[cfg(test)]
pub(super) fn resolves(name: &str) -> bool {
    super::catalog::parse(name).is_some()
}

/// Slash menu contents for the current buffer.
#[cfg(test)]
fn menu_items(text: &str, closed: bool, navigating: bool) -> Vec<(&'static str, &'static str)> {
    menu_items_in_scope(text, closed, navigating, super::catalog::Scope::normal())
}

fn menu_items_in_scope(
    text: &str,
    closed: bool,
    navigating: bool,
    scope: super::catalog::Scope,
) -> Vec<(&'static str, &'static str)> {
    let typed = text.split_whitespace().last().unwrap_or("");
    if closed
        || navigating
        || !typed.starts_with('/')
        || typed[1..].contains('/')
        || text.ends_with(char::is_whitespace)
    {
        return Vec::new();
    }
    super::catalog::find(typed, scope)
        .into_iter()
        .map(|entry| (entry.key, entry.hint))
        .collect()
}

fn text_key(key: KeyEvent) -> bool {
    // AltGr arrives as Right Alt + Ctrl on Windows and still types text.
    let mask = KeyModifiers::CONTROL | KeyModifiers::ALT;
    !key.modifiers.intersects(mask) || key.modifiers.contains(mask)
}

/// Windows reports Ctrl+A..Ctrl+Z as control characters on a Latin layout and
/// as layout letters on a Cyrillic one (`Ctrl+C` arrives as `с`). Normalize
/// both to the Latin letter with the CONTROL modifier.
fn normalize_key(key: KeyEvent) -> KeyEvent {
    if !key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::ALT) {
        return key;
    }
    let KeyCode::Char(character) = key.code else {
        return key;
    };
    let value = character as u32;
    let letter = if (1..=26).contains(&value) {
        char::from(b'a' + (value as u8 - 1))
    } else if character.is_ascii() {
        character.to_ascii_lowercase()
    } else {
        match character.to_lowercase().next() {
            // The ЙЦУКЕН layout puts Latin control letters on these keys.
            Some('ф') => 'a',
            Some('и') => 'b',
            Some('с') => 'c',
            Some('в') => 'd',
            Some('у') => 'e',
            Some('а') => 'f',
            Some('п') => 'g',
            Some('р') => 'h',
            Some('ш') => 'i',
            Some('о') => 'j',
            Some('л') => 'k',
            Some('д') => 'l',
            Some('ь') => 'm',
            Some('т') => 'n',
            Some('щ') => 'o',
            Some('з') => 'p',
            Some('й') => 'q',
            Some('к') => 'r',
            Some('ы') => 's',
            Some('е') => 't',
            Some('г') => 'u',
            Some('м') => 'v',
            Some('ц') => 'w',
            Some('ч') => 'x',
            Some('н') => 'y',
            Some('я') => 'z',
            _ => return key,
        }
    };
    KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL)
}

#[cfg(test)]
fn paste_text(text: &str) -> String {
    super::draft::normalize_paste(text)
}

struct Editor {
    buffer: Vec<char>,
    caret: usize,
    selected_all: bool,
}

impl Editor {
    fn new() -> Self {
        Self {
            buffer: Vec::new(),
            caret: 0,
            selected_all: false,
        }
    }

    fn from(text: &str) -> Self {
        let buffer: Vec<char> = text
            .chars()
            .filter(|character| !character.is_control() || *character == '\n')
            .collect();
        let caret = buffer.len();
        Self {
            buffer,
            caret,
            selected_all: false,
        }
    }

    fn text(&self) -> String {
        self.buffer.iter().collect()
    }

    fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    fn select_all(&mut self) {
        if !self.buffer.is_empty() {
            self.selected_all = true;
            self.caret = self.buffer.len();
        }
    }

    fn is_all_selected(&self) -> bool {
        self.selected_all && !self.buffer.is_empty()
    }

    fn clear_selection(&mut self) {
        self.selected_all = false;
    }

    fn clear(&mut self) {
        self.buffer.clear();
        self.caret = 0;
        self.selected_all = false;
    }

    fn insert(&mut self, text: impl IntoIterator<Item = char>) {
        let text: Vec<char> = text
            .into_iter()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(INPUT_LIMIT)
            .collect();
        if text.is_empty() {
            return;
        }
        if self.selected_all {
            self.clear();
        }
        if self.buffer.len() >= INPUT_LIMIT {
            return;
        }
        let room = INPUT_LIMIT - self.buffer.len();
        let clipped: Vec<char> = text.into_iter().take(room).collect();
        let count = clipped.len();
        self.buffer.splice(self.caret..self.caret, clipped);
        self.caret += count;
    }

    fn backspace(&mut self) {
        if self.selected_all {
            self.clear();
            return;
        }
        if self.caret > 0 {
            self.caret -= 1;
            self.buffer.remove(self.caret);
        }
    }

    fn delete(&mut self) {
        if self.selected_all {
            self.clear();
            return;
        }
        if self.caret < self.buffer.len() {
            self.buffer.remove(self.caret);
        }
    }

    fn left(&mut self) {
        self.selected_all = false;
        self.caret = self.caret.saturating_sub(1);
    }

    fn right(&mut self) {
        self.selected_all = false;
        self.caret = (self.caret + 1).min(self.buffer.len());
    }

    fn home(&mut self) {
        self.selected_all = false;
        self.caret = 0;
    }

    fn end(&mut self) {
        self.selected_all = false;
        self.caret = self.buffer.len();
    }

    fn kill_to_start(&mut self) {
        if self.selected_all {
            self.clear();
            return;
        }
        self.buffer.drain(..self.caret);
        self.caret = 0;
    }

    fn kill_to_end(&mut self) {
        if self.selected_all {
            self.clear();
            return;
        }
        self.buffer.truncate(self.caret);
    }

    fn kill_word(&mut self) {
        let mut start = self.caret;
        while start > 0 && self.buffer[start - 1] == ' ' {
            start -= 1;
        }
        while start > 0 && self.buffer[start - 1] != ' ' {
            start -= 1;
        }
        self.buffer.drain(start..self.caret);
        self.caret = start;
    }

    /// Visible slice and caret column (in cells) for a boxed single-line editor.
    fn view(&self, width: usize) -> (String, usize) {
        if width == 0 {
            return (String::new(), 0);
        }
        let mut start = self.caret;
        let mut caret = 0;
        while let Some(&character) = start.checked_sub(1).and_then(|i| self.buffer.get(i)) {
            let cell = editor_width(character);
            if caret + cell >= width {
                break;
            }
            caret += cell;
            start -= 1;
        }
        let mut shown = String::new();
        let mut used = 0;
        for character in &self.buffer[start..] {
            let cell = editor_width(*character);
            if used + cell > width {
                break;
            }
            shown.push(if *character == '\n' {
                '↵'
            } else {
                *character
            });
            used += cell;
        }
        (shown, caret)
    }

    #[cfg(test)]
    fn composer(&self, width: usize, max_rows: usize) -> (Vec<String>, usize, usize) {
        let text = self.text();
        let row = self.buffer[..self.caret]
            .iter()
            .filter(|&&c| c == '\n')
            .count();
        let column = self.buffer[..self.caret]
            .iter()
            .rev()
            .take_while(|&&c| c != '\n')
            .count();
        let all: Vec<_> = text.split('\n').collect();
        let start = row
            .saturating_sub(max_rows - 1)
            .min(all.len().saturating_sub(max_rows));
        let mut caret = 0;
        let lines = all
            .iter()
            .enumerate()
            .skip(start)
            .take(max_rows)
            .map(|(i, text)| {
                if i == row {
                    let mut editor = Editor::from(text);
                    editor.caret = column;
                    let (text, col) = editor.view(width);
                    caret = col;
                    text
                } else {
                    clip(text, width)
                }
            })
            .collect();
        (lines, row - start, caret)
    }
}

fn editor_width(character: char) -> usize {
    if character == '\n' {
        1
    } else {
        character.width().unwrap_or(0)
    }
}

fn is_zero_u16(n: &u16) -> bool {
    *n == 0
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Receipt {
    pub(super) input: u32,
    pub(super) output: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cached: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning: Option<u32>,
    pub(super) estimated: bool,
    pub(super) duration: f32,
    pub(super) speed: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ttft: Option<f32>,
    #[serde(skip_serializing_if = "is_zero_u16")]
    pub(super) rounds: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) context_tokens: Option<u32>,
}

pub(super) fn human_tokens(tokens: u32) -> String {
    render::human(tokens)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompactionPhase {
    Summarizing,
    Applying,
    Done { after_tokens: u32, after_pct: u64 },
}

#[derive(Clone, Debug)]
pub(super) struct CompactionBanner {
    trigger: super::compact::Trigger,
    before_tokens: u32,
    before_pct: u64,
    target_pct: u64,
    #[allow(dead_code)]
    input_limit: u32,
    cut_messages: usize,
    kept_messages: usize,
    part: usize,
    total_parts: usize,
    streamed_bytes: usize,
    phase: CompactionPhase,
    started: Instant,
}

impl CompactionBanner {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        trigger: super::compact::Trigger,
        before_tokens: u32,
        before_pct: u64,
        target_pct: u64,
        input_limit: u32,
        cut_messages: usize,
        kept_messages: usize,
        total_parts: usize,
    ) -> Self {
        Self {
            trigger,
            before_tokens,
            before_pct: before_pct.min(100),
            target_pct: target_pct.min(100),
            input_limit: input_limit.max(1),
            cut_messages,
            kept_messages,
            part: 1,
            total_parts: total_parts.max(1),
            streamed_bytes: 0,
            phase: CompactionPhase::Summarizing,
            started: Instant::now(),
        }
    }

    fn progress_fraction(&self) -> f32 {
        match self.phase {
            CompactionPhase::Done { .. } => 1.0,
            CompactionPhase::Applying => 0.96,
            CompactionPhase::Summarizing => {
                let total = self.total_parts.max(1) as f32;
                let done_parts = self.part.saturating_sub(1).min(self.total_parts) as f32;
                let elapsed = self.started.elapsed().as_secs_f32();
                let time_frac = 1.0 - (-elapsed / 6.0).exp();
                let stream_frac = 1.0 - (-(self.streamed_bytes as f32) / 1400.0).exp();
                let in_part = (0.28 * time_frac + 0.72 * stream_frac).clamp(0.06, 0.94);
                ((done_parts + in_part) / total * 0.92).clamp(0.05, 0.92)
            }
        }
    }
}

struct ChatTasksRendered {
    lines: Vec<Line>,
    toggle_span: Option<(usize, usize)>,
    open_span: Option<(usize, usize)>,
}

#[derive(Clone, Default)]
struct Stats {
    tin: u32,
    tout: u32,
    turns: u32,
    last: Option<Receipt>,
}

#[derive(Clone)]
struct Turn {
    started: Instant,
    input: u32,
    output: u32,
    cached: u32,
    reasoning: u32,
    rounds: u16,
    last_round_context: u32,
    model: Option<String>,
    estimated: bool,
    first: Option<Instant>,
    request_seconds: f32,
    writing: bool,
    mode: DialogMode,
}

#[derive(Clone, PartialEq, Eq)]
struct CacheKey {
    messages: usize,
    bytes: usize,
    summary_bytes: usize,
    receipts_sig: u64,
    reply_metrics: super::settings::ReplyMetricsMode,
    details_version: u64,
    commands_version: u64,
    session_key: u128,
    focused: Option<input::HitTarget>,
    width: usize,
}

struct Cache {
    key: CacheKey,
    rows: Vec<details::HistoryRow>,
    last_details: Option<super::events::OpKey>,
    last_summary: Option<super::events::OpKey>,
}

struct PendingCache {
    width: usize,
    len: usize,
    tail_hash: u64,
    lines: Vec<Line>,
}

fn hash_tail(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let start = bytes.len().saturating_sub(128);
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes[start..] {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub(super) enum StreamControl {
    Continue,
    Stop,
    Command(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReviewOutcome {
    Confirm,
    DeclineStep,
    StopTurn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum ConflictAction {
    Compare,
    Refresh,
    Cancel,
    StopTurn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum BusyCdAction {
    Stop,
    Wait,
    NewTab,
    Cancel,
}

#[derive(Default)]
struct EscapeGate {
    since: Option<Instant>,
    held: bool,
}

impl EscapeGate {
    fn active(&self, now: Instant) -> bool {
        self.since
            .is_some_and(|start| now.saturating_duration_since(start) < Duration::from_secs(7))
    }

    fn press(&mut self, now: Instant, release_events: bool) -> bool {
        if release_events && self.held {
            return false;
        }
        self.held = release_events;
        let stop = self.active(now);
        self.since = (!stop).then_some(now);
        stop
    }
}

fn newline_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL)
        || key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL
}

#[derive(Default)]
enum Notice {
    #[default]
    Empty,
    Text(String),
    Localized {
        ru: &'static str,
        en: &'static str,
    },
}

impl Notice {
    fn text(&self) -> &str {
        if let Self::Localized { ru, en } = self {
            crate::language::translate(ru, en)
        } else {
            self.text_in(crate::language::english())
        }
    }

    fn text_in(&self, english: bool) -> &str {
        match self {
            Self::Empty => "",
            Self::Text(text) => text,
            Self::Localized { ru, en } => {
                if english {
                    en
                } else {
                    ru
                }
            }
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.text().is_empty()
    }

    fn clear(&mut self) {
        *self = Self::Empty;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum MentionKind {
    Skill,
    Tool,
    McpTool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct MentionSource {
    pub kind: MentionKind,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuKind {
    Skill(String),
    Tool(String),
    McpTool(String),
    File,
}

#[derive(Clone, Debug)]
struct MenuItem {
    key: String,
    badge: String,
    detail: String,
    kind: MenuKind,
}

pub struct Screen {
    draft: Draft,
    submitted_draft: Option<Draft>,
    saved_draft: Option<Draft>,
    notice: Notice,
    probe_status: Option<String>,
    compaction: Option<CompactionBanner>,
    scroll: usize,
    scroll_anchor: Option<(usize, usize)>,
    details: details::Details,
    commands: std::collections::HashMap<super::events::OpKey, details::CommandStream>,
    commands_version: u64,
    session_key: u128,
    history_actions: Vec<input::HitTarget>,
    history_focus: Option<input::HitTarget>,
    last_details_key: Option<super::events::OpKey>,
    last_summary_key: Option<super::events::OpKey>,
    queued: Option<Draft>,
    submit_queued: bool,
    submitted: Vec<Draft>,
    nav: Option<usize>,
    selected: usize,
    menu_closed: bool,
    armed: bool,
    diagnose: bool,
    planning: bool,
    header_hidden: bool,
    escape: EscapeGate,
    #[cfg(unix)]
    enhanced_keys: bool,
    theme: theme::Theme,
    appearance: Option<super::appearance::Appearance>,
    custom_locale: bool,
    tick: usize,
    turn: Option<Turn>,
    stats: Stats,
    cache: Option<Cache>,
    pending_cache: Option<PendingCache>,
    context_limit: u32,
    input_limit: u32,
    output_limit: u32,
    input_estimate: Option<u32>,
    actual_context_tokens: Option<u32>,
    reasoning: super::Reasoning,
    background: Vec<u8>,
    desktop_active: bool,
    panel_frame: Option<PanelFrame>,
    viewport: Option<Viewport>,
    selection: Option<Selection>,
    layout: layout::Layout,
    hits: input::HitMap,
    focus: input::Focus,
    picker: picker::Picker,
    pending_questions: Option<(super::questions::Questions, bool)>,
    overview_wanted: bool,
    overview: overview::OverviewData,
    workspace_fold: overview::WorkspaceFold,
    chat_tasks_expanded: Option<bool>,
    explorer_root: std::path::PathBuf,
    explorer_expanded: std::collections::BTreeSet<String>,
    mentions: Vec<MentionSource>,
    change_log: super::changes::ChangeLog,
    draft_layout: Option<(u16, u16, super::draft::InlineLayout)>,
    caret_pos: (u16, u16),
    frame_out: Vec<u8>,
    last_model: String,
    last_streaming: bool,
    header_rect: Option<layout::Rect>,
    permission_mode: super::permissions::Mode,
    default_permission_mode: super::permissions::Mode,
    default_permission_dirty: bool,
    reply_metrics: super::settings::ReplyMetricsMode,
    dialog_mode: DialogMode,
    recovery: bool,
    temporary: bool,
    approval_card: bool,
    tab_bar: Vec<super::tabs::TabBarItem>,
    tab_bar_has_closed: bool,
    tab_bar_scroll: usize,
    tab_bar_last_active: usize,
    tab_bar_manual_scroll: bool,
    has_background_turns: bool,
    hovered_id: Option<u64>,
    panel_hover: Option<PanelTarget>,
    headless: Option<super::headless::Headless>,
}

/// Per-tab UI state extracted when switching between tabs (kept strictly in memory).
pub(in crate::native) struct TabUiState {
    pub draft: Draft,
    submitted_draft: Option<Draft>,
    pub saved_draft: Option<Draft>,
    pub queued: Option<Draft>,
    pub submit_queued: bool,
    submitted: Vec<Draft>,
    nav: Option<usize>,
    selected: usize,
    menu_closed: bool,
    picker: picker::Picker,
    pub pending_questions: Option<(super::questions::Questions, bool)>,
    scroll: usize,
    scroll_anchor: Option<(usize, usize)>,
    details: details::Details,
    commands: std::collections::HashMap<super::events::OpKey, details::CommandStream>,
    history_focus: Option<input::HitTarget>,
    pub(in crate::native) permission_mode: super::permissions::Mode,
    pub dialog_mode: DialogMode,
    stats: Stats,
    change_log: super::changes::ChangeLog,
    notice: Notice,
    session_key: u128,
    input_estimate: Option<u32>,
    actual_context_tokens: Option<u32>,
    temporary: bool,
}

impl TabUiState {
    pub(in crate::native) fn fresh(session_key: u128) -> Self {
        Self {
            draft: Draft::default(),
            submitted_draft: None,
            saved_draft: None,
            queued: None,
            submit_queued: false,
            submitted: Vec::new(),
            nav: None,
            selected: 0,
            menu_closed: false,
            picker: picker::Picker::default(),
            pending_questions: None,
            scroll: 0,
            scroll_anchor: None,
            details: details::Details::default(),
            commands: std::collections::HashMap::new(),
            history_focus: None,
            permission_mode: Default::default(),
            dialog_mode: DialogMode::Agent,
            stats: Stats::default(),
            change_log: super::changes::ChangeLog::default(),
            notice: Notice::default(),
            session_key,
            input_estimate: None,
            actual_context_tokens: None,
            temporary: false,
        }
    }
}

pub(in crate::native) fn sanitize_text(text: &str) -> String {
    render::sanitize(text)
}

impl Screen {
    pub fn open() -> Result<Self> {
        install_terminal_panic_hook();
        terminal::enable_raw_mode()?;
        let screen = Self::new(None);
        if let Err(error) = enter() {
            restore_terminal();
            return Err(error.into());
        }
        #[cfg(unix)]
        let screen = {
            use crossterm::event::{
                KeyboardEnhancementFlags as Flags, PushKeyboardEnhancementFlags,
            };
            let mut screen = screen;
            screen.enhanced_keys = terminal::supports_keyboard_enhancement().unwrap_or(false)
                && execute!(
                    io::stdout(),
                    PushKeyboardEnhancementFlags(
                        Flags::DISAMBIGUATE_ESCAPE_CODES
                            | Flags::REPORT_EVENT_TYPES
                            | Flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                    )
                )
                .is_ok();
            screen
        };
        Ok(screen)
    }

    /// A screen that never touches the terminal; see `super::headless`.
    pub(super) fn headless(task: String) -> Self {
        Self::new(Some(super::headless::Headless::new(task)))
    }

    pub(super) fn is_headless(&self) -> bool {
        self.headless.is_some()
    }

    /// Prints the final reply of a headless run, or returns why it failed.
    pub(super) fn finish_headless(&mut self) -> Result<()> {
        match &mut self.headless {
            Some(headless) => headless.finish(),
            None => Ok(()),
        }
    }

    fn new(headless: Option<super::headless::Headless>) -> Self {
        Self {
            draft: Draft::default(),
            submitted_draft: None,
            saved_draft: None,
            notice: Notice::default(),
            probe_status: None,
            compaction: None,
            scroll: 0,
            scroll_anchor: None,
            details: details::Details::default(),
            commands: std::collections::HashMap::new(),
            commands_version: 0,
            session_key: 1,
            history_actions: Vec::new(),
            history_focus: None,
            last_details_key: None,
            last_summary_key: None,
            queued: None,
            submit_queued: false,
            submitted: Vec::new(),
            nav: None,
            selected: 0,
            menu_closed: false,
            armed: false,
            diagnose: false,
            planning: false,
            header_hidden: true,
            escape: EscapeGate::default(),
            #[cfg(unix)]
            enhanced_keys: false,
            theme: theme::Theme::Neutral,
            appearance: None,
            custom_locale: false,
            tick: 0,
            turn: None,
            stats: Stats::default(),
            cache: None,
            pending_cache: None,
            context_limit: CTX_TOKENS,
            input_limit: CTX_TOKENS.saturating_sub(4096),
            output_limit: 4096,
            input_estimate: None,
            actual_context_tokens: None,
            reasoning: crate::native::Reasoning::Off,
            background: Vec::new(),
            desktop_active: false,
            panel_frame: None,
            viewport: None,
            selection: None,
            layout: layout::Layout::default(),
            hits: input::HitMap::default(),
            focus: input::Focus::Editor,
            picker: picker::Picker::default(),
            pending_questions: None,
            overview_wanted: true,
            overview: overview::OverviewData::default(),
            workspace_fold: overview::WorkspaceFold::Auto,
            chat_tasks_expanded: None,
            explorer_root: std::path::PathBuf::new(),
            explorer_expanded: std::collections::BTreeSet::new(),
            mentions: Vec::new(),
            change_log: crate::native::changes::ChangeLog::default(),
            draft_layout: None,
            caret_pos: (0, 0),
            frame_out: Vec::new(),
            last_model: String::new(),
            last_streaming: false,
            header_rect: None,
            permission_mode: Default::default(),
            default_permission_mode: Default::default(),
            default_permission_dirty: false,
            reply_metrics: Default::default(),
            dialog_mode: DialogMode::Agent,
            recovery: false,
            temporary: false,
            approval_card: false,
            tab_bar: Vec::new(),
            tab_bar_has_closed: false,
            tab_bar_scroll: 0,
            tab_bar_last_active: 0,
            tab_bar_manual_scroll: false,
            has_background_turns: false,
            hovered_id: None,
            panel_hover: None,
            headless,
        }
    }

    fn is_hovered(&self, id: u64) -> bool {
        self.hovered_id == Some(id)
    }

    pub(super) fn update_panel_hover(&mut self, panel: &Panel, col: u16, row: u16) -> bool {
        let next = match panel.classify(col, row) {
            PanelTarget::Close => Some(PanelTarget::Close),
            PanelTarget::Row(r) => Some(PanelTarget::Row(r)),
            PanelTarget::Outside | PanelTarget::Frame => None,
        };
        if next != self.panel_hover {
            self.panel_hover = next;
            true
        } else {
            false
        }
    }

    pub(super) fn read_panel_event(&mut self, panel: &Panel) -> io::Result<Event> {
        loop {
            let ev = read_ui_event()?;
            if let Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row,
                ..
            }) = ev
            {
                if self.update_panel_hover(panel, column, row) {
                    return Ok(ev);
                }
                continue;
            }
            // Windows terminals often report Ctrl+V / Shift+Insert as key events
            // rather than bracketed paste. Convert them into Event::Paste inside
            // dialogs (keeping image-first clipboard paste in the chat composer).
            #[cfg(windows)]
            if is_paste_key(&ev)
                && let Ok(Some(text)) = selection::paste()
            {
                return Ok(Event::Paste(text));
            }
            return Ok(ev);
        }
    }

    fn update_hover(&mut self, col: u16, row: u16) -> bool {
        let next = self.hits.hit(col, row).map(|(id, _, _)| id);
        if next != self.hovered_id {
            self.hovered_id = next;
            true
        } else {
            false
        }
    }

    pub(in crate::native) fn sync_tabs(
        &mut self,
        items: Vec<super::tabs::TabBarItem>,
        has_closed: bool,
    ) {
        let active = items.iter().position(|t| t.active).unwrap_or(0);
        if active != self.tab_bar_last_active || items.len() != self.tab_bar.len() {
            self.tab_bar_manual_scroll = false;
            self.tab_bar_last_active = active;
        }
        self.tab_bar = items;
        self.tab_bar_has_closed = has_closed;
    }

    pub(in crate::native) fn set_temporary(&mut self, temporary: bool) {
        self.temporary = temporary;
    }

    pub(in crate::native) fn sync_mentions(&mut self, mentions: Vec<MentionSource>) {
        self.mentions = mentions;
    }

    pub(in crate::native) fn set_session_key(&mut self, key: u128) {
        self.session_key = key;
    }

    pub(in crate::native) fn take_tab_ui(&mut self) -> TabUiState {
        TabUiState {
            draft: std::mem::take(&mut self.draft),
            submitted_draft: self.submitted_draft.take(),
            saved_draft: self.saved_draft.take(),
            queued: self.queued.take(),
            submit_queued: std::mem::take(&mut self.submit_queued),
            submitted: std::mem::take(&mut self.submitted),
            nav: self.nav.take(),
            selected: std::mem::take(&mut self.selected),
            menu_closed: std::mem::take(&mut self.menu_closed),
            picker: std::mem::take(&mut self.picker),
            pending_questions: self.pending_questions.take(),
            scroll: std::mem::take(&mut self.scroll),
            scroll_anchor: self.scroll_anchor.take(),
            details: std::mem::take(&mut self.details),
            commands: std::mem::take(&mut self.commands),
            history_focus: self.history_focus.take(),
            permission_mode: std::mem::take(&mut self.permission_mode),
            dialog_mode: self.dialog_mode,
            stats: std::mem::take(&mut self.stats),
            change_log: std::mem::take(&mut self.change_log),
            notice: std::mem::take(&mut self.notice),
            session_key: self.session_key,
            input_estimate: self.input_estimate.take(),
            actual_context_tokens: self.actual_context_tokens.take(),
            temporary: self.temporary,
        }
    }

    pub(in crate::native) fn load_tab_ui(&mut self, ui: TabUiState) {
        self.draft = ui.draft;
        self.submitted_draft = ui.submitted_draft;
        self.saved_draft = ui.saved_draft;
        self.queued = ui.queued;
        self.submit_queued = ui.submit_queued;
        self.submitted = ui.submitted;
        self.nav = ui.nav;
        self.selected = ui.selected;
        self.menu_closed = ui.menu_closed;
        self.picker = ui.picker;
        self.pending_questions = ui.pending_questions;
        self.scroll = ui.scroll;
        self.scroll_anchor = ui.scroll_anchor;
        self.details = ui.details;
        self.commands = ui.commands;
        self.commands_version = self.commands_version.wrapping_add(1);
        self.history_focus = ui.history_focus;
        self.permission_mode = ui.permission_mode;
        if !self.recovery {
            self.dialog_mode = ui.dialog_mode;
        }
        self.stats = ui.stats;
        self.change_log = ui.change_log;
        self.notice = ui.notice;
        self.session_key = ui.session_key;
        self.input_estimate = ui.input_estimate;
        self.actual_context_tokens = ui.actual_context_tokens;
        self.temporary = ui.temporary || self.recovery;
        self.turn = None;
        self.probe_status = None;
        self.history_actions.clear();
        self.last_details_key = None;
        self.last_summary_key = None;
        self.armed = false;
        self.cache = None;
        self.pending_cache = None;
        self.selection = None;
        self.viewport = None;
        self.panel_frame = None;
        self.hovered_id = None;
        self.panel_hover = None;
        self.background.clear();
        self.hits.invalidate();
    }

    pub(in crate::native) fn confirm_close_busy_tab(&mut self) -> Result<bool> {
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let options = [
            tr!("Остановить", "Stop").into(),
            tr!("Вернуться", "Go back").into(),
        ];
        let picked = self.choose(
            tr!("Остановить активный запрос?", "Stop active request?"),
            &options,
        );
        self.approval_card = was_approval;
        Ok(picked? == Some(0))
    }

    pub(in crate::native) fn resolve_conflict(
        &mut self,
        conflict: &super::writes::Conflict,
    ) -> Result<ConflictAction> {
        if let Some(headless) = &self.headless {
            headless.declined(&conflict.to_string());
            return Ok(ConflictAction::Cancel);
        }
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let title = trf!(
            "Конфликт версий · {}",
            "Version conflict · {}",
            conflict.path.display()
        );
        let options = [
            tr!("Сравнить", "Compare").into(),
            tr!("Обновить правку", "Refresh edit").into(),
            tr!("Отменить", "Cancel").into(),
        ];
        let picked = self.choose(&title, &options);
        self.approval_card = was_approval;
        Ok(match picked? {
            Some(0) => ConflictAction::Compare,
            Some(1) => ConflictAction::Refresh,
            Some(2) => ConflictAction::Cancel,
            _ => ConflictAction::StopTurn,
        })
    }

    pub(in crate::native) fn busy_cd_menu(&mut self, target: &Path) -> Result<BusyCdAction> {
        if self.headless.is_some() {
            return Ok(BusyCdAction::Cancel);
        }
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let title = trf!(
            "Сменить папку во время работы? · {}",
            "Change folder while busy? · {}",
            crate::folders::display(target)
        );
        let options = [
            tr!(
                "Остановить работу и сменить папку",
                "Stop work and change folder"
            )
            .into(),
            tr!(
                "Дождаться завершения и сменить папку",
                "Wait for completion and change folder"
            )
            .into(),
            tr!("Открыть в новой вкладке", "Open in a new tab").into(),
            tr!("Отменить", "Cancel").into(),
        ];
        let picked = self.choose(&title, &options);
        self.approval_card = was_approval;
        Ok(match picked? {
            Some(0) => BusyCdAction::Stop,
            Some(1) => BusyCdAction::Wait,
            Some(2) => BusyCdAction::NewTab,
            _ => BusyCdAction::Cancel,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::native) fn wait_for_write_lease(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        writes: &super::writes::Writes,
        scope: super::writes::Scope,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<super::writes::Lease>> {
        if let Some(lease) = writes.try_exclusive(scope.clone())? {
            return Ok(Some(lease));
        }
        if self.headless.is_some() {
            while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(lease) = writes.try_exclusive(scope.clone())? {
                    return Ok(Some(lease));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            return Ok(None);
        }
        let started = Instant::now();
        let mut shown = false;
        let status = tr!(
            "Ожидаю освобождения области записи · Esc — отменить",
            "Waiting for write scope · Esc to cancel"
        )
        .to_owned();
        loop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                self.probe_status = None;
                return Ok(None);
            }
            if let Some(lease) = writes.try_exclusive(scope.clone())? {
                self.probe_status = None;
                if shown {
                    self.draw(history, None, model, directory)?;
                }
                return Ok(Some(lease));
            }
            if !shown && started.elapsed() >= Duration::from_millis(super::events::PROBE_SHOW_MS) {
                shown = true;
                self.probe_status = Some(status.clone());
                self.draw(history, None, model, directory)?;
            }
            if !event::poll(Duration::from_millis(25))? {
                continue;
            }
            let ev = event::read()?;
            if ignored_event(&ev) {
                continue;
            }
            match ev {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    if key.code == KeyCode::Esc
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers == KeyModifiers::CONTROL)
                    {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        self.probe_status = None;
                        self.draw(history, None, model, directory)?;
                        return Ok(None);
                    }
                }
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    if shown {
                        self.draw(history, None, model, directory)?;
                    }
                }
                _ => {}
            }
        }
    }

    pub(in crate::native) fn set_background_active(&mut self, active: bool) {
        self.has_background_turns = active;
    }

    pub(in crate::native) fn confirm_queue_message(&mut self, preview: &str) -> Result<bool> {
        if self.headless.is_some() {
            return Ok(false);
        }
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let clipped = clip(&sanitize_text(preview), 48);
        let title = trf!(
            "Поставить в очередь? · {clipped}",
            "Queue next message? · {clipped}"
        );
        let options = [
            tr!("Поставить в очередь", "Queue message").into(),
            tr!("Оставить в черновике", "Keep in draft").into(),
        ];
        let picked = self.choose(&title, &options);
        self.approval_card = was_approval;
        Ok(picked? == Some(0))
    }

    /// Arms a previously confirmed queued draft to submit on the next idle `input()` call.
    /// Unconfirmed draft text in the editor is never auto-submitted.
    pub(in crate::native) fn arm_queued_for_send(&mut self) {
        if self.queued.is_some() {
            self.submit_queued = true;
        }
    }

    /// Returns any queued message back into the draft without clobbering newer draft text.
    pub(in crate::native) fn return_queued_to_draft(&mut self) -> bool {
        self.submit_queued = false;
        let Some(queued) = self.queued.take() else {
            return false;
        };
        if self.draft.is_empty() {
            self.draft = queued;
        } else {
            // Preserve the fresher draft separately by saving it and putting the queued draft first
            // only if saved_draft is empty, otherwise prepend cleanly with a separator.
            if self.saved_draft.is_none() {
                let newer = std::mem::replace(&mut self.draft, queued);
                self.saved_draft = Some(newer);
            } else {
                let newer_text = self.draft.plain();
                self.draft = queued;
                self.draft.insert("\n");
                self.draft.insert(&newer_text);
            }
        }
        true
    }

    fn scroll_tab_bar(&mut self, delta: isize) {
        if delta < 0 {
            self.tab_bar_scroll = self.tab_bar_scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.tab_bar_scroll = self.tab_bar_scroll.saturating_add(delta as usize);
        }
        self.tab_bar_manual_scroll = true;
    }

    pub(super) fn pick_directory(
        &mut self,
        directory: &Path,
        root: &Path,
        recent: &crate::recent::RecentFolders,
    ) -> Result<Option<std::path::PathBuf>> {
        if self.headless.is_some() {
            return Ok(None);
        }
        #[cfg(not(windows))]
        if std::env::var_os("TERM").as_deref() == Some(std::ffi::OsStr::new("dumb")) {
            self.leave()?;
            let picked = crate::folders::pick(directory, root, recent);
            terminal::enable_raw_mode()?;
            enter()?;
            self.cache = None;
            self.background.clear();
            self.panel_frame = None;
            self.panel_hover = None;
            self.viewport = None;
            self.selection = None;
            return picked;
        }
        #[cfg(windows)]
        let _ = crate::folders::pick
            as fn(
                &Path,
                &Path,
                &crate::recent::RecentFolders,
            ) -> Result<Option<std::path::PathBuf>>;

        enum FolderEntry {
            ChooseCurrent,
            Parent,
            Recent,
            EnterPath,
            CreateFolder,
            ToggleHidden,
            Child(std::ffi::OsString),
        }

        let mut current = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.to_path_buf());
        let mut show_hidden = false;
        let mut selected = 0usize;
        let mut scroll = 0usize;
        let mut click = PanelClick::default();

        loop {
            let children = crate::folders::list_subdirs(&current, show_hidden).unwrap_or_default();
            let recent_list = recent.available(root);
            let mut entries: Vec<(String, FolderEntry)> = Vec::new();
            entries.push((
                tr!("✓  Выбрать эту папку", "✓  Choose this folder").into(),
                FolderEntry::ChooseCurrent,
            ));
            if current.parent().is_some() {
                entries.push((
                    tr!(".. На уровень выше", ".. Parent folder").into(),
                    FolderEntry::Parent,
                ));
            }
            if !recent_list.is_empty() {
                entries.push((
                    trf!(
                        "◷  Недавние папки ({})",
                        "◷  Recent folders ({})",
                        recent_list.len()
                    ),
                    FolderEntry::Recent,
                ));
            }
            entries.push((
                tr!("✎  Ввести путь вручную…", "✎  Enter path…").into(),
                FolderEntry::EnterPath,
            ));
            entries.push((
                tr!("+  Создать папку…", "+  New folder…").into(),
                FolderEntry::CreateFolder,
            ));
            entries.push((
                if show_hidden {
                    tr!("◌  Скрытые папки: показаны", "◌  Hidden folders: shown").into()
                } else {
                    tr!("◌  Скрытые папки: скрыты", "◌  Hidden folders: hidden").into()
                },
                FolderEntry::ToggleHidden,
            ));
            for child in children {
                let name = child.to_string_lossy();
                entries.push((format!("▸  {name}/"), FolderEntry::Child(child)));
            }
            selected = selected.min(entries.len().saturating_sub(1));
            let visible = self.panel_visible_cap()?;
            if selected < scroll {
                scroll = selected;
            } else if selected >= scroll + visible {
                scroll = selected + 1 - visible;
            }
            scroll = scroll.min(entries.len().saturating_sub(visible));

            let lines: Vec<Line> = entries
                .iter()
                .enumerate()
                .map(|(idx, (label, _))| {
                    let mut row = Line::new();
                    if idx == selected {
                        row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                        row.push(label, Style::brand().with_bg(render::CHIP_BG).bold());
                    } else {
                        row.push("   ", Style::plain());
                        row.push(label, Style::fg(render::FG));
                    }
                    row
                })
                .collect();

            let path_display = crate::folders::display(&current);
            let title_budget = self.panel_inner_width()?.saturating_sub(16).max(12);
            let title = trf!(
                "Папка · {}",
                "Folder · {}",
                render::tail(&path_display, title_budget)
            );
            let panel = self.draw_panel(
                &title,
                tr!(
                    "↑↓ выбор · Enter открыть · Backspace вверх · Esc отмена",
                    "↑↓ select · Enter open · Backspace up · Esc cancel"
                ),
                &lines,
                scroll,
                None,
            )?;

            let mut activate: Option<usize> = None;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(None);
                        }
                        KeyCode::Up => selected = selected.saturating_sub(1),
                        KeyCode::Down => {
                            selected = (selected + 1).min(entries.len().saturating_sub(1));
                        }
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = entries.len().saturating_sub(1),
                        KeyCode::PageUp => {
                            selected = selected.saturating_sub(panel.visible.max(1));
                        }
                        KeyCode::PageDown => {
                            selected = (selected + panel.visible.max(1))
                                .min(entries.len().saturating_sub(1));
                        }
                        KeyCode::Backspace | KeyCode::Left => {
                            if let Some(parent) = current.parent() {
                                current = parent.to_path_buf();
                                selected = 0;
                                scroll = 0;
                            }
                        }
                        KeyCode::Enter => activate = Some(selected),
                        KeyCode::Right => {
                            if matches!(entries.get(selected), Some((_, FolderEntry::Child(_)))) {
                                activate = Some(selected);
                            }
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => selected = selected.saturating_sub(1),
                    MouseEventKind::ScrollDown => {
                        selected = (selected + 1).min(entries.len().saturating_sub(1));
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && row < entries.len()
                        {
                            selected = row;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(None),
                            Some(PanelTarget::Row(row)) if row < entries.len() => {
                                activate = Some(row);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }

            if let Some(idx) = activate
                && let Some((_, entry)) = entries.get(idx)
            {
                match entry {
                    FolderEntry::ChooseCurrent => {
                        if let Err(error) = crate::folders::is_selectable(&current) {
                            self.notice(&error.to_string());
                        } else {
                            return Ok(Some(current));
                        }
                    }
                    FolderEntry::Parent => {
                        if let Some(parent) = current.parent() {
                            current = parent.to_path_buf();
                            selected = 0;
                            scroll = 0;
                        }
                    }
                    FolderEntry::Recent => {
                        let opts: Vec<String> = recent_list
                            .iter()
                            .map(|p| crate::folders::display(p))
                            .collect();
                        if let Some(pick) =
                            self.choose(tr!("Недавние папки", "Recent folders"), &opts)?
                            && let Some(chosen) = recent_list.get(pick)
                        {
                            return Ok(Some(chosen.clone()));
                        }
                    }
                    FolderEntry::EnterPath => {
                        if let Some(raw) =
                            self.ask_text(tr!("Путь к папке", "Folder path"), false)?
                        {
                            match crate::folders::resolve_directory(&current, &raw) {
                                Ok(path) => return Ok(Some(path)),
                                Err(error) => {
                                    self.report(
                                        tr!("Папка проекта", "Project folder"),
                                        &error.to_string(),
                                    )?;
                                }
                            }
                        }
                    }
                    FolderEntry::CreateFolder => {
                        if let Some(name) =
                            self.ask_text(tr!("Имя новой папки", "New folder name"), false)?
                        {
                            match crate::folders::create_child(&current, &name) {
                                Ok(created) => {
                                    current = created;
                                    selected = 0;
                                    scroll = 0;
                                }
                                Err(error) => {
                                    self.report(
                                        tr!("Создать папку", "Create folder"),
                                        &error.to_string(),
                                    )?;
                                }
                            }
                        }
                    }
                    FolderEntry::ToggleHidden => {
                        show_hidden = !show_hidden;
                    }
                    FolderEntry::Child(name) => {
                        let next = current.join(name);
                        if std::fs::read_dir(&next).is_ok() {
                            current = next;
                            selected = 0;
                            scroll = 0;
                        }
                    }
                }
            }
        }
    }

    /// Sets the context window of the active model, used by every ctx readout.
    pub fn set_limits(
        &mut self,
        context: u32,
        input: u32,
        output: u32,
        reasoning: super::Reasoning,
    ) {
        self.context_limit = context;
        self.input_limit = input;
        self.output_limit = output;
        self.reasoning = reasoning;
    }

    #[cfg(windows)]
    pub fn desktop_active(&mut self, active: bool) {
        self.desktop_active = active;
    }

    pub fn set_input_estimate(&mut self, tokens: Option<u32>) {
        self.input_estimate = tokens;
        if tokens.is_none() {
            self.actual_context_tokens = None;
        }
    }

    pub fn set_actual_context_tokens(&mut self, tokens: Option<u32>) {
        self.actual_context_tokens = tokens;
    }

    pub fn actual_context_tokens(&self) -> Option<u32> {
        self.actual_context_tokens
    }

    pub fn report(&mut self, title: &str, body: &str) -> Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        let width = self.panel_inner_width()?;
        let mut lines = Vec::new();
        for paragraph in body.lines() {
            if paragraph.trim().is_empty() {
                lines.push(Line::new());
                continue;
            }
            let mut line = Line::new();
            line.push(paragraph, Style::fg(render::FG));
            lines.extend(render::wrap(&line, width));
        }
        self.overlay(title, lines)
    }

    pub fn reset_conversation(&mut self) {
        self.permission_mode = self.default_permission_mode;
        self.dialog_mode = DialogMode::Agent;
        self.stats = Stats::default();
        self.turn = None;
        self.input_estimate = None;
        self.actual_context_tokens = None;
        self.notice.clear();
        self.probe_status = None;
        self.draft.clear();
        self.submitted_draft = None;
        self.saved_draft = None;
        self.queued = None;
        self.submit_queued = false;
        self.submitted.clear();
        self.nav = None;
        self.scroll = 0;
        self.scroll_anchor = None;
        self.details = details::Details::default();
        self.commands.clear();
        self.commands_version = self.commands_version.wrapping_add(1);
        self.history_actions.clear();
        self.history_focus = None;
        self.last_details_key = None;
        self.last_summary_key = None;
        self.selected = 0;
        self.menu_closed = false;
        self.picker.close();
        self.pending_questions = None;
        self.armed = false;
        self.cache = None;
        self.pending_cache = None;
        self.selection = None;
        self.viewport = None;
        self.panel_frame = None;
        self.hovered_id = None;
        self.panel_hover = None;
        self.background.clear();
        self.change_log.clear();
        self.workspace_fold = overview::WorkspaceFold::Auto;
        self.chat_tasks_expanded = None;
    }

    pub(super) fn record_applied_batch(&mut self, undo: &super::changes::Batch) {
        self.change_log.record_applied(undo);
    }

    pub(super) fn clear_change_log(&mut self) {
        self.change_log.clear();
    }

    fn ensure_explorer_loaded(&mut self, directory: &Path) {
        if self.explorer_root != directory {
            self.explorer_root = directory.to_path_buf();
            self.explorer_expanded.clear();
            self.overview.files_scroll = 0;
            self.overview.files = overview::scan_explorer(directory, &self.explorer_expanded);
        }
    }

    pub(super) fn sync_overview(&mut self, plan: &super::work_plan::WorkPlan, directory: &Path) {
        let project = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::folders::display(directory));
        if self.explorer_root != directory {
            self.explorer_root = directory.to_path_buf();
            self.explorer_expanded.clear();
            self.overview.files_scroll = 0;
        }
        let files = overview::scan_explorer(directory, &self.explorer_expanded);
        let files_scroll = self
            .overview
            .files_scroll
            .min(files.len().saturating_sub(1));
        self.overview = overview::OverviewData {
            project,
            goal: plan.goal().to_owned(),
            steps: plan.step_summaries(),
            changes: self.change_log.entries(),
            files,
            files_scroll,
        };
    }

    pub(super) fn tasks_panel(&mut self) -> Result<()> {
        let body = if self.overview.steps.is_empty() {
            tr!(
                "В этом чате пока нет плана. Используй /plan, чтобы составить пошаговый план.",
                "This chat has no plan yet. Use /plan to create a step-by-step plan."
            )
            .to_owned()
        } else {
            let done = self.overview.steps.iter().filter(|s| s.done).count();
            let total = self.overview.steps.len();
            let mut lines = Vec::new();
            if !self.overview.goal.is_empty() {
                lines.push(self.overview.goal.clone());
                lines.push(String::new());
            }
            lines.push(trf!(
                "Выполнено: {done} из {total}",
                "Completed: {done} of {total}"
            ));
            lines.push(String::new());
            for s in &self.overview.steps {
                let mark = if s.done {
                    "✓"
                } else if s.active {
                    "◉"
                } else {
                    "○"
                };
                lines.push(format!("{mark}  {}", s.title));
            }
            lines.join("\n")
        };
        self.report(tr!("Задачи", "Tasks"), &body)
    }

    pub(super) fn toggle_overview(&mut self, model: &str, directory: &Path) -> Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        let (cols, _) = terminal::size()?;
        if overview::visible(true, cols) {
            self.overview_wanted = !self.overview_wanted;
            return Ok(());
        }
        // Narrow terminal (<100 cols): open temporary overview panel while preserving user preference.
        let done = self.overview.steps.iter().filter(|s| s.done).count();
        let total = self.overview.steps.len();
        let ctx = self
            .input_percentage()
            .map_or("—".to_owned(), |p| format!("{}%", p.min(100)));
        let options = vec![
            trf!("Задачи  {done} / {total}", "Tasks  {done} / {total}"),
            trf!("Изменения  {}", "Changes  {}", self.overview.changes.len()),
            trf!("Контекст  {ctx}", "Context  {ctx}"),
        ];
        if let Some(pick) = self.choose(
            &trf!("Обзор · {}", "Overview · {}", self.overview.project),
            &options,
        )? {
            match pick {
                0 => self.tasks_panel()?,
                1 => {
                    let diff = self.change_log.preview();
                    self.report(tr!("Изменения", "Changes"), &diff)?;
                }
                2 => self.status_panel(model, directory)?,
                _ => {}
            }
        }
        Ok(())
    }
    pub fn notice(&mut self, text: &str) {
        if let Some(headless) = &mut self.headless {
            headless.notice(text);
        }
        self.notice = Notice::Text(render::sanitize(text));
    }

    pub(super) fn localized_notice(&mut self, ru: &'static str, en: &'static str) {
        self.notice = Notice::Localized { ru, en };
    }

    pub(super) fn redraw_language(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
    ) -> Result<()> {
        if matches!(self.notice, Notice::Text(_)) {
            self.notice.clear();
        }
        self.cache = None;
        self.draw(history, None, model, directory)
    }

    pub fn help(&mut self) -> Result<()> {
        let scope = super::catalog::Scope::for_screen(
            self.recovery,
            self.planning,
            super::catalog::Source::Help,
        );
        let entries = super::catalog::find("", scope);
        let lines = if self.recovery {
            entries
                .into_iter()
                .map(|entry| {
                    Line::of(
                        format!("{:<12} {}", entry.key, entry.hint),
                        Style::fg(render::FG),
                    )
                })
                .collect()
        } else {
            help_lines(&entries)
        };
        self.overlay(tr!("Команды и клавиши", "Commands and keys"), lines)
    }

    pub fn input(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        diagnose: bool,
    ) -> Result<Option<String>> {
        if let Some(headless) = &mut self.headless {
            return Ok(headless.input(history));
        }
        self.diagnose = diagnose;
        if std::mem::take(&mut self.submit_queued)
            && let Some(queued) = self.queued.take()
        {
            if let Some(command) = queued.slash_command() {
                if super::catalog::parse(&command).is_some_and(|(key, _)| key == "/status") {
                    self.status_panel(model, directory)?;
                } else {
                    self.submitted_draft = None;
                    return Ok(Some(command));
                }
            } else {
                self.submitted_draft = Some(queued);
                return Ok(Some(String::new()));
            }
        }
        self.draw(history, None, model, directory)?;
        let mut redraw = false;
        loop {
            if redraw && !event::poll(Duration::ZERO)? {
                self.draw(history, None, model, directory)?;
                redraw = false;
            }
            if self.has_background_turns && !event::poll(Duration::from_millis(50))? {
                return Ok(Some(super::tabs::encode_control(
                    super::tabs::TabCommand::PollBg,
                )));
            }
            let event = event::read()?;
            if ignored_event(&event) {
                continue;
            }
            if let Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row,
                ..
            }) = event
            {
                if self.update_hover(column, row) {
                    redraw = true;
                }
                continue;
            }
            redraw = true;
            let items = self.menu(directory);
            let count = items.len();
            self.focus = if self.picker.open || count > 0 {
                input::Focus::Picker
            } else {
                input::Focus::Editor
            };
            if let Some(action) = input::route(event.clone(), &self.layout, &mut self.focus) {
                match action {
                    input::UiAction::StopDesktop if self.desktop_active => {
                        return Ok(Some(super::desktop::STOP_COMMAND.into()));
                    }
                    input::UiAction::Resize(_, _) => {
                        self.hits.invalidate();
                        self.selection = None;
                        continue;
                    }
                    input::UiAction::OpenCommands => {
                        self.picker.open_over_draft();
                        self.selection = None;
                        self.armed = false;
                        continue;
                    }
                    input::UiAction::ToggleOverview => {
                        self.toggle_overview(model, directory)?;
                        continue;
                    }
                    input::UiAction::OpenAccess => {
                        self.access_menu()?;
                        continue;
                    }
                    input::UiAction::OpenModel => {
                        return Ok(Some("/model".into()));
                    }
                    input::UiAction::OpenReasoning => {
                        return Ok(Some("/reasoning".into()));
                    }
                    input::UiAction::ToggleDetails => {
                        self.selection = None;
                        self.toggle_latest_details();
                        continue;
                    }
                    input::UiAction::ToggleTools => {
                        self.selection = None;
                        self.toggle_latest_tools();
                        continue;
                    }
                    input::UiAction::ToggleReasoningSummary => {
                        self.selection = None;
                        self.toggle_latest_reasoning();
                        continue;
                    }
                    input::UiAction::TabNew => {
                        return Ok(Some(super::tabs::encode_control(
                            super::tabs::TabCommand::New,
                        )));
                    }
                    input::UiAction::TabClose => {
                        return Ok(Some(super::tabs::encode_control(
                            super::tabs::TabCommand::CloseActive,
                        )));
                    }
                    input::UiAction::TabRestore => {
                        return Ok(Some(super::tabs::encode_control(
                            super::tabs::TabCommand::Restore,
                        )));
                    }
                    input::UiAction::TabStep(delta) => {
                        return Ok(Some(super::tabs::encode_control(
                            super::tabs::TabCommand::Step(delta),
                        )));
                    }
                    input::UiAction::TabSelect(slot) => {
                        return Ok(Some(super::tabs::encode_control(
                            super::tabs::TabCommand::SelectSlot(slot),
                        )));
                    }
                    input::UiAction::ScrollTabs(delta) => {
                        self.scroll_tab_bar(if delta < 0 { -1 } else { 1 });
                        continue;
                    }
                    input::UiAction::ClosePicker => {
                        if self.picker.open {
                            self.picker.close();
                        } else if count > 0 {
                            self.menu_closed = true;
                        }
                        self.armed = false;
                        continue;
                    }
                    _ => {}
                }
            }
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    if self.picker.open {
                        if let Some(command) =
                            self.handle_picker_key(key, false, model, directory)?
                        {
                            return Ok(Some(command));
                        }
                        continue;
                    }
                    let mut edited = false;
                    match key.code {
                        KeyCode::F(6) => {
                            self.access_menu()?;
                            continue;
                        }
                        _ if newline_key(key) => {
                            self.draft.insert("\n");
                            edited = true;
                        }
                        KeyCode::Tab if count == 0 => {
                            let prefix = self.draft.completion_prefix();
                            let scope = self.picker_scope(false);
                            let matches = menu_items_in_scope(&prefix, false, false, scope);
                            if let Some((name, _)) = matches.first() {
                                let token = prefix.split_whitespace().last().unwrap_or("");
                                self.draft.replace_tail_text(
                                    token.graphemes(true).count(),
                                    &format!("{name} "),
                                );
                                self.menu_closed = true;
                                self.history_focus = None;
                            } else {
                                self.cycle_history_focus(false);
                            }
                            continue;
                        }
                        KeyCode::BackTab if count == 0 => {
                            self.cycle_history_focus(true);
                            continue;
                        }
                        KeyCode::Enter | KeyCode::Tab if count > 0 => {
                            let picked = items[self.selected.min(count - 1)].clone();
                            if key.code == KeyCode::Tab && picked.key.starts_with('/') {
                                let prefix = self.draft.completion_prefix();
                                let token = prefix.split_whitespace().last().unwrap_or("");
                                self.draft.replace_tail_text(
                                    token.graphemes(true).count(),
                                    &format!("{} ", picked.key),
                                );
                                self.menu_closed = true;
                            } else if let Some(command) =
                                self.complete_menu_item(directory, &picked)
                            {
                                if super::catalog::parse(&command)
                                    .is_some_and(|(key, _)| key == "/status")
                                {
                                    self.status_panel(model, directory)?;
                                } else {
                                    self.submitted_draft = None;
                                    return Ok(Some(command));
                                }
                            }
                            self.selected = 0;
                            continue;
                        }
                        KeyCode::Enter => {
                            if let Some(target) = self.history_focus.clone() {
                                self.apply_history_target(target);
                                continue;
                            }
                            if self.draft.is_empty()
                                || (self.draft.chips() == 0 && self.draft.plain().trim().is_empty())
                            {
                                continue;
                            }
                            if let Some(command) = self.draft.slash_command()
                                && super::catalog::parse(&command)
                                    .is_some_and(|(key, _)| key == "/status")
                            {
                                let _ = self.submit_draft();
                                self.status_panel(model, directory)?;
                                continue;
                            }
                            return Ok(Some(self.submit_draft()));
                        }
                        KeyCode::F(8) if self.desktop_active => {
                            return Ok(Some(super::desktop::STOP_COMMAND.into()));
                        }
                        #[cfg(windows)]
                        KeyCode::F(7) => self.paste_clipboard(),
                        #[cfg(windows)]
                        _ if is_composer_paste_key(key) => {
                            self.paste_clipboard();
                        }
                        KeyCode::Esc => {
                            if self.draft.is_all_selected() {
                                self.draft.clear_selection();
                                continue;
                            }
                            if self.history_focus.take().is_some() {
                                self.focus = input::Focus::Editor;
                                continue;
                            }
                            if self.selection.take().is_some() {
                                continue;
                            }
                            if count > 0 {
                                self.menu_closed = true;
                            } else if !self.draft.is_empty() {
                                let cleared = std::mem::take(&mut self.draft);
                                if self.submitted.last() != Some(&cleared) {
                                    self.submitted.push(cleared);
                                }
                                self.saved_draft = None;
                                edited = true;
                            }
                            self.armed = false;
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if self.copy_selection() {
                                continue;
                            }
                            if self.draft.is_all_selected() {
                                let text = self.draft.plain();
                                match selection::copy(&text) {
                                    Ok(()) => self.notice(tr!("Скопировано.", "Copied.")),
                                    Err(error) => self.notice(&error.to_string()),
                                }
                                self.draft.clear_selection();
                                self.armed = false;
                                continue;
                            }
                            if !self.draft.is_empty() {
                                self.draft.clear();
                                self.saved_draft = None;
                                edited = true;
                            } else if self.armed {
                                return Ok(None);
                            } else {
                                self.armed = true;
                            }
                        }
                        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => {
                            if self.draft.is_all_selected() {
                                let text = self.draft.plain();
                                match selection::copy(&text) {
                                    Ok(()) => self.notice(tr!("Вырезано.", "Cut.")),
                                    Err(error) => self.notice(&error.to_string()),
                                }
                                self.draft.clear();
                                self.saved_draft = None;
                                edited = true;
                                self.armed = false;
                            }
                        }
                        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                            if self.draft.is_empty() {
                                return Ok(None);
                            }
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(5);
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(5);
                        }
                        KeyCode::Up => {
                            if count > 0 {
                                self.selected = (self.selected.min(count - 1) + count - 1) % count;
                            } else if !self.submitted.is_empty() {
                                if self.nav.is_none() {
                                    self.saved_draft = Some(self.draft.clone());
                                }
                                let next = self.nav.map_or(self.submitted.len() - 1, |index| {
                                    index.saturating_sub(1)
                                });
                                self.draft = self.submitted[next].clone();
                                self.draft.end();
                                self.nav = Some(next);
                                edited = true;
                            }
                        }
                        KeyCode::Down => {
                            if count > 0 {
                                self.selected = (self.selected.min(count - 1) + 1) % count;
                            } else if let Some(index) = self.nav {
                                if index + 1 < self.submitted.len() {
                                    self.draft = self.submitted[index + 1].clone();
                                    self.draft.end();
                                    self.nav = Some(index + 1);
                                } else {
                                    self.draft = self.saved_draft.take().unwrap_or_default();
                                    self.nav = None;
                                }
                                edited = true;
                            }
                        }
                        KeyCode::Left => self.draft.left(),
                        KeyCode::Right => self.draft.right(),
                        KeyCode::Home => self.draft.home(),
                        KeyCode::End => self.draft.end(),
                        KeyCode::Backspace => {
                            self.draft.backspace();
                            edited = true;
                        }
                        KeyCode::Delete => {
                            self.draft.delete();
                            edited = true;
                        }
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.select_all();
                        }
                        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.end();
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_start();
                            edited = true;
                        }
                        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_end();
                            edited = true;
                        }
                        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_word();
                            edited = true;
                        }
                        KeyCode::F(2) => {
                            self.selection = None;
                            self.toggle_latest_details();
                        }
                        KeyCode::F(3) => {
                            self.selection = None;
                            self.toggle_latest_tools();
                        }
                        KeyCode::PageUp => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(10);
                        }
                        KeyCode::PageDown => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(10);
                        }
                        KeyCode::Char('/') if text_key(key) && self.draft.is_empty() => {
                            self.picker.open_from_slash();
                            self.selection = None;
                            self.armed = false;
                            continue;
                        }
                        KeyCode::Char(character) if text_key(key) && !character.is_control() => {
                            let mut buf = [0u8; 4];
                            self.draft.insert(character.encode_utf8(&mut buf));
                            edited = true;
                        }
                        _ => {}
                    }
                    if edited {
                        self.history_focus = None;
                        self.selection = None;
                        self.selected = 0;
                        self.menu_closed = false;
                        self.armed = false;
                        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                            self.nav = None;
                            self.saved_draft = None;
                        }
                    }
                }
                Event::Mouse(mouse) => {
                    if let Some(target) = self.chat_mouse(mouse, count) {
                        if let Some(command) = self.handle_hit(target, directory, model)? {
                            return Ok(Some(command));
                        }
                    } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                        && self
                            .header_rect
                            .is_some_and(|r| r.contains(mouse.column, mouse.row))
                    {
                        self.header_hidden = true;
                    }
                }
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    self.selection = None;
                }
                Event::Paste(text) => {
                    self.selection = None;
                    if self.picker.open {
                        for ch in text.chars() {
                            self.picker.push_char(ch);
                        }
                    } else {
                        self.handle_composer_paste(&text);
                        self.selected = 0;
                        self.menu_closed = false;
                        self.nav = None;
                    }
                    self.armed = false;
                }
                _ => {}
            }
        }
    }

    #[allow(dead_code)]
    pub fn streaming(
        &mut self,
        history: &[Message],
        output: &str,
        reasoning: &str,
        model: &str,
        directory: &Path,
    ) -> Result<StreamControl> {
        self.streaming_step(
            history,
            output,
            reasoning,
            model,
            directory,
            Duration::from_millis(40),
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn streaming_step(
        &mut self,
        history: &[Message],
        output: &str,
        reasoning: &str,
        model: &str,
        directory: &Path,
        poll_timeout: Duration,
        redraw: bool,
    ) -> Result<StreamControl> {
        self.track(output, reasoning);
        if let Some(headless) = &mut self.headless {
            headless.progress(history);
            if !poll_timeout.is_zero() {
                std::thread::sleep(poll_timeout.min(Duration::from_millis(40)));
            }
            return Ok(StreamControl::Continue);
        }
        self.tick = self.tick.wrapping_add(1);
        let mut pending_draw = redraw;
        if pending_draw && !event::poll(Duration::ZERO)? {
            self.draw(history, Some((output, reasoning)), model, directory)?;
            pending_draw = false;
        }
        if event::poll(poll_timeout)? {
            let ev = event::read()?;
            // Must process Esc Release BEFORE `ignored_event(&ev)`, otherwise
            // `self.escape.held` stays stuck at `true` on Windows forever!
            if let Event::Key(key) = &ev
                && key.kind == KeyEventKind::Release
            {
                if key.code == KeyCode::Esc {
                    self.escape.held = false;
                }
                if pending_draw {
                    self.draw(history, Some((output, reasoning)), model, directory)?;
                }
                return Ok(StreamControl::Continue);
            }
            if ignored_event(&ev) {
                if pending_draw {
                    self.draw(history, Some((output, reasoning)), model, directory)?;
                }
                return Ok(StreamControl::Continue);
            }
            if let Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row,
                ..
            }) = ev
            {
                if self.update_hover(column, row) || pending_draw {
                    self.draw(history, Some((output, reasoning)), model, directory)?;
                }
                return Ok(StreamControl::Continue);
            }
            let items = self.menu(directory);
            self.focus = if self.picker.open || !items.is_empty() {
                input::Focus::Picker
            } else {
                input::Focus::Editor
            };
            if let Some(action) = input::route(ev.clone(), &self.layout, &mut self.focus) {
                match action {
                    input::UiAction::StopDesktop if self.desktop_active => {
                        return Ok(StreamControl::Command(super::desktop::STOP_COMMAND.into()));
                    }
                    input::UiAction::Resize(_, _) => {
                        self.hits.invalidate();
                        self.selection = None;
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::OpenCommands => {
                        self.picker.open_over_draft();
                        self.selection = None;
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::ToggleOverview => {
                        self.toggle_overview(model, directory)?;
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::OpenAccess => {
                        self.access_menu()?;
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::OpenModel => {
                        return Ok(StreamControl::Command("/model".into()));
                    }
                    input::UiAction::OpenReasoning => {
                        return Ok(StreamControl::Command("/reasoning".into()));
                    }
                    input::UiAction::ToggleDetails => {
                        self.selection = None;
                        self.toggle_latest_details();
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::ToggleTools => {
                        self.selection = None;
                        self.toggle_latest_tools();
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::ToggleReasoningSummary => {
                        self.selection = None;
                        self.toggle_latest_reasoning();
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::TabClose => {
                        if self.confirm_close_busy_tab()? {
                            return Ok(StreamControl::Command(super::tabs::encode_control(
                                super::tabs::TabCommand::CloseActive,
                            )));
                        }
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::TabNew => {
                        return Ok(StreamControl::Command(super::tabs::encode_control(
                            super::tabs::TabCommand::New,
                        )));
                    }
                    input::UiAction::TabRestore => {
                        return Ok(StreamControl::Command(super::tabs::encode_control(
                            super::tabs::TabCommand::Restore,
                        )));
                    }
                    input::UiAction::TabStep(delta) => {
                        return Ok(StreamControl::Command(super::tabs::encode_control(
                            super::tabs::TabCommand::Step(delta),
                        )));
                    }
                    input::UiAction::TabSelect(idx) => {
                        return Ok(StreamControl::Command(super::tabs::encode_control(
                            super::tabs::TabCommand::SelectSlot(idx),
                        )));
                    }
                    input::UiAction::ScrollTabs(delta) => {
                        self.scroll_tab_bar(if delta < 0 { -1 } else { 1 });
                        return Ok(StreamControl::Continue);
                    }
                    input::UiAction::ClosePicker if self.picker.open => {
                        self.picker.close();
                        return Ok(StreamControl::Continue);
                    }
                    _ => {}
                }
            }
            let is_key = matches!(ev, Event::Key(_));
            match ev {
                Event::Key(key) if key.code == KeyCode::Esc && !self.picker.open => {
                    let release = cfg!(windows);
                    #[cfg(unix)]
                    let release = release || self.enhanced_keys;
                    if key.kind == KeyEventKind::Release {
                        self.escape.held = false;
                    }
                    if key.kind == KeyEventKind::Press && self.escape.press(Instant::now(), release)
                    {
                        return Ok(StreamControl::Stop);
                    }
                }
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    if self.picker.open {
                        if let Some(command) =
                            self.handle_picker_key(key, true, model, directory)?
                        {
                            return Ok(StreamControl::Command(command));
                        }
                        return Ok(StreamControl::Continue);
                    }
                    match key.code {
                        KeyCode::F(8) if self.desktop_active => {
                            return Ok(StreamControl::Command(super::desktop::STOP_COMMAND.into()));
                        }
                        _ if newline_key(key) => {
                            self.draft.insert("\n");
                            self.menu_closed = false;
                            self.selected = 0;
                        }
                        #[cfg(windows)]
                        KeyCode::F(7) => self.paste_clipboard(),
                        #[cfg(windows)]
                        _ if is_composer_paste_key(key) => {
                            self.paste_clipboard();
                        }
                        KeyCode::F(6) => {
                            self.access_menu()?;
                            return Ok(StreamControl::Continue);
                        }
                        KeyCode::F(2) => {
                            self.selection = None;
                            self.toggle_latest_details();
                        }
                        KeyCode::F(3) => {
                            self.selection = None;
                            self.toggle_latest_tools();
                        }
                        KeyCode::Tab if items.is_empty() => {
                            self.cycle_history_focus(false);
                        }
                        KeyCode::BackTab if items.is_empty() => {
                            self.cycle_history_focus(true);
                        }
                        KeyCode::Enter if items.is_empty() && self.history_focus.is_some() => {
                            if let Some(target) = self.history_focus.clone() {
                                self.apply_history_target(target);
                            }
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if self.copy_selection() {
                                // copied history selection
                            } else if self.draft.is_all_selected() {
                                let text = self.draft.plain();
                                match selection::copy(&text) {
                                    Ok(()) => self.notice(tr!("Скопировано.", "Copied.")),
                                    Err(error) => self.notice(&error.to_string()),
                                }
                                self.draft.clear_selection();
                            } else {
                                return Ok(StreamControl::Stop);
                            }
                        }
                        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => {
                            if self.draft.is_all_selected() {
                                let text = self.draft.plain();
                                match selection::copy(&text) {
                                    Ok(()) => self.notice(tr!("Вырезано.", "Cut.")),
                                    Err(error) => self.notice(&error.to_string()),
                                }
                                self.draft.clear();
                            }
                        }
                        KeyCode::Enter | KeyCode::Tab if !items.is_empty() => {
                            let picked = items[self.selected.min(items.len() - 1)].clone();
                            if let Some(command) = self.complete_menu_item(directory, &picked) {
                                return Ok(StreamControl::Command(command));
                            }
                            self.selected = 0;
                        }
                        KeyCode::Enter if self.draft.slash_command().is_some() => {
                            let command = self.draft.slash_command().unwrap_or_default();
                            self.draft.clear();
                            return Ok(StreamControl::Command(command));
                        }
                        KeyCode::Enter
                            if !self.draft.is_empty() && key.modifiers == KeyModifiers::NONE =>
                        {
                            let preview = self.draft.plain();
                            if self.confirm_queue_message(&preview)? {
                                let queued = std::mem::take(&mut self.draft);
                                self.queued = Some(queued);
                                self.submit_queued = false;
                                self.notice(tr!(
                                    "Сообщение поставлено в очередь. Кликни по строке очереди, чтобы вернуть.",
                                    "Message queued. Click the queue banner to retract it."
                                ));
                            }
                        }
                        KeyCode::Up if !items.is_empty() && key.modifiers == KeyModifiers::NONE => {
                            self.selected = (self.selected + items.len() - 1) % items.len()
                        }
                        KeyCode::Down
                            if !items.is_empty() && key.modifiers == KeyModifiers::NONE =>
                        {
                            self.selected = (self.selected + 1) % items.len()
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(5)
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(5)
                        }
                        KeyCode::PageUp => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(10)
                        }
                        KeyCode::PageDown => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(10)
                        }
                        KeyCode::Left => self.draft.left(),
                        KeyCode::Right => self.draft.right(),
                        KeyCode::Home => self.draft.home(),
                        KeyCode::End => self.draft.end(),
                        KeyCode::Backspace => {
                            self.draft.backspace();
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        KeyCode::Delete => {
                            self.draft.delete();
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.select_all();
                        }
                        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.end();
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_start();
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_end();
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_word();
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        KeyCode::Char('/') if text_key(key) && self.draft.is_empty() => {
                            self.picker.open_from_slash();
                            self.selection = None;
                        }
                        KeyCode::Char(character) if text_key(key) && !character.is_control() => {
                            let mut buf = [0u8; 4];
                            self.draft.insert(character.encode_utf8(&mut buf));
                            self.selected = 0;
                            self.menu_closed = false;
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => {
                    if let Some(target) = self.chat_mouse(mouse, items.len())
                        && let Some(command) = self.handle_hit(target, directory, model)?
                        && !command.is_empty()
                    {
                        return Ok(StreamControl::Command(command));
                    }
                }
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    self.selection = None;
                }
                Event::Paste(text) => {
                    if self.picker.open {
                        for ch in text.chars() {
                            self.picker.push_char(ch);
                        }
                    } else {
                        self.handle_composer_paste(&text);
                        self.selected = 0;
                        self.menu_closed = false;
                    }
                }
                _ => {}
            }
            if !pending_draw && is_key && self.draw_composer_fast(directory)? {
                return Ok(StreamControl::Continue);
            }
            self.draw(history, Some((output, reasoning)), model, directory)?;
        } else if pending_draw {
            self.draw(history, Some((output, reasoning)), model, directory)?;
        }
        Ok(StreamControl::Continue)
    }

    fn submit_draft(&mut self) -> String {
        let taken = std::mem::take(&mut self.draft);
        if self.submitted.last() != Some(&taken) {
            self.submitted.push(taken.clone());
        }
        let command = taken.slash_command();
        self.submitted_draft = if command.is_some() { None } else { Some(taken) };
        self.saved_draft = None;
        self.nav = None;
        self.menu_closed = false;
        self.selected = 0;
        self.scroll = 0;
        self.scroll_anchor = None;
        self.history_focus = None;
        self.armed = false;
        self.notice.clear();
        command.unwrap_or_default()
    }

    pub(super) fn take_draft(&mut self) -> Option<Draft> {
        self.submitted_draft.take()
    }

    pub(super) fn restore_draft(&mut self, draft: Draft) {
        self.draft = draft;
    }

    fn paste_prompt(&mut self, text: &str) {
        self.draft.paste(text);
        self.notice.clear();
    }

    fn try_attach_pasted_image_path(&mut self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
            return false;
        }
        let unquoted = trimmed
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                trimmed
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .unwrap_or(trimmed);
        let path = Path::new(unquoted);
        let is_img = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
                )
            });
        if !is_img || !path.is_file() {
            return false;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if meta.len() > super::media::MAX_INPUT_BYTES as u64 {
            self.notice(tr!("Изображение превышает 8 МиБ.", "Image exceeds 8 MiB."));
            return true;
        }
        match std::fs::read(path).and_then(|raw| {
            super::media::decode_detailed(&raw)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
        }) {
            Ok(decoded) => {
                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image.png".to_owned());
                self.draft.insert_part(Part::Image(super::draft::ImagePart {
                    label,
                    path: Some(unquoted.to_owned()),
                    decoded: Some(decoded),
                }));
                self.notice.clear();
                true
            }
            Err(error) => {
                self.notice(&error.to_string());
                true
            }
        }
    }

    fn handle_composer_paste(&mut self, text: &str) {
        #[cfg(windows)]
        if text.is_empty() {
            self.paste_clipboard();
            return;
        }
        if self.try_attach_pasted_image_path(text) {
            return;
        }
        self.paste_prompt(text);
    }

    #[cfg(windows)]
    fn paste_clipboard(&mut self) {
        match selection::paste_image() {
            Ok(Some((label, decoded))) => {
                self.draft.insert_part(Part::Image(super::draft::ImagePart {
                    label,
                    path: None,
                    decoded: Some(decoded),
                }));
                self.selection = None;
                self.selected = 0;
                self.menu_closed = false;
                self.armed = false;
                self.nav = None;
                self.notice.clear();
                return;
            }
            Err(error) => {
                self.notice(&error.to_string());
                return;
            }
            Ok(None) => {}
        }
        match selection::paste() {
            Ok(Some(text)) => {
                self.paste_prompt(&text);
                self.selection = None;
                self.selected = 0;
                self.menu_closed = false;
                self.armed = false;
                self.nav = None;
            }
            Ok(None) => self.notice(tr!(
                "В буфере обмена нет текста или изображения.",
                "There is no text or image on the clipboard."
            )),
            Err(error) => self.notice(&error.to_string()),
        }
    }

    pub(super) fn vision_unsupported_menu(&mut self, labels: &[String]) -> Result<Option<usize>> {
        let joined = labels.join(", ");
        let options = [
            tr!("Выбрать другую модель", "Choose another model").into(),
            trf!("Убрать изображения ({joined})", "Remove images ({joined})"),
            tr!("Вернуться к черновику", "Back to draft").into(),
        ];
        self.choose(
            tr!("Модель принимает только текст", "Model accepts text only"),
            &options,
        )
    }

    pub(super) fn set_reply_metrics(&mut self, mode: super::settings::ReplyMetricsMode) {
        if self.reply_metrics != mode {
            self.reply_metrics = mode;
            self.cache = None;
        }
    }

    pub(super) fn begin_turn(&mut self, started: Instant) {
        self.notice.clear();
        self.turn = Some(Turn {
            started,
            input: 0,
            output: 0,
            cached: 0,
            reasoning: 0,
            rounds: 0,
            last_round_context: 0,
            model: None,
            estimated: false,
            first: None,
            request_seconds: 0.0,
            writing: false,
            mode: self.dialog_mode,
        });
    }

    pub(super) fn set_turn_model(&mut self, model: &str) {
        if let Some(turn) = &mut self.turn
            && !model.is_empty()
        {
            turn.model = Some(model.to_owned());
        }
    }

    pub(super) fn track(&mut self, output: &str, reasoning: &str) {
        if let Some(turn) = &mut self.turn {
            if !output.is_empty() || !reasoning.is_empty() {
                turn.first.get_or_insert_with(Instant::now);
            }
            turn.writing = !output.is_empty();
        }
    }

    pub(super) fn record_reply(&mut self, input: u32, output: u32, estimated: bool, elapsed: f32) {
        self.record_reply_details(input, output, None, None, estimated, elapsed);
    }

    pub(super) fn record_reply_details(
        &mut self,
        input: u32,
        output: u32,
        cached: Option<u32>,
        reasoning: Option<u32>,
        estimated: bool,
        elapsed: f32,
    ) {
        if let Some(turn) = &mut self.turn {
            turn.input = turn.input.saturating_add(input);
            turn.output = turn.output.saturating_add(output);
            turn.cached = turn.cached.saturating_add(cached.unwrap_or(0));
            turn.reasoning = turn.reasoning.saturating_add(reasoning.unwrap_or(0));
            turn.rounds = turn.rounds.saturating_add(1);
            turn.last_round_context = input.saturating_add(output);
            turn.estimated |= estimated;
            turn.request_seconds += elapsed;
            turn.writing = false;
        }
    }

    pub(super) fn finish_turn(&mut self) -> Option<Receipt> {
        let turn = self.turn.take()?;
        let duration = turn.started.elapsed().as_secs_f32();
        let speed = turn.output as f32 / turn.request_seconds.max(0.05);
        let ttft = turn
            .first
            .map(|first| first.duration_since(turn.started).as_secs_f32());
        self.stats.tin = self.stats.tin.saturating_add(turn.input);
        self.stats.tout = self.stats.tout.saturating_add(turn.output);
        self.stats.turns = self.stats.turns.saturating_add(1);
        let receipt = Receipt {
            input: turn.input,
            output: turn.output,
            cached: (turn.cached > 0).then_some(turn.cached),
            reasoning: (turn.reasoning > 0).then_some(turn.reasoning),
            estimated: turn.estimated,
            duration,
            speed,
            ttft,
            rounds: turn.rounds,
            model: turn.model,
            context_tokens: (turn.last_round_context > 0).then_some(turn.last_round_context),
        };
        self.stats.last = Some(receipt.clone());
        Some(receipt)
    }

    fn picker_scope(&self, streaming: bool) -> super::catalog::Scope {
        super::catalog::Scope::for_screen(
            self.recovery,
            self.planning,
            if streaming {
                super::catalog::Source::Streaming
            } else {
                super::catalog::Source::Input
            },
        )
    }

    fn handle_picker_key(
        &mut self,
        key: KeyEvent,
        streaming: bool,
        model: &str,
        directory: &Path,
    ) -> Result<Option<String>> {
        let scope = self.picker_scope(streaming);
        let matches = self.picker.matches(scope);
        let rows = terminal::size().map_or(30, |(_, h)| h);
        self.picker.sync(rows, matches.len());
        match key.code {
            KeyCode::Esc => {
                self.picker.close();
                Ok(None)
            }
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                self.picker.close();
                Ok(None)
            }
            KeyCode::Up => {
                self.picker.step_wrap(-1);
                Ok(None)
            }
            KeyCode::Down => {
                self.picker.step_wrap(1);
                Ok(None)
            }
            KeyCode::PageUp => {
                self.picker.advance(-self.picker.page_size());
                Ok(None)
            }
            KeyCode::PageDown => {
                self.picker.advance(self.picker.page_size());
                Ok(None)
            }
            KeyCode::Home => {
                self.picker.home();
                Ok(None)
            }
            KeyCode::End => {
                self.picker.end();
                Ok(None)
            }
            KeyCode::Backspace => {
                if !self.picker.backspace() {
                    self.picker.close();
                }
                Ok(None)
            }
            KeyCode::Char('u' | 'w') if key.modifiers == KeyModifiers::CONTROL => {
                if !self.picker.clear_query() {
                    self.picker.close();
                }
                Ok(None)
            }
            KeyCode::Tab => {
                if let Some(entry) = matches.get(self.picker.selected)
                    && self.picker.from_slash
                {
                    let key_text = entry.key;
                    self.picker.close();
                    self.draft.insert(&format!("{key_text} "));
                } else {
                    self.picker.step_wrap(1);
                }
                Ok(None)
            }
            KeyCode::Enter => {
                let Some(entry) = matches.get(self.picker.selected) else {
                    return Ok(None);
                };
                let cmd = entry.key.to_owned();
                self.picker.close();
                if !streaming && cmd == "/status" {
                    self.status_panel(model, directory)?;
                    return Ok(None);
                }
                self.submitted_draft = None;
                Ok(Some(cmd))
            }
            KeyCode::Char(' ') if text_key(key) && self.picker.from_slash => {
                let typed = format!("/{} ", self.picker.query);
                self.picker.close();
                self.draft.insert(&typed);
                Ok(None)
            }
            KeyCode::Char('/')
                if text_key(key) && self.picker.from_slash && !self.picker.query.is_empty() =>
            {
                let typed = format!("/{}/", self.picker.query);
                self.picker.close();
                self.draft.insert(&typed);
                Ok(None)
            }
            #[cfg(windows)]
            _ if is_paste_key_event(key) => {
                if let Ok(Some(text)) = selection::paste() {
                    for ch in text.chars() {
                        self.picker.push_char(ch);
                    }
                }
                Ok(None)
            }
            KeyCode::Char(ch) if text_key(key) && !ch.is_control() => {
                self.picker.push_char(ch);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn menu(&self, directory: &Path) -> Vec<MenuItem> {
        if self.picker.open || self.menu_closed || self.nav.is_some() {
            return Vec::new();
        }
        let prefix = self.draft.completion_prefix();
        if !self.recovery
            && let Some(query) = super::attachment_prefix(prefix.rsplit('\n').next().unwrap_or(""))
        {
            return self.at_mentions(directory, query);
        }
        Vec::new()
    }

    fn at_mentions(&self, directory: &Path, query: &str) -> Vec<MenuItem> {
        let mut out = Vec::new();
        let raw_q = query.trim_start_matches('"');
        let path_mode = query.starts_with('"') || raw_q.contains('/');
        let needle = raw_q.to_lowercase();

        if !path_mode {
            let mut matched_mentions: Vec<(u8, u8, MenuItem)> = Vec::new();
            for src in &self.mentions {
                let name_lower = src.name.to_lowercase();
                let desc_lower = src.description.to_lowercase();
                let rank = if needle.is_empty() || name_lower == needle {
                    0
                } else if name_lower.starts_with(&needle) {
                    1
                } else if name_lower.contains(&needle) {
                    2
                } else if desc_lower.contains(&needle) {
                    3
                } else {
                    continue;
                };
                let (kind_order, glyph, badge, kind) = match src.kind {
                    MentionKind::Skill => (
                        0u8,
                        "✦",
                        tr!("Скилл", "Skill").to_owned(),
                        MenuKind::Skill(src.name.clone()),
                    ),
                    MentionKind::Tool => (
                        1u8,
                        "⚙",
                        tr!("Инструмент", "Tool").to_owned(),
                        MenuKind::Tool(src.name.clone()),
                    ),
                    MentionKind::McpTool => (
                        2u8,
                        "⚙",
                        "MCP".to_owned(),
                        MenuKind::McpTool(src.name.clone()),
                    ),
                };
                matched_mentions.push((
                    rank,
                    kind_order,
                    MenuItem {
                        key: format!("{glyph} @{}", src.name),
                        badge,
                        detail: src.description.clone(),
                        kind,
                    },
                ));
            }
            matched_mentions.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.key.to_lowercase().cmp(&b.2.key.to_lowercase()))
            });
            out.extend(matched_mentions.into_iter().map(|(_, _, item)| item));
        }

        for (path, label) in super::attachment_choices(directory, query) {
            out.push(MenuItem {
                key: path,
                badge: label.to_owned(),
                detail: String::new(),
                kind: MenuKind::File,
            });
        }
        out
    }

    fn complete_menu_item(&mut self, directory: &Path, item: &MenuItem) -> Option<String> {
        let prefix = self.draft.completion_prefix();
        match &item.kind {
            MenuKind::Skill(name) => {
                if let Some(query) =
                    super::attachment_prefix(prefix.rsplit('\n').next().unwrap_or(""))
                {
                    let remove = query.graphemes(true).count() + 1;
                    self.draft
                        .replace_tail_part(remove, Part::Skill { name: name.clone() });
                    self.menu_closed = true;
                }
                None
            }
            MenuKind::Tool(name) | MenuKind::McpTool(name) => {
                if let Some(query) =
                    super::attachment_prefix(prefix.rsplit('\n').next().unwrap_or(""))
                {
                    let remove = query.graphemes(true).count() + 1;
                    self.draft
                        .replace_tail_part(remove, Part::Tool { name: name.clone() });
                    self.menu_closed = true;
                }
                None
            }
            MenuKind::File => self.complete(directory, &item.key),
        }
    }

    fn complete(&mut self, directory: &Path, item: &str) -> Option<String> {
        let prefix = self.draft.completion_prefix();
        if let Some(rest) = item.strip_prefix('@') {
            if let Some(query) = super::attachment_prefix(prefix.rsplit('\n').next().unwrap_or(""))
            {
                let remove = query.graphemes(true).count() + 1;
                if item.ends_with('/') {
                    self.draft.replace_tail_text(remove, item);
                    self.menu_closed = false;
                } else {
                    let clean = rest.trim_matches('"').to_owned();
                    match super::files::inspect(directory, &clean) {
                        Ok(super::files::Kind::Directory) => {
                            let dir_token = if clean.contains(char::is_whitespace) {
                                format!("@\"{clean}/")
                            } else {
                                format!("@{clean}/")
                            };
                            self.draft.replace_tail_text(remove, &dir_token);
                            self.menu_closed = false;
                        }
                        Ok(super::files::Kind::Large(size)) => {
                            let part = if self.dialog_mode() == DialogMode::Agent {
                                Part::Reference { path: clean, size }
                            } else {
                                Part::File(clean)
                            };
                            self.draft.replace_tail_part(remove, part);
                            self.menu_closed = true;
                        }
                        Ok(super::files::Kind::Binary(size)) => {
                            self.draft
                                .replace_tail_part(remove, Part::Reference { path: clean, size });
                            self.menu_closed = true;
                        }
                        Ok(super::files::Kind::Text) => {
                            self.draft.replace_tail_part(remove, Part::File(clean));
                            self.menu_closed = true;
                        }
                        Ok(super::files::Kind::Image) => {
                            let label = Path::new(&clean)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| clean.clone());
                            self.draft.replace_tail_part(
                                remove,
                                Part::Image(super::draft::ImagePart {
                                    label,
                                    path: Some(clean),
                                    decoded: None,
                                }),
                            );
                            self.menu_closed = true;
                        }
                        Err(error) => {
                            self.notice(&error.to_string());
                            self.menu_closed = true;
                        }
                    }
                }
            }
            return None;
        }
        let token = prefix.split_whitespace().last().unwrap_or("");
        self.draft
            .replace_tail_text(token.graphemes(true).count(), "");
        self.menu_closed = true;
        Some(item.to_owned())
    }

    fn chat_mouse(&mut self, mouse: MouseEvent, menu_count: usize) -> Option<input::HitTarget> {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                match input::route(Event::Mouse(mouse), &self.layout, &mut self.focus) {
                    Some(input::UiAction::ScrollPicker(delta)) => {
                        if self.picker.open {
                            self.picker.advance(if delta < 0 { -1 } else { 1 });
                        } else if menu_count > 0 {
                            if delta < 0 {
                                self.selected = (self.selected.min(menu_count - 1) + menu_count
                                    - 1)
                                    % menu_count;
                            } else {
                                self.selected =
                                    (self.selected.min(menu_count - 1) + 1) % menu_count;
                            }
                        }
                    }
                    Some(input::UiAction::ScrollTabs(delta)) => {
                        self.scroll_tab_bar(if delta < 0 { -1 } else { 1 });
                    }
                    Some(input::UiAction::ScrollRail(delta)) => {
                        let step = usize::from(delta.unsigned_abs()).max(2);
                        let max_scroll = self.overview.files.len().saturating_sub(1);
                        if delta < 0 {
                            self.overview.files_scroll =
                                self.overview.files_scroll.saturating_sub(step);
                        } else {
                            self.overview.files_scroll = self
                                .overview
                                .files_scroll
                                .saturating_add(step)
                                .min(max_scroll);
                        }
                    }
                    Some(input::UiAction::ScrollHistory(delta)) => {
                        let step = usize::from(delta.unsigned_abs()).max(3);
                        self.scroll_anchor = None;
                        if delta < 0 {
                            self.scroll = self.scroll.saturating_add(step);
                        } else {
                            self.scroll = self.scroll.saturating_sub(step);
                        }
                    }
                    _ => {}
                }
                None
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some((_, _, target)) = self.hits.hit(mouse.column, mouse.row) {
                    match target.clone() {
                        input::HitTarget::OverviewFolder
                        | input::HitTarget::OverviewToggleWorkspace => {
                            return Some(input::HitTarget::OverviewContextMenu {
                                rel: None,
                                is_dir: true,
                            });
                        }
                        input::HitTarget::OverviewToggleDir(rel)
                        | input::HitTarget::OverviewAttachDir(rel) => {
                            return Some(input::HitTarget::OverviewContextMenu {
                                rel: Some(rel),
                                is_dir: true,
                            });
                        }
                        input::HitTarget::OverviewAttachFile(rel) => {
                            return Some(input::HitTarget::OverviewContextMenu {
                                rel: Some(rel),
                                is_dir: false,
                            });
                        }
                        _ => {}
                    }
                }
                None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.hits.mouse_down(mouse.column, mouse.row) {
                    self.selection = None;
                } else if self.layout.text.contains(mouse.column, mouse.row) {
                    self.selection = None;
                    self.history_focus = None;
                    self.focus = input::Focus::Editor;
                    self.place_caret_at(mouse.column, mouse.row);
                } else {
                    self.selection = self.viewport.as_ref().and_then(|view| view.begin(mouse));
                }
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(target) = self.hits.mouse_up(mouse.column, mouse.row) {
                    return Some(target);
                }
                if let (Some(view), Some(selection)) = (&self.viewport, &mut self.selection) {
                    let url = selection.release_link(view, mouse);
                    selection.extend(view, mouse);
                    if let Some(url) = url {
                        self.selection = None;
                        if let Err(error) = selection::open_url(&url) {
                            self.notice(&error.to_string());
                        }
                    }
                }
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.hits.mouse_drag(mouse.column, mouse.row);
                if let (Some(view), Some(selection)) = (&self.viewport, &mut self.selection) {
                    selection.extend(view, mouse);
                    if usize::from(mouse.row) <= view.top {
                        self.scroll = self.scroll.saturating_add(1);
                    } else if usize::from(mouse.row) >= view.top + view.rows.len().saturating_sub(1)
                    {
                        self.scroll = self.scroll.saturating_sub(1);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn copy_selection(&mut self) -> bool {
        let (Some(view), Some(selection)) = (&self.viewport, &self.selection) else {
            return false;
        };
        let cached = self
            .cache
            .as_ref()
            .map_or(&[][..], |cache| cache.rows.as_slice());
        let live = view
            .rows
            .iter()
            .enumerate()
            .map(|(i, line)| (view.start + i, line))
            .filter(|(row, _)| *row >= cached.len());
        let Some(text) = selection.text(
            cached
                .iter()
                .enumerate()
                .map(|(i, r)| (i, &r.line))
                .chain(live),
        ) else {
            return false;
        };
        match selection::copy(&text) {
            Ok(()) => self.notice(tr!("Скопировано.", "Copied.")),
            Err(error) => self.notice(&error.to_string()),
        }
        self.armed = false;
        true
    }

    fn place_caret_at(&mut self, col: u16, row: u16) {
        let Some((content_x, first_row, layout)) = &self.draft_layout else {
            return;
        };
        if layout.lines.is_empty() {
            return;
        }
        let vis_row = if row < *first_row {
            0
        } else {
            usize::from(row - *first_row).min(layout.lines.len().saturating_sub(1))
        };
        let target_col = usize::from(col.saturating_sub(*content_x));
        if let Some(stop) = layout.stop_at(vis_row, target_col) {
            self.draft.set_caret(stop);
        }
    }

    fn inspect_chip(&mut self, part_index: usize) -> Result<()> {
        let Some(part) = self.draft.part(part_index).cloned() else {
            return Ok(());
        };
        let (title, text) = match part {
            Part::Paste(body) => {
                let count = body.lines().count().max(1);
                (trf!("Вставка · {} строк", "Paste · {} lines", count), body)
            }
            Part::File(path) => (tr!("Файл", "File").to_owned(), path),
            Part::Directory(path) => (
                tr!("Папка", "Folder").to_owned(),
                format!("{}/", path.trim_end_matches('/')),
            ),
            Part::Skill { name } => (tr!("Скилл", "Skill").to_owned(), name),
            Part::Tool { name } => (tr!("Инструмент", "Tool").to_owned(), name),
            Part::Reference { path, size } => (
                tr!("Ссылка на файл", "File reference").to_owned(),
                format!("{path}\n{}", super::draft::human_bytes(size)),
            ),
            Part::Image(image) => (
                tr!("Изображение", "Image").to_owned(),
                image.path.unwrap_or(image.label),
            ),
            Part::Text(_) => return Ok(()),
        };
        let width = usize::from(terminal::size()?.0)
            .saturating_sub(8)
            .clamp(36, 96)
            .saturating_sub(4);
        let mut lines = Vec::new();
        for raw in text.lines() {
            if raw.is_empty() {
                lines.push(Line::new());
            } else {
                lines.extend(render::wrap(&Line::of(raw, Style::fg(render::FG)), width));
            }
        }
        if lines.is_empty() {
            lines.push(Line::new());
        }
        self.overlay(&title, lines)
    }

    fn handle_hit(
        &mut self,
        target: input::HitTarget,
        directory: &Path,
        model: &str,
    ) -> Result<Option<String>> {
        match target {
            input::HitTarget::TabScroll(delta) => {
                self.scroll_tab_bar(isize::from(delta));
                Ok(None)
            }
            input::HitTarget::Tab(index) => Ok(Some(super::tabs::encode_control(
                super::tabs::TabCommand::Switch(index),
            ))),
            input::HitTarget::CloseTab(index) => {
                if self.last_streaming {
                    let is_active = self.tab_bar.get(index).is_some_and(|item| item.active);
                    if is_active {
                        if self.confirm_close_busy_tab()? {
                            return Ok(Some(super::tabs::encode_control(
                                super::tabs::TabCommand::CloseActive,
                            )));
                        }
                        return Ok(None);
                    }
                }
                Ok(Some(super::tabs::encode_control(
                    super::tabs::TabCommand::Close(index),
                )))
            }
            input::HitTarget::NewTab => Ok(Some(super::tabs::encode_control(
                super::tabs::TabCommand::New,
            ))),
            input::HitTarget::RestoreTab => Ok(Some(super::tabs::encode_control(
                super::tabs::TabCommand::Restore,
            ))),
            input::HitTarget::ComposerAdd => {
                self.attach_menu(directory)?;
                Ok(None)
            }
            input::HitTarget::ComposerSubmit => {
                if self.draft.is_empty()
                    || (self.draft.chips() == 0 && self.draft.plain().trim().is_empty())
                {
                    return Ok(None);
                }
                if self.last_streaming && self.draft.slash_command().is_none() {
                    let preview = self.draft.plain();
                    if self.confirm_queue_message(&preview)? {
                        let queued = std::mem::take(&mut self.draft);
                        self.queued = Some(queued);
                        self.submit_queued = false;
                        self.notice(tr!(
                            "Сообщение поставлено в очередь. Кликни по строке очереди, чтобы вернуть.",
                            "Message queued. Click the queue banner to retract it."
                        ));
                    }
                    return Ok(None);
                }
                if let Some(command) = self.draft.slash_command()
                    && super::catalog::parse(&command).is_some_and(|(key, _)| key == "/status")
                {
                    let _ = self.submit_draft();
                    self.status_panel(model, directory)?;
                    return Ok(None);
                }
                Ok(Some(self.submit_draft()))
            }
            input::HitTarget::ChipInspect(part_index) => {
                self.inspect_chip(part_index)?;
                Ok(None)
            }
            input::HitTarget::ChipRemove(part_index) => {
                if self.draft.remove_part(part_index) {
                    self.selection = None;
                    self.selected = 0;
                    self.menu_closed = false;
                    self.armed = false;
                }
                Ok(None)
            }
            input::HitTarget::ModelButton => Ok(Some("/model".into())),
            input::HitTarget::ReasoningButton => Ok(Some("/reasoning".into())),
            input::HitTarget::AccessButton => {
                self.access_menu()?;
                Ok(None)
            }
            input::HitTarget::OverviewToggle => {
                self.toggle_overview(model, directory)?;
                Ok(None)
            }
            input::HitTarget::OverviewTasks => Ok(Some("/tasks".into())),
            input::HitTarget::OverviewChanges => {
                let diff = self.change_log.preview();
                self.report(tr!("Изменения", "Changes"), &diff)?;
                Ok(None)
            }
            input::HitTarget::OverviewFolder => Ok(Some("/cd".into())),
            input::HitTarget::OverviewToggleWorkspace => {
                let currently_collapsed = self
                    .layout
                    .rail
                    .map(|r| {
                        overview::plan_rail(r.h, &self.overview, self.workspace_fold)
                            .workspace_collapsed
                    })
                    .unwrap_or(self.workspace_fold == overview::WorkspaceFold::ManualCollapsed);
                self.workspace_fold = if currently_collapsed {
                    overview::WorkspaceFold::ManualExpanded
                } else {
                    overview::WorkspaceFold::ManualCollapsed
                };
                self.hits.invalidate();
                Ok(None)
            }
            input::HitTarget::ToggleChatTasks => {
                let auto_expand = self.overview.steps.len() <= 4;
                let current = self.chat_tasks_expanded.unwrap_or(auto_expand);
                self.chat_tasks_expanded = Some(!current);
                self.hits.invalidate();
                Ok(None)
            }
            input::HitTarget::CancelCompaction => Ok(None),
            input::HitTarget::OverviewToggleDir(rel) => {
                if !self.explorer_expanded.remove(&rel) {
                    self.explorer_expanded.insert(rel);
                }
                self.overview.files = overview::scan_explorer(directory, &self.explorer_expanded);
                self.overview.files_scroll = self
                    .overview
                    .files_scroll
                    .min(self.overview.files.len().saturating_sub(1));
                self.hits.invalidate();
                Ok(None)
            }
            input::HitTarget::OverviewAttachDir(rel) => {
                self.attach_explorer_entry(directory, &rel);
                Ok(None)
            }
            input::HitTarget::OverviewAttachFile(rel) => {
                self.attach_explorer_entry(directory, &rel);
                Ok(None)
            }
            input::HitTarget::OverviewContextMenu { rel, is_dir } => {
                self.overview_context_menu(directory, rel.as_deref(), is_dir)
            }
            input::HitTarget::OverviewContext | input::HitTarget::ContextHint => {
                self.status_panel(model, directory)?;
                Ok(None)
            }
            input::HitTarget::DetailsHint => {
                self.selection = None;
                self.toggle_latest_details();
                Ok(None)
            }
            input::HitTarget::DismissNotice => {
                self.notice.clear();
                Ok(None)
            }
            input::HitTarget::RetractQueued => {
                if self.return_queued_to_draft() {
                    self.notice(tr!(
                        "Сообщение возвращено из очереди в черновик.",
                        "Queued message returned to draft."
                    ));
                }
                Ok(None)
            }
            input::HitTarget::CommandsButton => {
                self.picker.open_over_draft();
                self.selection = None;
                Ok(None)
            }
            input::HitTarget::PickerClose => {
                self.picker.close();
                Ok(None)
            }
            input::HitTarget::PickerItem(index) => {
                if self.picker.open {
                    let scope = self.picker_scope(self.last_streaming);
                    let matches = self.picker.matches(scope);
                    if let Some(entry) = matches.get(index) {
                        let command = entry.key.to_owned();
                        self.picker.close();
                        if !self.last_streaming && command == "/status" {
                            self.status_panel(model, directory)?;
                            return Ok(None);
                        }
                        self.submitted_draft = None;
                        return Ok(Some(command));
                    }
                    return Ok(None);
                }
                let items = self.menu(directory);
                if let Some(picked) = items.get(index).cloned()
                    && let Some(command) = self.complete_menu_item(directory, &picked)
                {
                    if super::catalog::parse(&command).is_some_and(|(key, _)| key == "/status") {
                        self.status_panel(model, directory)?;
                        return Ok(None);
                    }
                    self.submitted_draft = None;
                    return Ok(Some(command));
                }
                self.selected = 0;
                Ok(None)
            }
            input::HitTarget::DetailsToggle(_)
            | input::HitTarget::ReasoningToggle(_)
            | input::HitTarget::ToolsToggle(_)
            | input::HitTarget::ToolItemToggle(_)
            | input::HitTarget::ScrollLatest => {
                self.selection = None;
                self.apply_history_target(target);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    #[allow(dead_code)]
    pub(super) fn tool_started(&mut self, key: super::events::OpKey) {
        self.details.started(key);
    }

    fn attach_explorer_entry(&mut self, directory: &Path, rel: &str) {
        let clean = rel.trim_end_matches('/').to_owned();
        if clean.is_empty() {
            return;
        }
        match super::files::inspect(directory, &clean) {
            Ok(super::files::Kind::Directory) => {
                self.draft.insert_part(Part::Directory(clean));
                self.focus = input::Focus::Editor;
                self.selection = None;
                self.menu_closed = true;
                self.armed = false;
            }
            Ok(super::files::Kind::Text) => {
                self.draft.insert_part(Part::File(clean));
                self.focus = input::Focus::Editor;
                self.selection = None;
                self.menu_closed = true;
                self.armed = false;
            }
            Ok(super::files::Kind::Large(size)) => {
                let part = if self.dialog_mode() == DialogMode::Agent {
                    Part::Reference { path: clean, size }
                } else {
                    Part::File(clean)
                };
                self.draft.insert_part(part);
                self.focus = input::Focus::Editor;
                self.selection = None;
                self.menu_closed = true;
                self.armed = false;
            }
            Ok(super::files::Kind::Binary(size)) => {
                self.draft
                    .insert_part(Part::Reference { path: clean, size });
                self.focus = input::Focus::Editor;
                self.selection = None;
                self.menu_closed = true;
                self.armed = false;
            }
            Ok(super::files::Kind::Image) => {
                let label = Path::new(&clean)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| clean.clone());
                self.draft.insert_part(Part::Image(super::draft::ImagePart {
                    label,
                    path: Some(clean),
                    decoded: None,
                }));
                self.focus = input::Focus::Editor;
                self.selection = None;
                self.menu_closed = true;
                self.armed = false;
            }
            Err(error) => {
                self.notice(&error.to_string());
            }
        }
    }

    fn overview_context_menu(
        &mut self,
        directory: &Path,
        rel: Option<&str>,
        is_dir: bool,
    ) -> Result<Option<String>> {
        let title = match rel {
            Some(path) if is_dir => format!("{}/", path.trim_end_matches('/')),
            Some(path) => path.to_owned(),
            None => self.overview.project.clone(),
        };
        let options: Vec<String> = match (rel, is_dir) {
            (None, _) => vec![
                tr!("Открыть в проводнике", "Open in Explorer").into(),
                tr!(
                    "Сменить рабочую папку (/cd)",
                    "Change workspace folder (/cd)"
                )
                .into(),
            ],
            (Some(_), true) => vec![
                tr!("Открыть в проводнике", "Open in Explorer").into(),
                tr!("Вставить папку в чат", "Attach folder to chat").into(),
                tr!("Раскрыть / свернуть", "Expand / collapse").into(),
            ],
            (Some(_), false) => vec![
                tr!("Показать в проводнике", "Reveal in Explorer").into(),
                tr!("Вставить файл в чат", "Attach file to chat").into(),
            ],
        };
        let Some(pick) = self.choose(&title, &options)? else {
            return Ok(None);
        };
        match (rel, is_dir, pick) {
            (None, _, 0) => match super::files::reveal_in_explorer(directory, None, false) {
                Ok(()) => self.notice(tr!("Открыто в проводнике.", "Opened in Explorer.")),
                Err(error) => self.notice(&error.to_string()),
            },
            (None, _, 1) => return Ok(Some("/cd".into())),
            (Some(path), true, 0) => {
                match super::files::reveal_in_explorer(directory, Some(path), false) {
                    Ok(()) => self.notice(tr!("Открыто в проводнике.", "Opened in Explorer.")),
                    Err(error) => self.notice(&error.to_string()),
                }
            }
            (Some(path), true, 1) => {
                self.attach_explorer_entry(directory, path);
            }
            (Some(path), true, 2) => {
                if !self.explorer_expanded.remove(path) {
                    self.explorer_expanded.insert(path.to_owned());
                }
                self.overview.files = overview::scan_explorer(directory, &self.explorer_expanded);
                self.overview.files_scroll = self
                    .overview
                    .files_scroll
                    .min(self.overview.files.len().saturating_sub(1));
                self.hits.invalidate();
            }
            (Some(path), false, 0) => {
                match super::files::reveal_in_explorer(directory, Some(path), true) {
                    Ok(()) => self.notice(tr!("Открыто в проводнике.", "Opened in Explorer.")),
                    Err(error) => self.notice(&error.to_string()),
                }
            }
            (Some(path), false, 1) => {
                self.attach_explorer_entry(directory, path);
            }
            _ => {}
        }
        Ok(None)
    }

    fn attach_menu(&mut self, directory: &Path) -> Result<()> {
        let mut options: Vec<String> = Vec::new();
        let mut actions: Vec<Option<String>> = Vec::new();
        #[cfg(windows)]
        {
            options.push(
                tr!(
                    "Вставить из буфера · Ctrl+V / Alt+V / F7",
                    "Paste from clipboard · Ctrl+V / Alt+V / F7"
                )
                .into(),
            );
            actions.push(Some("__clipboard__".into()));
        }
        options.push(
            tr!(
                "Выбрать скилл, инструмент или файл через @…",
                "Pick a skill, tool, or file with @…"
            )
            .into(),
        );
        actions.push(Some("__at__".into()));
        let suggestions = super::attachment_choices(directory, "");
        for (name, _) in suggestions.into_iter().take(6) {
            if !name.ends_with('/') {
                options.push(name.clone());
                actions.push(Some(name));
            }
        }
        let Some(pick) = self.choose(tr!("Добавить в сообщение", "Attach to message"), &options)?
        else {
            return Ok(());
        };
        match actions.get(pick).and_then(|a| a.as_deref()) {
            #[cfg(windows)]
            Some("__clipboard__") => self.paste_clipboard(),
            Some("__at__") => {
                let prefix = self.draft.completion_prefix();
                if !prefix.is_empty() && !prefix.ends_with(char::is_whitespace) {
                    self.draft.insert(" @");
                } else {
                    self.draft.insert("@");
                }
                self.menu_closed = false;
                self.selected = 0;
            }
            Some(at_item) => {
                let prefix = self.draft.completion_prefix();
                if !prefix.is_empty() && !prefix.ends_with(char::is_whitespace) {
                    self.draft.insert(" @");
                } else {
                    self.draft.insert("@");
                }
                let _ = self.complete(directory, at_item);
            }
            None => {}
        }
        Ok(())
    }

    fn toggle_latest_details(&mut self) {
        if let Some(key) = self.last_details_key {
            self.details.toggle_group(key);
        } else {
            self.notice(tr!(
                "Пока нет подробностей для раскрытия.",
                "No details to expand yet."
            ));
        }
    }

    fn toggle_latest_tools(&mut self) {
        if let Some(key) = self.last_details_key {
            self.details.toggle_tools(key);
        } else {
            self.notice(tr!(
                "Пока нет инструментов для раскрытия.",
                "No tools to expand yet."
            ));
        }
    }

    fn toggle_latest_reasoning(&mut self) {
        if let Some(key) = self.last_summary_key {
            self.details.toggle_reasoning(key);
        } else {
            self.notice(tr!(
                "Провайдер не передал пояснение рассуждений.",
                "The provider did not return a reasoning summary."
            ));
        }
    }

    fn apply_history_target(&mut self, target: input::HitTarget) {
        match target {
            input::HitTarget::DetailsToggle(key) => self.details.toggle_group(key),
            input::HitTarget::ReasoningToggle(key) => self.details.toggle_reasoning(key),
            input::HitTarget::ToolsToggle(key) => self.details.toggle_tools(key),
            input::HitTarget::ToolItemToggle(key) => self.details.toggle_tool(key),
            input::HitTarget::ScrollLatest => {
                self.scroll = 0;
                self.scroll_anchor = None;
            }
            _ => {}
        }
    }

    fn cycle_history_focus(&mut self, backwards: bool) {
        if self.history_actions.is_empty() {
            self.history_focus = None;
            return;
        }
        let next = match &self.history_focus {
            None => {
                if backwards {
                    self.history_actions.len() - 1
                } else {
                    0
                }
            }
            Some(current) => match self.history_actions.iter().position(|t| t == current) {
                Some(idx) if backwards => {
                    if idx == 0 {
                        self.history_focus = None;
                        return;
                    }
                    idx - 1
                }
                Some(idx) => {
                    if idx + 1 >= self.history_actions.len() {
                        self.history_focus = None;
                        return;
                    }
                    idx + 1
                }
                None => 0,
            },
        };
        self.history_focus = self.history_actions.get(next).cloned();
    }

    pub(in crate::native) fn draw_draft(&mut self, layout: &layout::Layout) -> Result<()> {
        let ed = layout.editor;
        if ed.w < 6 || ed.h < 5 {
            return Ok(());
        }
        let border_style = Style::fg(render::LINE);
        let input_bg = Style::plain().with_bg(render::INPUT_BG);
        let input_fg = Style::fg(render::INPUT_FG).with_bg(render::INPUT_BG);
        let dim_input = Style::dim().with_bg(render::INPUT_BG);
        let focus_input = Style::brand().with_bg(render::INPUT_BG);
        let frame = self
            .appearance
            .as_ref()
            .map_or(super::appearance::Border::default(), |a| a.layout().border)
            .frame();
        let inner_w = usize::from(ed.w).saturating_sub(2);
        let content_x = ed.x.saturating_add(4);
        let content_w = inner_w.saturating_sub(6).max(1);
        let text_rows = usize::from(layout.text.h).max(1);

        // Top border
        let mut top = Line::of(frame.tl, border_style);
        if self.planning {
            top.push(frame.line, border_style);
            top.push(
                tr!(" ПЛАН ", " PLAN "),
                Style::fg(render::BG).with_bg(render::BRAND).bold(),
            );
        }
        if let Some((q, true)) = &self.pending_questions {
            let badge = trf!(
                " Вопросы {}/{} › ",
                " Questions {}/{} › ",
                q.answered_count(),
                q.len()
            );
            let badge_w = badge.width();
            if top.width() + badge_w + 3 <= usize::from(ed.w) {
                top.push(frame.line, border_style);
                let badge_x = ed.x + top.width() as u16;
                top.push(
                    badge,
                    if self.is_hovered(1050) {
                        Style::fg(render::BG).with_bg(render::BRAND).bold()
                    } else {
                        Style::brand().with_bg(render::CHIP_BG).bold()
                    },
                );
                self.hits.push(
                    layout::Rect::new(badge_x, ed.y, badge_w as u16, 1),
                    1050,
                    input::HitTarget::QuestionsBadge,
                );
            }
        }
        top.push(
            frame
                .line
                .repeat(usize::from(ed.w).saturating_sub(top.width() + 1)),
            border_style,
        );
        top.push(frame.tr, border_style);
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(ed.y),
            &top,
            usize::from(ed.w),
        )?;

        // Text + chips rows inside INPUT_BG
        let inline = self.draft.layout_inline(content_w, text_rows);
        let first_text_row = if inline.total_lines <= 1 && layout.text.h >= 3 {
            layout.caret_row
        } else {
            layout.text.y
        };
        let is_empty = self.draft.is_empty();
        let can_submit =
            !is_empty && (self.draft.chips() > 0 || !self.draft.plain().trim().is_empty());

        for offset in 0..layout.text.h {
            let screen_row = layout.text.y + offset;
            let mut row = Line::of(frame.side, border_style);
            let is_primary = screen_row == first_text_row;
            if is_primary {
                let add_hov = self.is_hovered(1001);
                if add_hov {
                    row.push(" + ", Style::fg(render::BG).with_bg(render::BRAND).bold());
                } else {
                    row.push(" ", input_bg);
                    row.push("+", focus_input);
                    row.push(" ", input_bg);
                }
                self.hits.push(
                    layout::Rect::new(ed.x + 1, screen_row, 3, 1),
                    1001,
                    input::HitTarget::ComposerAdd,
                );
            } else {
                row.push("   ", input_bg);
            }

            let line_idx = screen_row.checked_sub(first_text_row).map(usize::from);
            if self.picker.open && is_empty && is_primary {
                let q = format!("/{}▏", self.picker.query);
                row.push(clip(&q, content_w), focus_input.bold());
            } else if is_empty && is_primary {
                row.push("▏", focus_input.bold());
                row.push(" ", input_bg);
                let placeholder = tr!("Напиши сообщение…", "Write a message…");
                row.push(clip(placeholder, content_w.saturating_sub(2)), dim_input);
            } else if let Some(idx) = line_idx
                && let Some(line) = inline.lines.get(idx)
            {
                let all_selected = self.draft.is_all_selected();
                let mut used = 0usize;
                for span in &line.spans {
                    match span.kind {
                        super::draft::InlineKind::Text { stop } => {
                            let is_caret = !all_selected && stop == inline.caret_stop;
                            if is_caret && span.text == " " {
                                row.push("▏", focus_input.bold());
                            } else {
                                let style = if all_selected || is_caret {
                                    Style::fg(render::BG).with_bg(render::BRAND)
                                } else {
                                    input_fg
                                };
                                row.push(span.text.as_str(), style);
                            }
                        }
                        super::draft::InlineKind::ChipBody { part, stop } => {
                            let chip_id = 2000 + part as u64;
                            let hovered = self.is_hovered(chip_id);
                            let style = if hovered {
                                Style::fg(render::BG).with_bg(render::WARN).bold()
                            } else if all_selected || stop == inline.caret_stop {
                                Style::fg(render::BG).with_bg(render::BRAND)
                            } else {
                                Style::brand().with_bg(render::CHIP_BG)
                            };
                            row.push(span.text.as_str(), style);
                            self.hits.push(
                                layout::Rect::new(
                                    content_x + span.col as u16,
                                    screen_row,
                                    span.width as u16,
                                    1,
                                ),
                                chip_id,
                                input::HitTarget::ChipRemove(part),
                            );
                        }
                        super::draft::InlineKind::ChipClose { part, .. } => {
                            let chip_id = 2000 + part as u64;
                            let style = if self.is_hovered(chip_id) {
                                Style::fg(render::BG).with_bg(render::WARN).bold()
                            } else if all_selected {
                                Style::fg(render::BG).with_bg(render::BRAND)
                            } else {
                                Style::dim().with_bg(render::CHIP_BG)
                            };
                            row.push(span.text.as_str(), style);
                            self.hits.push(
                                layout::Rect::new(
                                    content_x + span.col as u16,
                                    screen_row,
                                    span.width as u16,
                                    1,
                                ),
                                chip_id,
                                input::HitTarget::ChipRemove(part),
                            );
                        }
                    }
                    used += span.width;
                }
                // Thin caret marker when caret is at end of this line
                if !all_selected
                    && idx == inline.caret_row
                    && inline.caret_col == used
                    && used < content_w
                {
                    row.push("▏", focus_input.bold());
                }
            }

            let target_before_submit = 1 + 3 + content_w;
            if row.width() > target_before_submit {
                row = row.truncate(target_before_submit);
            }
            row.pad_to(target_before_submit, input_bg);

            if is_primary {
                let sub_hov = self.is_hovered(1002);
                if sub_hov {
                    row.push(
                        " ↵ ",
                        if can_submit {
                            Style::fg(render::BG).with_bg(render::BRAND).bold()
                        } else {
                            Style::fg(render::FG).with_bg(render::CHIP_BG)
                        },
                    );
                } else {
                    row.push(" ", input_bg);
                    row.push(
                        "↵",
                        if can_submit {
                            focus_input
                        } else {
                            Style::fg(render::LINE).with_bg(render::INPUT_BG)
                        },
                    );
                    row.push(" ", input_bg);
                }
                self.hits.push(
                    layout::Rect::new(ed.right().saturating_sub(4), screen_row, 3, 1),
                    1002,
                    input::HitTarget::ComposerSubmit,
                );
            } else {
                row.push("   ", input_bg);
            }
            row.push(frame.side, border_style);
            put_line(
                &mut self.frame_out,
                usize::from(ed.x),
                usize::from(screen_row),
                &row,
                usize::from(ed.w),
            )?;
        }

        // Caret position for terminal cursor
        let caret_y = if is_empty {
            first_text_row
        } else {
            (first_text_row + inline.caret_row as u16).min(layout.text.bottom().saturating_sub(1))
        };
        let caret_x = if is_empty {
            content_x
        } else {
            content_x + (inline.caret_col.min(content_w.saturating_sub(1)) as u16)
        };
        self.caret_pos = (caret_x, caret_y);
        self.draft_layout = Some((content_x, first_text_row, inline));

        // Thin divider line between input and settings (inset 2 cells from borders, inert)
        let mut div = Line::of(frame.side, border_style);
        let pad = if inner_w >= 6 { 2 } else { 1 };
        div.push(" ".repeat(pad), input_bg);
        div.push(
            "─".repeat(inner_w.saturating_sub(pad * 2)),
            Style::fg(render::DIVIDER).with_bg(render::INPUT_BG),
        );
        div.push(" ".repeat(pad), input_bg);
        div.push(frame.side, border_style);
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(layout.divider_row),
            &div,
            usize::from(ed.w),
        )?;

        // Settings row inside SETTINGS_BG: bold model ▾ · focus reasoning ▾ ... [Access ▾]
        let set_bg = Style::plain().with_bg(render::SETTINGS_BG);
        let set_dim = Style::dim().with_bg(render::SETTINGS_BG);
        let set_model = Style::fg(render::FG).with_bg(render::SETTINGS_BG).bold();
        let set_focus = Style::brand().with_bg(render::SETTINGS_BG).bold();
        let badge_style = Style::brand().with_bg(render::CHIP_BG).bold();
        let mode_label = self.permission_mode.label();
        let badge_text = format!(" {mode_label} ▾ ");
        let badge_w = badge_text.width();
        let left_pad = if inner_w >= 48 { 2 } else { 1 };
        let left_budget = inner_w.saturating_sub(badge_w + left_pad + 3);

        let short_model = self
            .last_model
            .rsplit(" / ")
            .next()
            .unwrap_or(&self.last_model);
        let model_name = clip(short_model, left_budget.saturating_sub(16).max(8));
        let model_w = model_name.width() + 2;

        let reason_label = match self.reasoning {
            super::Reasoning::Off => tr!("выкл", "off"),
            super::Reasoning::ProviderDefault => tr!("по умолчанию", "default"),
            other => other.label(),
        };
        let reason_text = format!("{reason_label} ▾");
        let reason_w = reason_text.width();

        let mut settings_line = Line::of(frame.side, border_style);
        settings_line.push(" ".repeat(left_pad), set_bg);
        let model_x = ed.x + 1 + left_pad as u16;
        let model_hov = self.is_hovered(1010);
        if model_hov {
            settings_line.push(
                format!("{model_name} ▾"),
                Style::brand().with_bg(render::CHIP_BG).bold(),
            );
        } else {
            settings_line.push(&model_name, set_model);
            settings_line.push(" ▾", set_dim);
        }
        self.hits.push(
            layout::Rect::new(model_x, layout.settings.y, model_w as u16, 1),
            1010,
            input::HitTarget::ModelButton,
        );
        if model_w + 5 + reason_w <= left_budget {
            settings_line.push(
                "  ·  ",
                Style::fg(render::LINE).with_bg(render::SETTINGS_BG),
            );
            let reason_x = model_x + model_w as u16 + 5;
            let reason_hov = self.is_hovered(1011);
            settings_line.push(
                &reason_text,
                if reason_hov {
                    Style::brand().with_bg(render::CHIP_BG).bold()
                } else {
                    set_focus
                },
            );
            self.hits.push(
                layout::Rect::new(reason_x, layout.settings.y, reason_w as u16, 1),
                1011,
                input::HitTarget::ReasoningButton,
            );
        }
        // Explicitly show special modes only (never "Agent"/"Агент" in normal mode).
        let special = if self.recovery {
            Some(tr!("Восстановление", "Recovery"))
        } else if self.planning {
            Some(tr!("План", "Plan"))
        } else if self.dialog_mode() == DialogMode::Chat {
            Some(tr!("Только чат", "Chat only"))
        } else if self.diagnose {
            Some(tr!("Диагностика", "Diagnose"))
        } else {
            None
        };
        if let Some(tag) = special {
            let extra = format!("  ·  {tag}");
            if settings_line.width() + extra.width() <= 1 + left_budget {
                settings_line.push(extra, Style::fg(render::WARN).with_bg(render::SETTINGS_BG));
            }
        }
        let target_before_badge = usize::from(ed.w).saturating_sub(badge_w + 2);
        if settings_line.width() > target_before_badge {
            settings_line = settings_line.truncate(target_before_badge);
        }
        settings_line.pad_to(target_before_badge, set_bg);
        let badge_x = ed.x + target_before_badge as u16;
        let badge_hov = self.is_hovered(1012);
        settings_line.push(
            &badge_text,
            if badge_hov {
                Style::fg(render::BG).with_bg(render::BRAND).bold()
            } else {
                badge_style
            },
        );
        self.hits.push(
            layout::Rect::new(badge_x, layout.settings.y, badge_w as u16, 1),
            1012,
            input::HitTarget::AccessButton,
        );
        settings_line.push(" ", set_bg);
        settings_line.push(frame.side, border_style);
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(layout.settings.y),
            &settings_line,
            usize::from(ed.w),
        )?;

        // Bottom border (embeds /query, pos/total, and × when command picker is open)
        let bottom_y = ed.bottom().saturating_sub(1);
        let mut foot = Line::of(frame.bl, border_style);
        if self.picker.open {
            let scope = self.picker_scope(self.last_streaming);
            let total = self.picker.matches(scope).len();
            let pos = if total == 0 {
                0
            } else {
                self.picker.selected.min(total - 1) + 1
            };
            let counter = format!(" {pos}/{total} ");
            let close = " × ";
            let right_w = counter.width() + close.width() + 2;
            let left_budget = inner_w.saturating_sub(right_w + 3);
            if !self.draft.is_empty() && left_budget >= 4 {
                foot.push(frame.line.repeat(2), border_style);
                let q = format!(" /{}▏ ", self.picker.query);
                foot.push(clip(&q, left_budget), Style::brand().bold());
            }
            let target_counter = usize::from(ed.w).saturating_sub(right_w + 1);
            if foot.width() < target_counter {
                foot.push(
                    frame.line.repeat(target_counter - foot.width()),
                    border_style,
                );
            }
            foot.push(&counter, Style::dim());
            let close_x = ed.x + foot.width() as u16;
            foot.push(
                close,
                if self.is_hovered(1040) {
                    Style::fg(render::BG).with_bg(render::BRAND).bold()
                } else {
                    Style::brand().bold()
                },
            );
            self.hits.push(
                layout::Rect::new(close_x, bottom_y, close.width() as u16, 1),
                1040,
                input::HitTarget::PickerClose,
            );
            let rem = usize::from(ed.w).saturating_sub(foot.width() + 1);
            if rem > 0 {
                foot.push(frame.line.repeat(rem), border_style);
            }
            foot.push(frame.br, border_style);
        } else {
            foot.push(frame.line.repeat(inner_w), border_style);
            foot.push(frame.br, border_style);
        }
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(bottom_y),
            &foot,
            usize::from(ed.w),
        )?;
        Ok(())
    }

    fn draw_questions_panel(&mut self, layout: &layout::Layout) -> Result<()> {
        let Some((q, false)) = self.pending_questions.clone() else {
            return Ok(());
        };
        let ed = layout.editor;
        if ed.w < 12 || ed.h < 5 {
            return Ok(());
        }
        let border_style = Style::fg(render::LINE);
        let frame = self
            .appearance
            .as_ref()
            .map_or(super::appearance::Border::default(), |a| a.layout().border)
            .frame();
        let inner_w = usize::from(ed.w).saturating_sub(2);
        let inner_h = usize::from(ed.h).saturating_sub(2);
        let box_w = usize::from(ed.w);

        // Top border with separate clickable Cancel button (never confused with Esc collapse)
        let cancel_label = if box_w >= 46 {
            tr!(" Отменить ", " Cancel ")
        } else {
            tr!(" Отм ", " Cancel ")
        };
        let cancel_w = cancel_label.width();
        let mut top = Line::of(frame.tl, border_style);
        let before_cancel = box_w.saturating_sub(cancel_w + 3);
        if before_cancel > 1 {
            top.push(frame.line.repeat(before_cancel - 1), border_style);
            let cancel_x = ed.x + top.width() as u16;
            top.push(
                cancel_label,
                if self.is_hovered(5099) {
                    Style::fg(render::BG).with_bg(render::WARN).bold()
                } else {
                    Style::dim()
                },
            );
            self.hits.push(
                layout::Rect::new(cancel_x, ed.y, cancel_w as u16, 1),
                5099,
                input::HitTarget::QuestionCancel,
            );
            let rem = box_w.saturating_sub(top.width() + 1);
            if rem > 0 {
                top.push(frame.line.repeat(rem), border_style);
            }
        } else {
            top.push(frame.line.repeat(inner_w), border_style);
        }
        top.push(frame.tr, border_style);
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(ed.y),
            &top,
            box_w,
        )?;

        type PanelHit = (u16, u16, u64, input::HitTarget);
        let mut content_rows: Vec<(Line, Option<PanelHit>)> = Vec::new();
        let mut extra_hits: Vec<(usize, u16, u16, u64, input::HitTarget)> = Vec::new();
        let pad_left = 1usize;
        let usable_w = inner_w.saturating_sub(pad_left + 1).max(4);
        let total = q.len();
        let shown_num = if q.is_summary() {
            q.answered_count()
        } else {
            q.tab + 1
        };

        // Row 0: Counter + Tabs (or compact ‹ Title › on narrow screens) + × collapse
        let mut header = Line::of(" ", Style::plain());
        header.push(tr!("Вопросы", "Questions"), Style::fg(render::FG).bold());
        header.push(format!(" {shown_num}/{total}"), Style::dim());
        let close_w = 3usize; // " × "
        let tab_budget = usable_w.saturating_sub(header.width() + close_w + 2);
        let summary_label = tr!("Итог", "Summary");
        if box_w >= 61 && tab_budget >= 16 {
            header.push(" │ ", Style::fg(render::LINE));
            let per_tab = ((usable_w.saturating_sub(header.width() + close_w + 1)) / (total + 1))
                .saturating_sub(2)
                .clamp(4, 16);
            for k in 0..=total {
                let is_active = q.tab == k;
                let base_name = if k < total {
                    q.items()[k].title.as_str()
                } else {
                    summary_label
                };
                let prefix = if k < total && q.answer_of(k).is_some() && !is_active {
                    "✓ "
                } else {
                    ""
                };
                let label = format!(
                    " {prefix}{} ",
                    clip(base_name, per_tab.saturating_sub(prefix.width()).max(2))
                );
                let lw = label.width();
                if header.width() + lw + close_w > inner_w {
                    break;
                }
                let hit_x = ed.x + 1 + header.width() as u16;
                let style = if is_active {
                    Style::brand().with_bg(render::CHIP_BG).bold()
                } else {
                    Style::dim()
                };
                header.push(label, style);
                extra_hits.push((
                    0,
                    hit_x,
                    lw as u16,
                    5000 + k as u64,
                    input::HitTarget::QuestionTab(k),
                ));
                if header.width() + 1 + close_w <= inner_w {
                    header.push(" ", Style::plain());
                }
            }
        } else if tab_budget >= 6 {
            header.push(" ", Style::plain());
            let prev_x = ed.x + 1 + header.width() as u16;
            header.push("‹", Style::brand().bold());
            extra_hits.push((0, prev_x, 1, 5090, input::HitTarget::QuestionPrev));
            header.push(" ", Style::plain());
            let cur_title = if q.is_summary() {
                summary_label
            } else {
                q.items()[q.tab].title.as_str()
            };
            let title_budget = inner_w.saturating_sub(header.width() + close_w + 4).max(3);
            let badge = format!(" {} ", clip(cur_title, title_budget));
            let badge_w = badge.width();
            let badge_x = ed.x + 1 + header.width() as u16;
            header.push(badge, Style::brand().with_bg(render::CHIP_BG).bold());
            extra_hits.push((
                0,
                badge_x,
                badge_w as u16,
                5091,
                input::HitTarget::QuestionNext,
            ));
            header.push(" ", Style::plain());
            let next_x = ed.x + 1 + header.width() as u16;
            header.push("›", Style::brand().bold());
            extra_hits.push((0, next_x, 1, 5092, input::HitTarget::QuestionNext));
        }
        let close_start = inner_w.saturating_sub(close_w);
        if header.width() > close_start {
            header = header.truncate(close_start);
        }
        header.pad_to(close_start, Style::plain());
        let close_x = ed.x + 1 + header.width() as u16;
        header.push(
            " × ",
            if self.is_hovered(5098) {
                Style::fg(render::BG).with_bg(render::BRAND).bold()
            } else {
                Style::dim()
            },
        );
        extra_hits.push((0, close_x, 3, 5098, input::HitTarget::QuestionCollapse));
        content_rows.push((header, None));

        let body_budget = inner_h.saturating_sub(1);
        let compact = body_budget < 8;

        if q.is_summary() {
            if !compact && body_budget > total + 3 {
                content_rows.push((Line::new(), None));
            }
            let mut sub = Line::of(" ", Style::plain());
            sub.push(
                clip(tr!("Проверь ответы", "Review answers"), usable_w),
                Style::fg(render::FG).bold(),
            );
            content_rows.push((sub, None));

            let list_budget = inner_h.saturating_sub(content_rows.len() + 1).max(1);
            let focus_idx = q.summary_row.min(total.saturating_sub(1));
            let win_start = focus_idx.saturating_sub(list_budget.saturating_sub(1));
            for (k, item) in q
                .items()
                .iter()
                .enumerate()
                .skip(win_start)
                .take(list_budget)
            {
                let selected = q.summary_row == k;
                let row_bg = selected.then_some(render::CHIP_BG);
                let title_col_w = (usable_w / 3).clamp(8, 18);
                let mut row = Line::of(" ", Style::plain());
                let mark = if selected { "› " } else { "  " };
                let num_title = format!("{mark}{}. {}", k + 1, item.title);
                let mut left_part = Line::of(
                    clip(&num_title, title_col_w),
                    match row_bg {
                        Some(bg) => Style::brand().with_bg(bg).bold(),
                        None => Style::dim(),
                    },
                );
                left_part.pad_to(
                    title_col_w + 1,
                    match row_bg {
                        Some(bg) => Style::plain().with_bg(bg),
                        None => Style::plain(),
                    },
                );
                row.extend(left_part);
                let ans_budget = usable_w
                    .saturating_sub(row.width().saturating_sub(1))
                    .max(4);
                match q.answer_of(k) {
                    Some(ans) => row.push(
                        clip(ans, ans_budget),
                        match row_bg {
                            Some(bg) => Style::fg(render::FG).with_bg(bg),
                            None => Style::fg(render::FG),
                        },
                    ),
                    None => row.push(
                        clip(tr!("Выбрать…", "Choose…"), ans_budget),
                        match row_bg {
                            Some(bg) => Style::fg(render::DEL).with_bg(bg),
                            None => Style::fg(render::DEL),
                        },
                    ),
                }
                if let Some(bg) = row_bg {
                    row.pad_to(inner_w.saturating_sub(1), Style::plain().with_bg(bg));
                }
                content_rows.push((
                    row,
                    Some((
                        ed.x + 1,
                        inner_w as u16,
                        5100 + k as u64,
                        input::HitTarget::QuestionTab(k),
                    )),
                ));
            }
            while content_rows.len() + 1 < inner_h {
                content_rows.push((Line::new(), None));
            }
            // Bottom action row inside box: Confirm / Go to gap
            let complete = q.is_complete();
            let btn_label = if complete {
                tr!(" Подтвердить ↵ ", " Confirm ↵ ")
            } else {
                tr!(" К вопросу ↵ ", " Next gap ↵ ")
            };
            let btn_style = if self.is_hovered(5199) || (complete && q.summary_row == total) {
                Style::fg(render::BG).with_bg(render::BRAND).bold()
            } else if complete {
                Style::brand().with_bg(render::CHIP_BG).bold()
            } else {
                Style::fg(render::WARN).with_bg(render::CHIP_BG).bold()
            };
            let mut foot_row = Line::of(" ", Style::plain());
            let btn_x = ed.x + 2;
            let btn_w = btn_label.width();
            foot_row.push(btn_label, btn_style);
            let helper = tr!("  Нажми строку для правки", "  Click a row to edit");
            if foot_row.width() + helper.width() <= inner_w {
                foot_row.push(helper, Style::dim());
            }
            let row_idx = content_rows.len();
            extra_hits.push((
                row_idx,
                btn_x,
                btn_w as u16,
                5199,
                input::HitTarget::QuestionConfirm,
            ));
            content_rows.push((foot_row, None));
        } else {
            let q_idx = q.tab;
            let item = &q.items()[q_idx];
            let selected = q.selected_row(q_idx);
            if !compact {
                content_rows.push((Line::new(), None));
            }
            let mut q_line = Line::of(" ", Style::plain());
            q_line.push(clip(&item.text, usable_w), Style::fg(render::FG).bold());
            content_rows.push((q_line, None));
            if !compact && inner_h.saturating_sub(content_rows.len()) > item.options.len() + 2 {
                content_rows.push((Line::new(), None));
            }

            let rows_left = inner_h.saturating_sub(content_rows.len()).max(1);
            let total_opts = item.options.len() + 1;
            let show_desc = !compact && rows_left >= total_opts * 2;
            let visible_opts = if show_desc {
                total_opts
            } else {
                rows_left.min(total_opts)
            };
            let win_start = selected.saturating_sub(visible_opts.saturating_sub(1));
            for k in win_start..(win_start + visible_opts).min(total_opts) {
                let opt = item.options.get(k);
                let is_sel = k == selected;
                let row_bg = is_sel.then_some(render::CHIP_BG);
                let mut line = Line::of(" ", Style::plain());
                let prefix = format!("{} {}  ", if is_sel { "›" } else { " " }, k + 1);
                let label_style = match row_bg {
                    Some(bg) => Style::brand().with_bg(bg).bold(),
                    None => Style::fg(render::FG),
                };
                line.push(&prefix, label_style);
                let rec_tag = if opt.is_some_and(|o| o.recommended) {
                    if box_w >= 48 {
                        tr!("  рекомендую", "  recommended")
                    } else {
                        " ★"
                    }
                } else {
                    ""
                };
                let body_budget = usable_w
                    .saturating_sub(prefix.width() + rec_tag.width())
                    .max(4);
                if let Some(opt) = opt {
                    line.push(clip(&opt.label, body_budget), label_style);
                    if !rec_tag.is_empty() {
                        line.push(
                            rec_tag,
                            match row_bg {
                                Some(bg) => Style::fg(render::ADD).with_bg(bg),
                                None => Style::fg(render::ADD),
                            },
                        );
                    }
                } else {
                    let custom_lbl = tr!("Свой ответ", "Custom answer");
                    let draft = q.custom_draft(q_idx);
                    if is_sel {
                        line.push(custom_lbl, label_style);
                        let rem = body_budget.saturating_sub(custom_lbl.width() + 2);
                        if rem >= 2 {
                            line.push("  ", Style::plain().with_bg(render::CHIP_BG));
                            let tail = tail_clip(draft, rem.saturating_sub(1));
                            line.push(tail, Style::fg(render::INPUT_FG).with_bg(render::CHIP_BG));
                            line.push("▏", Style::brand().with_bg(render::CHIP_BG).bold());
                        }
                    } else if !draft.is_empty() {
                        let shown = format!("{custom_lbl}: {draft}");
                        line.push(clip(&shown, body_budget), Style::dim());
                    } else {
                        line.push(clip(custom_lbl, body_budget), Style::dim());
                    }
                }
                if let Some(bg) = row_bg {
                    line.pad_to(inner_w.saturating_sub(1), Style::plain().with_bg(bg));
                }
                content_rows.push((
                    line,
                    Some((
                        ed.x + 1,
                        inner_w as u16,
                        5200 + k as u64,
                        input::HitTarget::QuestionOption(k),
                    )),
                ));
                if show_desc
                    && let Some(opt) = opt
                    && !opt.description.is_empty()
                {
                    let mut d_line = Line::of("      ", Style::plain());
                    d_line.push(
                        clip(&opt.description, usable_w.saturating_sub(5)),
                        Style::dim(),
                    );
                    content_rows.push((
                        d_line,
                        Some((
                            ed.x + 1,
                            inner_w as u16,
                            5200 + k as u64,
                            input::HitTarget::QuestionOption(k),
                        )),
                    ));
                }
            }
        }

        // Render inner rows inside box borders
        for offset in 0..inner_h {
            let y = ed.y + 1 + offset as u16;
            let mut row_line = Line::of(frame.side, border_style);
            if let Some((content, hit)) = content_rows.get(offset) {
                let mut body = content.clone();
                if body.width() > inner_w {
                    body = body.truncate(inner_w);
                }
                body.pad_to(inner_w, Style::plain());
                row_line.extend(body);
                if let Some((hx, hw, hid, target)) = hit {
                    self.hits
                        .push(layout::Rect::new(*hx, y, *hw, 1), *hid, target.clone());
                }
            } else {
                row_line.push(" ".repeat(inner_w), Style::plain());
            }
            row_line.push(frame.side, border_style);
            put_line(
                &mut self.frame_out,
                usize::from(ed.x),
                usize::from(y),
                &row_line,
                box_w,
            )?;
        }
        for (row_idx, hx, hw, hid, target) in extra_hits {
            if row_idx < inner_h {
                let y = ed.y + 1 + row_idx as u16;
                self.hits.push(layout::Rect::new(hx, y, hw, 1), hid, target);
            }
        }

        // Bottom border
        let bottom_y = ed.bottom().saturating_sub(1);
        let mut foot = Line::of(frame.bl, border_style);
        foot.push(frame.line.repeat(inner_w), border_style);
        foot.push(frame.br, border_style);
        put_line(
            &mut self.frame_out,
            usize::from(ed.x),
            usize::from(bottom_y),
            &foot,
            box_w,
        )?;
        Ok(())
    }

    pub(super) fn ask_questions(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        questions: super::questions::Questions,
    ) -> Result<serde_json::Value> {
        if let Some(headless) = &self.headless {
            let title = questions
                .items()
                .first()
                .map_or("Questions", |q| q.title.as_str());
            headless.declined(title);
            return Ok(questions.cancel());
        }
        self.pending_questions = Some((questions, false));
        loop {
            self.draw(history, None, model, directory)?;
            let ev = read_ui_event()?;
            let collapsed = self.pending_questions.as_ref().is_some_and(|(_, c)| *c);
            match ev {
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    self.selection = None;
                }
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::F(4) => {
                            self.toggle_overview(model, directory)?;
                            continue;
                        }
                        KeyCode::Char('s' | 'S' | 'ы' | 'Ы')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.toggle_overview(model, directory)?;
                            continue;
                        }
                        KeyCode::F(6) => {
                            self.access_menu()?;
                            continue;
                        }
                        KeyCode::Char('a' | 'A' | 'ф' | 'Ф')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.access_menu()?;
                            continue;
                        }
                        KeyCode::F(2) => {
                            self.selection = None;
                            self.toggle_latest_details();
                            continue;
                        }
                        KeyCode::Char('d' | 'D' | 'в' | 'В')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_details();
                            continue;
                        }
                        KeyCode::F(3) => {
                            self.selection = None;
                            self.toggle_latest_tools();
                            continue;
                        }
                        KeyCode::Char('e' | 'E' | 'у' | 'У')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_tools();
                            continue;
                        }
                        KeyCode::Char('r' | 'R' | 'к' | 'К')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_reasoning();
                            continue;
                        }
                        KeyCode::F(9) => {
                            if let Some((_, c)) = &mut self.pending_questions {
                                *c = false;
                            }
                            continue;
                        }
                        KeyCode::Char('q' | 'Q' | 'й' | 'Й')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            if let Some((_, c)) = &mut self.pending_questions {
                                *c = false;
                            }
                            continue;
                        }
                        KeyCode::PageUp => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(10);
                            continue;
                        }
                        KeyCode::PageDown => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(10);
                            continue;
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(5);
                            continue;
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(5);
                            continue;
                        }
                        _ => {}
                    }

                    if collapsed {
                        // Draft editing works freely while collapsed, but input is held without sending!
                        match key.code {
                            KeyCode::Esc => {
                                if self.history_focus.take().is_none() {
                                    let _ = self.selection.take();
                                }
                            }
                            KeyCode::Enter => {
                                if self.draft.is_empty() {
                                    if let Some((_, c)) = &mut self.pending_questions {
                                        *c = false;
                                    }
                                } else {
                                    self.notice(tr!(
                                        "Сначала ответь на вопросы (Alt+Q / F9). Черновик сохранён.",
                                        "Answer the questions first (Alt+Q / F9). Your draft is saved."
                                    ));
                                }
                            }
                            _ if newline_key(key) => self.draft.insert("\n"),
                            #[cfg(windows)]
                            KeyCode::F(7) => self.paste_clipboard(),
                            #[cfg(windows)]
                            _ if is_composer_paste_key(key) => {
                                self.paste_clipboard();
                            }
                            KeyCode::Left => self.draft.left(),
                            KeyCode::Right => self.draft.right(),
                            KeyCode::Home => self.draft.home(),
                            KeyCode::End => self.draft.end(),
                            KeyCode::Backspace => self.draft.backspace(),
                            KeyCode::Delete => self.draft.delete(),
                            KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                                self.draft.select_all();
                            }
                            KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                                self.draft.end();
                            }
                            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                                self.draft.kill_to_start();
                            }
                            KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                                self.draft.kill_to_end();
                            }
                            KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                                self.draft.kill_word();
                            }
                            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                                if !self.copy_selection() && self.draft.is_all_selected() {
                                    let _ = selection::copy(&self.draft.plain());
                                    self.draft.clear_selection();
                                }
                            }
                            KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => {
                                if self.draft.is_all_selected() {
                                    let _ = selection::copy(&self.draft.plain());
                                    self.draft.clear();
                                }
                            }
                            KeyCode::Char(ch) if text_key(key) && !ch.is_control() => {
                                let mut buf = [0u8; 4];
                                self.draft.insert(ch.encode_utf8(&mut buf));
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Expanded Questions / Summary panel key handling
                    let Some((q, c)) = &mut self.pending_questions else {
                        break;
                    };
                    match key.code {
                        KeyCode::Esc => {
                            *c = true;
                        }
                        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => {
                            let cancelled = q.cancel();
                            self.pending_questions = None;
                            return Ok(cancelled);
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if !self.copy_selection()
                                && let Some((q, _)) = self.pending_questions.take()
                            {
                                return Ok(q.cancel());
                            }
                        }
                        KeyCode::Tab => {
                            q.step_tab(1);
                        }
                        KeyCode::BackTab => {
                            q.step_tab(-1);
                        }
                        _ if q.is_summary() => {
                            let total = q.len();
                            match key.code {
                                KeyCode::Up => {
                                    q.summary_row = (q.summary_row + total) % (total + 1);
                                }
                                KeyCode::Down => {
                                    q.summary_row = (q.summary_row + 1) % (total + 1);
                                }
                                KeyCode::Left => q.step_tab(-1),
                                KeyCode::Right => q.step_tab(1),
                                KeyCode::Char(d @ '1'..='9') if text_key(key) => {
                                    let idx = usize::from(d as u8 - b'1');
                                    if idx < total {
                                        q.edit_from_summary(idx);
                                    }
                                }
                                KeyCode::Enter => {
                                    if q.summary_row < total {
                                        let idx = q.summary_row;
                                        q.edit_from_summary(idx);
                                    } else if let Ok(payload) = q.confirm() {
                                        self.pending_questions = None;
                                        self.notice.clear();
                                        return Ok(payload);
                                    } else if let Some(gap) = q.first_unanswered() {
                                        q.switch_tab(gap);
                                        self.notice(tr!(
                                            "Ответь на все вопросы перед подтверждением.",
                                            "Answer all questions before confirming."
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {
                            let q_idx = q.tab;
                            let rows = q.row_count(q_idx);
                            let sel = q.selected_row(q_idx);
                            let custom_idx = q.custom_index(q_idx);
                            match key.code {
                                KeyCode::Up => {
                                    q.set_selected_row(q_idx, (sel + rows - 1) % rows);
                                }
                                KeyCode::Down => {
                                    q.set_selected_row(q_idx, (sel + 1) % rows);
                                }
                                KeyCode::Left if sel != custom_idx => q.step_tab(-1),
                                KeyCode::Right if sel != custom_idx => q.step_tab(1),
                                KeyCode::Left if sel == custom_idx => q.custom_left(q_idx),
                                KeyCode::Right if sel == custom_idx => q.custom_right(q_idx),
                                KeyCode::Home if sel == custom_idx => q.custom_home(q_idx),
                                KeyCode::End if sel == custom_idx => q.custom_end(q_idx),
                                KeyCode::Delete if sel == custom_idx => q.custom_delete(q_idx),
                                KeyCode::Backspace if sel == custom_idx => {
                                    q.pop_custom_char(q_idx);
                                }
                                KeyCode::Char('a')
                                    if sel == custom_idx
                                        && key.modifiers == KeyModifiers::CONTROL =>
                                {
                                    q.custom_home(q_idx);
                                }
                                KeyCode::Char('e')
                                    if sel == custom_idx
                                        && key.modifiers == KeyModifiers::CONTROL =>
                                {
                                    q.custom_end(q_idx);
                                }
                                KeyCode::Char('w')
                                    if sel == custom_idx
                                        && key.modifiers == KeyModifiers::CONTROL =>
                                {
                                    q.custom_kill_word(q_idx);
                                }
                                KeyCode::Char('u')
                                    if sel == custom_idx
                                        && key.modifiers == KeyModifiers::CONTROL =>
                                {
                                    q.clear_custom_draft(q_idx);
                                }
                                KeyCode::Char(d @ '1'..='9')
                                    if sel != custom_idx && text_key(key) =>
                                {
                                    let opt = usize::from(d as u8 - b'1');
                                    if opt < custom_idx {
                                        q.choose_row(q_idx, opt);
                                        self.notice.clear();
                                    } else if opt == custom_idx {
                                        q.set_selected_row(q_idx, custom_idx);
                                    }
                                }
                                #[cfg(windows)]
                                _ if sel == custom_idx && is_paste_key_event(key) => {
                                    if let Ok(Some(text)) = selection::paste() {
                                        for ch in text.chars() {
                                            if !ch.is_control() {
                                                q.push_custom_char(q_idx, ch);
                                            }
                                        }
                                    }
                                }
                                KeyCode::Char(ch)
                                    if sel == custom_idx && text_key(key) && !ch.is_control() =>
                                {
                                    q.push_custom_char(q_idx, ch);
                                }
                                KeyCode::Enter => {
                                    if q.choose_row(q_idx, sel) {
                                        self.notice.clear();
                                    } else {
                                        self.notice(tr!(
                                            "Введи непустой ответ.",
                                            "Enter a non-empty answer."
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Event::Paste(text) => {
                    if collapsed {
                        self.paste_prompt(&text);
                    } else if let Some((q, false)) = &mut self.pending_questions
                        && !q.is_summary()
                    {
                        let q_idx = q.tab;
                        if q.selected_row(q_idx) == q.custom_index(q_idx) {
                            for ch in text.chars() {
                                if !ch.is_control() {
                                    q.push_custom_char(q_idx, ch);
                                }
                            }
                        }
                    }
                }
                Event::Mouse(mouse) => {
                    if matches!(mouse.kind, MouseEventKind::Moved) {
                        let _ = self.update_hover(mouse.column, mouse.row);
                        continue;
                    }
                    if let Some(target) = self.chat_mouse(mouse, 0) {
                        match target {
                            input::HitTarget::QuestionsBadge => {
                                if let Some((_, c)) = &mut self.pending_questions {
                                    *c = false;
                                }
                            }
                            input::HitTarget::QuestionCollapse => {
                                if let Some((_, c)) = &mut self.pending_questions {
                                    *c = true;
                                }
                            }
                            input::HitTarget::QuestionCancel => {
                                if let Some((q, _)) = self.pending_questions.take() {
                                    return Ok(q.cancel());
                                }
                            }
                            input::HitTarget::QuestionPrev => {
                                if let Some((q, false)) = &mut self.pending_questions {
                                    q.step_tab(-1);
                                }
                            }
                            input::HitTarget::QuestionNext => {
                                if let Some((q, false)) = &mut self.pending_questions {
                                    q.step_tab(1);
                                }
                            }
                            input::HitTarget::QuestionTab(k) => {
                                if let Some((q, false)) = &mut self.pending_questions {
                                    if q.is_summary() && k < q.len() {
                                        q.edit_from_summary(k);
                                    } else {
                                        q.switch_tab(k);
                                    }
                                }
                            }
                            input::HitTarget::QuestionOption(opt) => {
                                if let Some((q, false)) = &mut self.pending_questions
                                    && !q.is_summary()
                                {
                                    let q_idx = q.tab;
                                    let custom_idx = q.custom_index(q_idx);
                                    if opt == custom_idx {
                                        if q.selected_row(q_idx) == custom_idx
                                            && !q.custom_draft(q_idx).trim().is_empty()
                                        {
                                            q.choose_row(q_idx, opt);
                                            self.notice.clear();
                                        } else {
                                            q.set_selected_row(q_idx, custom_idx);
                                        }
                                    } else {
                                        q.choose_row(q_idx, opt);
                                        self.notice.clear();
                                    }
                                }
                            }
                            input::HitTarget::QuestionConfirm => {
                                if let Some((q, false)) = &mut self.pending_questions {
                                    if let Ok(payload) = q.confirm() {
                                        self.pending_questions = None;
                                        self.notice.clear();
                                        return Ok(payload);
                                    } else if let Some(gap) = q.first_unanswered() {
                                        q.switch_tab(gap);
                                        self.notice(tr!(
                                            "Ответь на все вопросы перед подтверждением.",
                                            "Answer all questions before confirming."
                                        ));
                                    }
                                }
                            }
                            other => {
                                let _ = self.handle_hit(other, directory, model)?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(serde_json::json!({"cancelled": true}))
    }

    /// Fast path that repaints only the composer box (~350 bytes) when a keystroke changes draft
    /// text without altering layout, picker, or history — cutting key-to-screen latency sharply.
    fn draw_composer_fast(&mut self, directory: &Path) -> Result<bool> {
        if self.headless.is_some()
            || self.background.is_empty()
            || self.picker.open
            || self.pending_questions.is_some()
            || self.compaction.is_some()
            || !self.menu(directory).is_empty()
        {
            return Ok(false);
        }
        let frame = self.layout;
        if frame.editor.w == 0 || frame.editor.h == 0 || frame.picker.is_some() {
            return Ok(false);
        }
        let content_w = usize::from(frame.text.w).saturating_sub(6).max(4);
        let wrapped_lines = self.draft.wrapped_line_count(content_w);
        let expected = layout::compute(
            frame.cols,
            frame.rows,
            self.overview_wanted,
            wrapped_lines,
            0,
        );
        if expected != frame {
            return Ok(false);
        }
        self.frame_out.clear();
        queue!(self.frame_out, BeginSynchronizedUpdate, Hide)?;
        self.draw_draft(&frame)?;
        queue!(self.frame_out, Hide, EndSynchronizedUpdate)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&self.frame_out)?;
        stdout.flush()?;
        Ok(true)
    }

    fn draw(
        &mut self,
        history: &[Message],
        pending: Option<(&str, &str)>,
        model: &str,
        directory: &Path,
    ) -> Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        let (terminal_width, terminal_height) = terminal::size()?;
        let width = usize::from(terminal_width);
        let height = usize::from(terminal_height);
        self.panel_frame = None;
        self.panel_hover = None;
        self.viewport = None;
        self.header_rect = None;
        self.last_model = model.to_owned();
        let streaming = pending.is_some();
        self.last_streaming = streaming;
        self.frame_out.clear();

        queue!(self.frame_out, BeginSynchronizedUpdate, Hide)?;
        fill_canvas(&mut self.frame_out, width, height)?;
        if width < 40 || height < 14 {
            put_line(
                &mut self.frame_out,
                0,
                0,
                &Line::of(
                    tr!(
                        "Увеличь окно: нужно минимум 40×14",
                        "Enlarge the window: at least 40×14"
                    ),
                    Style::dim(),
                ),
                width,
            )?;
            queue!(self.frame_out, EndSynchronizedUpdate)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(&self.frame_out)?;
            stdout.flush()?;
            self.background = self.frame_out.clone();
            return Ok(());
        }

        let questions_expanded = self
            .pending_questions
            .as_ref()
            .is_some_and(|(_, collapsed)| !*collapsed);
        let picker_entries = if self.picker.open && !questions_expanded {
            self.picker.matches(self.picker_scope(streaming))
        } else {
            Vec::new()
        };
        let menu = if self.picker.open || questions_expanded {
            Vec::new()
        } else {
            self.menu(directory)
        };
        let choices = if questions_expanded {
            0
        } else if self.picker.open {
            self.picker.sync(terminal_height, picker_entries.len())
        } else if menu.is_empty() {
            0
        } else {
            picker::height(terminal_height, menu.len())
        };
        let frame = if let Some((q, false)) = &self.pending_questions {
            let wanted_h = wanted_questions_height(q, terminal_height);
            layout::compute_panel_box(
                terminal_width,
                terminal_height,
                self.overview_wanted,
                wanted_h,
            )
        } else {
            let approx = layout::compute(
                terminal_width,
                terminal_height,
                self.overview_wanted,
                1,
                choices,
            );
            let content_w = usize::from(approx.text.w).saturating_sub(6).max(4);
            let wrapped_lines = self.draft.wrapped_line_count(content_w);
            layout::compute(
                terminal_width,
                terminal_height,
                self.overview_wanted,
                wrapped_lines,
                choices,
            )
        };
        let frame_changed = self.layout != frame;
        self.layout = frame;
        self.hits.begin_frame(frame_changed);

        // Single top tab bar (y = 0) across left column on SURFACE fill (#1D2025),
        // matching overview.png & KarryCode-Full-Preview.py:544-565.
        if frame.tabs.h > 0 {
            let fallback_items;
            let items: &[super::tabs::TabBarItem] = if self.tab_bar.is_empty() {
                fallback_items = [super::tabs::TabBarItem {
                    title: if self.temporary && history.is_empty() {
                        tr!("Временный чат", "Temporary").to_owned()
                    } else {
                        super::tabs::session_title(history)
                    },
                    active: true,
                    busy: streaming,
                    asking: self.pending_questions.is_some(),
                    conflict: false,
                    done: false,
                    temporary: self.temporary,
                }];
                &fallback_items
            } else {
                &self.tab_bar
            };
            let active_idx = items.iter().position(|t| t.active).unwrap_or(0);
            let tab_w = usize::from(frame.tabs.w);
            let slot_w = if tab_w >= 60 { 20usize } else { 16usize };
            let cap = (tab_w.saturating_sub(13) / slot_w).max(1);
            let max_first = items.len().saturating_sub(cap);
            if !self.tab_bar_manual_scroll {
                if active_idx < self.tab_bar_scroll {
                    self.tab_bar_scroll = active_idx;
                } else if active_idx >= self.tab_bar_scroll + cap {
                    self.tab_bar_scroll = active_idx + 1 - cap;
                }
            }
            self.tab_bar_scroll = self.tab_bar_scroll.min(max_first);
            let first = self.tab_bar_scroll;
            let last = (first + cap).min(items.len());

            let bar_bg = Style::plain().with_bg(render::SURFACE);
            let mut tabs = Line::of(" ", bar_bg);
            if first > 0 {
                let lx = frame.tabs.x + tabs.width() as u16;
                tabs.push(
                    " ‹ ",
                    if self.is_hovered(6900) {
                        Style::brand().with_bg(render::CHIP_BG).bold()
                    } else {
                        Style::dim().with_bg(render::SURFACE)
                    },
                );
                self.hits.push(
                    layout::Rect::new(lx, frame.tabs.y, 3, 1),
                    6900,
                    input::HitTarget::TabScroll(-1),
                );
            }
            for (j, item) in items.iter().enumerate().take(last).skip(first) {
                let tab_hit_id = 6000 + j as u64 * 2;
                let close_hit_id = tab_hit_id + 1;
                let tab_hov = self.is_hovered(tab_hit_id);
                let close_hov = self.is_hovered(close_hit_id);
                let bg = if item.active || tab_hov {
                    render::CHIP_BG
                } else {
                    render::SURFACE
                };
                let mark = if item.conflict {
                    "! "
                } else if item.asking {
                    "? "
                } else if item.busy {
                    "◉ "
                } else if item.done {
                    "✓ "
                } else if item.temporary {
                    "◌ "
                } else {
                    ""
                };
                let body_w = slot_w.saturating_sub(3).max(4);
                let raw_title = if j == active_idx && item.title.is_empty() {
                    if item.temporary && history.is_empty() {
                        tr!("Временный чат", "Temporary").to_owned()
                    } else {
                        super::tabs::session_title(history)
                    }
                } else {
                    item.title.clone()
                };
                let shown = clip(&format!("{mark}{raw_title}"), body_w.saturating_sub(2));
                let text_style = if item.conflict {
                    Style::fg(render::WARN).with_bg(bg).bold()
                } else if item.temporary && mark == "◌ " {
                    let s = Style::fg(render::WARN).with_bg(bg);
                    if item.active || tab_hov { s.bold() } else { s }
                } else if !mark.is_empty() {
                    let s = Style::brand().with_bg(bg);
                    if item.active || tab_hov { s.bold() } else { s }
                } else if item.active {
                    Style::fg(render::FG).with_bg(bg).bold()
                } else if tab_hov {
                    Style::fg(render::FG).with_bg(bg)
                } else {
                    Style::dim().with_bg(bg)
                };
                let tab_x = frame.tabs.x + tabs.width() as u16;
                let mut cell = Line::of(format!(" {shown}"), text_style);
                cell.pad_to(body_w, Style::plain().with_bg(bg));
                tabs.extend(cell);
                self.hits.push(
                    layout::Rect::new(tab_x, frame.tabs.y, body_w as u16, 1),
                    tab_hit_id,
                    input::HitTarget::Tab(j),
                );

                let close_x = frame.tabs.x + tabs.width() as u16;
                let close_style = if close_hov {
                    Style::fg(render::BG).with_bg(render::BRAND).bold()
                } else if item.active {
                    Style::brand().with_bg(render::CHIP_BG)
                } else {
                    Style::dim().with_bg(render::SURFACE)
                };
                tabs.push(" × ", close_style);
                self.hits.push(
                    layout::Rect::new(close_x, frame.tabs.y, 3, 1),
                    close_hit_id,
                    input::HitTarget::CloseTab(j),
                );
            }
            if last < items.len() {
                let rx = frame.tabs.x + tabs.width() as u16;
                tabs.push(
                    " › ",
                    if self.is_hovered(6901) {
                        Style::brand().with_bg(render::CHIP_BG).bold()
                    } else {
                        Style::dim().with_bg(render::SURFACE)
                    },
                );
                self.hits.push(
                    layout::Rect::new(rx, frame.tabs.y, 3, 1),
                    6901,
                    input::HitTarget::TabScroll(1),
                );
            }
            if tabs.width() + 4 <= tab_w {
                tabs.push(" ", bar_bg);
                let plus_x = frame.tabs.x + tabs.width() as u16;
                tabs.push(
                    " + ",
                    if self.is_hovered(6902) {
                        Style::fg(render::BG).with_bg(render::BRAND).bold()
                    } else {
                        Style::brand().with_bg(render::SURFACE).bold()
                    },
                );
                self.hits.push(
                    layout::Rect::new(plus_x, frame.tabs.y, 3, 1),
                    6902,
                    input::HitTarget::NewTab,
                );
            }
            if self.tab_bar_has_closed && tabs.width() + 4 <= tab_w {
                tabs.push(" ", bar_bg);
                let restore_x = frame.tabs.x + tabs.width() as u16;
                tabs.push(
                    " ↶ ",
                    if self.is_hovered(6903) {
                        Style::fg(render::BG).with_bg(render::BRAND).bold()
                    } else {
                        Style::dim().with_bg(render::SURFACE)
                    },
                );
                self.hits.push(
                    layout::Rect::new(restore_x, frame.tabs.y, 3, 1),
                    6903,
                    input::HitTarget::RestoreTab,
                );
            }
            let right_label = if frame.rail.is_none() {
                tr!(" Обзор ▸ ", " Overview ▸ ")
            } else {
                ""
            };
            if !right_label.is_empty() && tabs.width() + right_label.width() + 2 <= tab_w {
                let right_start = tab_w.saturating_sub(right_label.width() + 1);
                tabs.pad_to(right_start, bar_bg);
                tabs.push(
                    right_label,
                    if self.is_hovered(1020) {
                        Style::brand().with_bg(render::CHIP_BG).bold()
                    } else {
                        Style::brand().with_bg(render::SURFACE)
                    },
                );
                self.hits.push(
                    layout::Rect::new(
                        frame.tabs.x + right_start as u16,
                        frame.tabs.y,
                        right_label.width() as u16,
                        1,
                    ),
                    1020,
                    input::HitTarget::OverviewToggle,
                );
            }
            tabs.pad_to(tab_w, bar_bg);
            put_line(
                &mut self.frame_out,
                usize::from(frame.tabs.x),
                usize::from(frame.tabs.y),
                &tabs,
                tab_w,
            )?;
        }

        // Optional compact header: hidden by default until `/header`, or explicit extension pack header.
        let ext_header = self
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.layout().header);
        let show_header = match ext_header {
            Some(super::appearance::Header::Hidden) => false,
            Some(super::appearance::Header::Full | super::appearance::Header::Compact) => {
                !self.header_hidden || self.appearance.is_some()
            }
            None => !self.header_hidden,
        };
        let mut hist_y = usize::from(frame.history.y);
        let mut hist_h = usize::from(frame.history.h);
        let hist_x = usize::from(frame.history.x);
        let hist_w = usize::from(frame.history.w);
        if show_header && hist_h >= 6 {
            let show_mark = matches!(ext_header, None | Some(super::appearance::Header::Full))
                && hist_w >= 70
                && hist_h >= 12;
            let header_h = if show_mark { 9 } else { 4 };
            if hist_h > header_h + 1 {
                self.header_at(hist_x, hist_y, hist_w, model, directory, show_mark)?;
                self.header_rect = Some(layout::Rect::new(
                    frame.history.x,
                    frame.history.y,
                    frame.history.w,
                    header_h as u16,
                ));
                hist_y += header_h;
                hist_h = hist_h.saturating_sub(header_h);
            }
        }

        // Single-line notice, pinned non-dismissible temporary-chat banner, or probe status
        // sits inside the bottom row of history without shifting the composer frame.
        let (notice, notice_dismissible, notice_warn) = if let Some(probe) = &self.probe_status {
            (probe.clone(), false, true)
        } else if self.temporary {
            let transient = self.notice.text();
            if transient.is_empty() {
                (
                    tr!(
                        "◌ Временный чат · История не сохраняется",
                        "◌ Temporary chat · History will not be saved"
                    )
                    .to_owned(),
                    false,
                    true,
                )
            } else {
                (
                    trf!(
                        "◌ Временный чат · {transient}",
                        "◌ Temporary chat · {transient}"
                    ),
                    true,
                    true,
                )
            }
        } else {
            let text = self.notice.text().to_owned();
            let dismissible = !text.is_empty();
            (text, dismissible, false)
        };
        let notice_y = if !notice.is_empty() && hist_h >= 2 {
            hist_h -= 1;
            Some(hist_y + hist_h)
        } else {
            None
        };
        let queued_y = if self.queued.is_some() && hist_h >= 2 {
            hist_h -= 1;
            Some(hist_y + hist_h)
        } else {
            None
        };
        // Pre-plan right Overview rail so Tasks overflow into the chat dock stays in sync
        // on the exact same frame with zero duplication.
        if frame.rail.is_some() {
            self.ensure_explorer_loaded(directory);
        }
        let rail_plan = frame
            .rail
            .map(|r| overview::plan_rail(r.h, &self.overview, self.workspace_fold));
        let tasks_overflow_to_chat = !self.overview.steps.is_empty()
            && self.compaction.is_none()
            && rail_plan.is_none_or(|p| p.tasks_overflow);

        let compaction_band = if self.compaction.is_some() {
            if hist_h >= 6 {
                hist_h -= 2;
                Some((hist_y + hist_h, 2usize))
            } else if hist_h >= 2 {
                hist_h -= 1;
                Some((hist_y + hist_h, 1usize))
            } else {
                None
            }
        } else {
            None
        };
        let chat_tasks_band = if tasks_overflow_to_chat && hist_h >= 2 {
            let total = self.overview.steps.len();
            let auto_expand = total <= 4 && hist_h >= 10;
            let expanded = self.chat_tasks_expanded.unwrap_or(auto_expand) && hist_h >= 8;
            let wanted = if !expanded {
                1usize
            } else if total <= 4 {
                1 + total
            } else {
                5usize
            };
            let rows = wanted.min(hist_h.saturating_sub(2).max(1));
            hist_h -= rows;
            Some((hist_y + hist_h, rows, expanded))
        } else {
            None
        };

        if hist_h > 0 && hist_w > 0 {
            let receipts_sig = history
                .iter()
                .enumerate()
                .fold(0u64, |acc, (idx, message)| match &message.receipt {
                    Some(r) => {
                        acc.wrapping_mul(0x100000001b3)
                            .wrapping_add((idx as u64) + 1)
                            ^ (u64::from(r.input) << 32)
                            ^ u64::from(r.output)
                            ^ u64::from(r.duration.to_bits())
                    }
                    None => acc,
                });
            let key = CacheKey {
                messages: history.len(),
                bytes: history.iter().map(|message| message.content.len()).sum(),
                summary_bytes: history
                    .iter()
                    .map(|message| {
                        message
                            .public_summary
                            .as_deref()
                            .map_or(0, |summary| summary.len())
                    })
                    .sum(),
                receipts_sig,
                reply_metrics: self.reply_metrics,
                details_version: self.details.version(),
                commands_version: self.commands_version,
                session_key: self.session_key,
                focused: self.history_focus.clone(),
                width: hist_w,
            };
            if self.cache.as_ref().map(|cache| &cache.key) != Some(&key) {
                let (rows, last_details, last_summary) = details::render_history_with_metrics(
                    history,
                    hist_w,
                    self.session_key,
                    &self.details,
                    &self.commands,
                    self.history_focus.as_ref(),
                    self.reply_metrics,
                );
                self.cache = Some(Cache {
                    key,
                    rows,
                    last_details,
                    last_summary,
                });
            }
            if let Some(cache) = &self.cache {
                self.last_details_key = cache.last_details;
                self.last_summary_key = cache.last_summary;
                self.history_actions = cache.rows.iter().filter_map(|r| r.action.clone()).collect();
                if let Some(focused) = &self.history_focus
                    && !self.history_actions.contains(focused)
                {
                    self.history_focus = None;
                }
            }
            // During live streaming, NEVER render raw internal reasoning; only stream assistant text.
            if let Some((text, _reasoning)) = pending
                && !text.is_empty()
            {
                let tail_hash = hash_tail(text);
                let cache_hit = self.pending_cache.as_ref().is_some_and(|pc| {
                    pc.width == hist_w && pc.len == text.len() && pc.tail_hash == tail_hash
                });
                if !cache_hit {
                    self.pending_cache = Some(PendingCache {
                        width: hist_w,
                        len: text.len(),
                        tail_hash,
                        lines: render::assistant(text, hist_w),
                    });
                }
            } else {
                self.pending_cache = None;
            }
            let pending_lines: &[Line] = self
                .pending_cache
                .as_ref()
                .map_or(&[], |pc| pc.lines.as_slice());
            let cached_len = self.cache.as_ref().map_or(0, |cache| cache.rows.len());
            let total = cached_len + pending_lines.len();
            let max_scroll = total.saturating_sub(hist_h);
            let start = if self.scroll > 0 {
                if let Some(anchor) = self.scroll_anchor
                    && let Some(cache) = &self.cache
                    && let Some(anchor_idx) = details::find_anchor(&cache.rows, anchor)
                {
                    let clamped_start = anchor_idx.min(max_scroll);
                    self.scroll = max_scroll.saturating_sub(clamped_start);
                    clamped_start
                } else {
                    let scroll = self.scroll.min(max_scroll);
                    self.scroll = scroll;
                    (total - scroll).saturating_sub(hist_h)
                }
            } else {
                self.scroll_anchor = None;
                total.saturating_sub(hist_h)
            };
            if self.scroll > 0 {
                if let Some(cache) = &self.cache {
                    self.scroll_anchor =
                        cache.rows.get(start).map(|r| (r.message_id, r.line_offset));
                }
            } else {
                self.scroll_anchor = None;
            }
            if let Some(cache) = &self.cache {
                let viewport = Viewport {
                    top: hist_y,
                    left: hist_x,
                    width: hist_w,
                    start,
                    rows: cache
                        .rows
                        .iter()
                        .map(|r| &r.line)
                        .chain(pending_lines.iter())
                        .skip(start)
                        .take(hist_h)
                        .cloned()
                        .collect(),
                };
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|range| range.width() != hist_w)
                {
                    self.selection = None;
                }
                for (row, line) in viewport.rows.iter().enumerate() {
                    if let Some(highlight) = self
                        .selection
                        .as_ref()
                        .and_then(|range| range.highlight(start + row, line))
                    {
                        put_line(
                            &mut self.frame_out,
                            hist_x,
                            hist_y + row,
                            &highlight,
                            hist_w,
                        )?;
                    } else {
                        put_line(&mut self.frame_out, hist_x, hist_y + row, line, hist_w)?;
                    }
                    if let Some(hist_row) = cache.rows.get(start + row)
                        && let Some(target) = &hist_row.action
                    {
                        self.hits.push(
                            layout::Rect::new(
                                frame.history.x,
                                (hist_y + row) as u16,
                                frame.history.w,
                                1,
                            ),
                            history_hit_id(target),
                            target.clone(),
                        );
                    }
                }
                self.viewport = Some(viewport);
            }
            if start > 0 {
                let hint = Line::of(format!("↑ {start}"), Style::dim());
                let used = hint.width();
                put_line(
                    &mut self.frame_out,
                    hist_x + hist_w.saturating_sub(used),
                    hist_y,
                    &hint,
                    used,
                )?;
            }
            if self.scroll > 0 {
                let label = tr!(" ↓ К концу ", " ↓ Latest ");
                let pill_style = if self.is_hovered(0x50_0000_0000) {
                    Style::fg(render::BG).with_bg(render::BRAND).bold()
                } else {
                    Style::brand().with_bg(render::CHIP_BG).bold()
                };
                let pill = Line::of(label, pill_style);
                let used = pill.width().min(hist_w);
                let pill_x = hist_x + hist_w.saturating_sub(used);
                let pill_y = hist_y + hist_h.saturating_sub(1);
                put_line(&mut self.frame_out, pill_x, pill_y, &pill, used)?;
                self.hits.push(
                    layout::Rect::new(pill_x as u16, pill_y as u16, used as u16, 1),
                    0x50_0000_0000,
                    input::HitTarget::ScrollLatest,
                );
            }
        }

        if let Some((y, rows)) = compaction_band
            && let Some(banner) = self.compaction.clone()
        {
            self.draw_compaction_banner(hist_x, y, hist_w, rows, &banner)?;
        }

        if let Some((y, rows, expanded)) = chat_tasks_band {
            self.draw_chat_tasks_dock(hist_x, y, hist_w, rows, expanded)?;
        }

        if let Some(y) = queued_y
            && let Some(queued) = &self.queued
        {
            let q_hov = self.is_hovered(1029);
            let preview = clip(
                &sanitize_text(&queued.plain()),
                hist_w.saturating_sub(24).max(10),
            );
            let label = trf!(
                " ↳ В очереди: «{preview}»  × вернуть ",
                " ↳ Queued: \"{preview}\"  × retract "
            );
            let style = if q_hov {
                Style::fg(render::BG).with_bg(render::BRAND).bold()
            } else {
                Style::brand().with_bg(render::CHIP_BG)
            };
            let mut line = Line::of(label, style);
            if line.width() > hist_w {
                line = line.truncate(hist_w.saturating_sub(1));
                line.push("…", style);
            }
            let qw = line.width();
            put_line(&mut self.frame_out, hist_x, y, &line, hist_w)?;
            if qw > 0 {
                self.hits.push(
                    layout::Rect::new(hist_x as u16, y as u16, qw as u16, 1),
                    1029,
                    input::HitTarget::RetractQueued,
                );
            }
        }

        if let Some(y) = notice_y {
            let notice_hov = notice_dismissible && self.is_hovered(1028);
            let mut line = Line::of(
                notice,
                if notice_warn && !notice_hov {
                    Style::fg(render::WARN)
                } else if notice_hov {
                    Style::fg(render::FG).with_bg(render::CHIP_BG)
                } else {
                    Style::dim()
                },
            );
            if line.width() > hist_w {
                line = line.truncate(hist_w.saturating_sub(1));
                line.push("…", Style::dim());
            }
            let nw = line.width();
            put_line(&mut self.frame_out, hist_x, y, &line, hist_w)?;
            if notice_dismissible && nw > 0 {
                self.hits.push(
                    layout::Rect::new(hist_x as u16, y as u16, nw as u16, 1),
                    1028,
                    input::HitTarget::DismissNotice,
                );
            }
        }

        // Composer frame (or inline Questions / Summary panel when active & expanded)
        if questions_expanded {
            self.draw_questions_panel(&frame)?;
        } else {
            self.draw_draft(&frame)?;
        }

        // Right overview rail on wide screens (>= 100 cols)
        let (live_ctx_pct, live_ctx_tokens, live_ctx_over) = self.live_context_usage(directory);
        if let Some(rail) = frame.rail {
            overview::draw_rail(
                &mut self.frame_out,
                rail,
                &self.overview,
                rail_plan.unwrap_or_default(),
                live_ctx_pct,
                live_ctx_tokens,
                live_ctx_over,
                self.hovered_id,
                &mut self.hits,
            )?;
        }

        // Picker or @ attachment list directly below composer
        if let Some(picker_rect) = frame.picker {
            let visible = usize::from(picker_rect.h);
            let pw = usize::from(picker_rect.w);
            if self.picker.open {
                if picker_entries.is_empty() {
                    let mut line = Line::of(
                        format!("  {}", tr!("Нет совпадений", "No matches")),
                        Style::dim().with_bg(render::SURFACE),
                    );
                    line.pad_to(pw, Style::plain().with_bg(render::SURFACE));
                    put_line(
                        &mut self.frame_out,
                        usize::from(picker_rect.x),
                        usize::from(picker_rect.y),
                        &line,
                        pw,
                    )?;
                } else {
                    let thumb = self.picker.scrollbar_thumb();
                    let has_bar = thumb.is_some();
                    let text_w = pw.saturating_sub(usize::from(has_bar) * 2);
                    for (row_idx, (index, entry)) in picker_entries
                        .iter()
                        .enumerate()
                        .skip(self.picker.first)
                        .take(visible)
                        .enumerate()
                    {
                        let hit_id = 3000 + index as u64;
                        let selected = index == self.picker.selected;
                        let hovered = self.is_hovered(hit_id);
                        let row_bg = if selected || hovered {
                            render::CHIP_BG
                        } else {
                            render::SURFACE
                        };
                        let bg = Style::plain().with_bg(row_bg);
                        let mut line = Line::new();
                        line.push(
                            if selected { " › " } else { "   " },
                            if selected {
                                Style::brand().with_bg(row_bg).bold()
                            } else {
                                bg
                            },
                        );
                        line.push(
                            format!("{:<15}", entry.key),
                            if selected {
                                Style::brand().with_bg(row_bg).bold()
                            } else if hovered {
                                Style::brand().with_bg(row_bg)
                            } else {
                                Style::fg(render::FG).with_bg(row_bg)
                            },
                        );
                        let shortcut_str = entry.shortcut.unwrap_or("");
                        let shortcut_reserve = if shortcut_str.is_empty() || text_w < 46 {
                            0
                        } else {
                            shortcut_str.width() + 2
                        };
                        let hint_budget = text_w.saturating_sub(line.width() + shortcut_reserve);
                        if hint_budget > 0 {
                            line.push(
                                clip(entry.hint, hint_budget),
                                if selected || hovered {
                                    Style::fg(render::FG).with_bg(row_bg)
                                } else {
                                    Style::dim().with_bg(row_bg)
                                },
                            );
                        }
                        if shortcut_reserve > 0 {
                            let target_sc = text_w.saturating_sub(shortcut_str.width() + 1);
                            if line.width() < target_sc {
                                line.pad_to(target_sc, bg);
                            }
                            line.push(shortcut_str, Style::dim().with_bg(row_bg));
                        }
                        line.pad_to(text_w, bg);
                        if let Some(thumb_row) = thumb {
                            line.push(" ", bg);
                            if row_idx == thumb_row {
                                line.push("┃", Style::brand().with_bg(row_bg));
                            } else {
                                line.push("│", Style::fg(render::LINE).with_bg(row_bg));
                            }
                        }
                        let y = picker_rect.y + row_idx as u16;
                        put_line(
                            &mut self.frame_out,
                            usize::from(picker_rect.x),
                            usize::from(y),
                            &line,
                            pw,
                        )?;
                        self.hits.push(
                            layout::Rect::new(picker_rect.x, y, picker_rect.w, 1),
                            hit_id,
                            input::HitTarget::PickerItem(index),
                        );
                    }
                }
            } else {
                let window = self.selected.saturating_sub(visible.saturating_sub(1));
                let has_bar = menu.len() > visible && visible > 0;
                let text_w = if has_bar { pw.saturating_sub(2) } else { pw };
                let thumb = has_bar.then(|| {
                    let max_scroll = menu.len().saturating_sub(visible).max(1);
                    let denom = visible.saturating_sub(1);
                    if denom == 0 {
                        0
                    } else {
                        (window * denom + max_scroll / 2) / max_scroll
                    }
                });
                let key_col = text_w.min(28).max(text_w.min(16));
                for (row_idx, (index, item)) in menu
                    .iter()
                    .enumerate()
                    .skip(window)
                    .take(visible)
                    .enumerate()
                {
                    let hit_id = 3000 + index as u64;
                    let selected = index == self.selected;
                    let hovered = self.is_hovered(hit_id);
                    let row_bg = if selected || hovered {
                        render::CHIP_BG
                    } else {
                        render::SURFACE
                    };
                    let bg = Style::plain().with_bg(row_bg);
                    let mut line = Line::new();
                    line.push(
                        if selected { " › " } else { "   " },
                        if selected {
                            Style::brand().with_bg(row_bg).bold()
                        } else {
                            bg
                        },
                    );
                    let key_style = if selected {
                        Style::brand().with_bg(row_bg).bold()
                    } else if hovered || matches!(item.kind, MenuKind::Skill(_)) {
                        Style::brand().with_bg(row_bg)
                    } else {
                        Style::fg(render::FG).with_bg(row_bg)
                    };
                    line.push(clip(&item.key, key_col.saturating_sub(2)), key_style);
                    if line.width() < 3 + key_col {
                        line.pad_to(3 + key_col, bg);
                    } else {
                        line.push("  ", bg);
                    }
                    let info = if item.detail.is_empty() {
                        item.badge.clone()
                    } else {
                        format!("{} · {}", item.badge, item.detail)
                    };
                    let info_budget = text_w.saturating_sub(line.width() + 1);
                    if info_budget > 0 {
                        line.push(
                            clip(&info, info_budget),
                            if selected || hovered {
                                Style::fg(render::FG).with_bg(row_bg)
                            } else {
                                Style::dim().with_bg(row_bg)
                            },
                        );
                    }
                    line.pad_to(text_w, bg);
                    if let Some(thumb_row) = thumb {
                        line.push(" ", bg);
                        if row_idx == thumb_row {
                            line.push("┃", Style::brand().with_bg(row_bg));
                        } else {
                            line.push("│", Style::fg(render::LINE).with_bg(row_bg));
                        }
                    }
                    let y = picker_rect.y + row_idx as u16;
                    put_line(
                        &mut self.frame_out,
                        usize::from(picker_rect.x),
                        usize::from(y),
                        &line,
                        pw,
                    )?;
                    self.hits.push(
                        layout::Rect::new(picker_rect.x, y, picker_rect.w, 1),
                        hit_id,
                        input::HitTarget::PickerItem(index),
                    );
                }
            }
        }

        // Bottom context hints bar (y = rows - 1): real shortcuts only
        if frame.hints.h > 0 {
            let hint_w = usize::from(frame.hints.w);
            let mut hints = Line::new();
            hints.push(" ", Style::plain());
            if let Some((q, false)) = &self.pending_questions {
                let help = if q.is_summary() {
                    if hint_w >= 62 {
                        tr!(
                            "↑↓ строка   Enter править/подтвердить   Esc свернуть   Ctrl+C отмена",
                            "↑↓ row   Enter edit/confirm   Esc hide   Ctrl+C cancel"
                        )
                    } else {
                        tr!("↑↓  Enter  Esc  Ctrl+C", "↑↓  Enter  Esc  Ctrl+C")
                    }
                } else if q.selected_row(q.tab) == q.custom_index(q.tab) {
                    if hint_w >= 62 {
                        tr!(
                            "Введи ответ и Enter   Tab вкладка   Esc свернуть   Ctrl+C отмена",
                            "Type answer + Enter   Tab next   Esc hide   Ctrl+C cancel"
                        )
                    } else {
                        tr!("Введи + Enter  Esc  Ctrl+C", "Type + Enter  Esc  Ctrl+C")
                    }
                } else if hint_w >= 68 {
                    tr!(
                        "↑↓ выбрать   1–9 ответить   Tab вкладка   Esc свернуть   Ctrl+C отмена",
                        "↑↓ pick   1–9 answer   Tab next   Esc hide   Ctrl+C cancel"
                    )
                } else {
                    tr!("↑↓  Tab  Esc  Ctrl+C", "↑↓  Tab  Esc  Ctrl+C")
                };
                hints.push(clip(help, hint_w.saturating_sub(2)), Style::dim());
                put_line(
                    &mut self.frame_out,
                    usize::from(frame.hints.x),
                    usize::from(frame.hints.y),
                    &hints,
                    hint_w,
                )?;
            } else if self.picker.open {
                let help = if hint_w >= 44 {
                    tr!(
                        "↑↓ выбор   Enter открыть   Esc назад",
                        "↑↓ select   Enter open   Esc back"
                    )
                } else {
                    tr!("↑↓ выбор  ↵  Esc", "↑↓ pick  ↵  Esc")
                };
                hints.push(help, Style::dim());
                let page_hint = "PgUp / PgDn ";
                if hints.width() + page_hint.width() + 2 <= hint_w {
                    hints.pad_to(hint_w.saturating_sub(page_hint.width()), Style::plain());
                    hints.push(page_hint, Style::dim());
                }
                put_line(
                    &mut self.frame_out,
                    usize::from(frame.hints.x),
                    usize::from(frame.hints.y),
                    &hints,
                    hint_w,
                )?;
            } else {
                if streaming && self.escape.active(Instant::now()) {
                    hints.push(
                        tr!(
                            "Esc ещё раз — прервать ответ",
                            "Press Esc again to stop the reply"
                        ),
                        Style::fg(render::WARN),
                    );
                } else if streaming {
                    hints.extend(self.spinner_line(hint_w.saturating_sub(12)));
                } else if self.armed {
                    hints.push(
                        tr!(
                            "Нажми Ctrl-C ещё раз, чтобы выйти",
                            "Press Ctrl-C again to exit"
                        ),
                        Style::fg(render::WARN),
                    );
                } else if self.desktop_active {
                    hints.push(
                        tr!("F8 остановить управление окном", "F8 stop window control"),
                        Style::fg(render::WARN).bold(),
                    );
                } else {
                    let show_ctx_in_hints = frame.rail.is_none();
                    let ctx_reserve = if show_ctx_in_hints { 11 } else { 2 };
                    let hovered_id = self.hovered_id;
                    let hint_style = |id: u64| {
                        if hovered_id == Some(id) {
                            Style::brand().with_bg(render::CHIP_BG).bold()
                        } else {
                            Style::dim()
                        }
                    };
                    let cmd_label = tr!("/ Команды", "/ Commands");
                    let cmd_x = frame.hints.x + 1;
                    hints.push(cmd_label, hint_style(1030));
                    self.hits.push(
                        layout::Rect::new(cmd_x, frame.hints.y, cmd_label.width() as u16, 1),
                        1030,
                        input::HitTarget::CommandsButton,
                    );
                    let ov_label = if frame.rail.is_some() {
                        tr!("Alt+S Лента", "Alt+S Feed")
                    } else {
                        tr!("Alt+S Обзор", "Alt+S Overview")
                    };
                    if hints.width() + 3 + ov_label.width() + ctx_reserve <= hint_w {
                        hints.push("   ", Style::plain());
                        let ov_x = frame.hints.x + hints.width() as u16;
                        hints.push(ov_label, hint_style(1031));
                        self.hits.push(
                            layout::Rect::new(ov_x, frame.hints.y, ov_label.width() as u16, 1),
                            1031,
                            input::HitTarget::OverviewToggle,
                        );
                    }
                    let extra_items = [
                        (
                            tr!("Alt+D Подробности", "Alt+D Details"),
                            1032u64,
                            input::HitTarget::DetailsHint,
                        ),
                        (
                            tr!("Alt+A Доступ", "Alt+A Access"),
                            1033u64,
                            input::HitTarget::AccessButton,
                        ),
                    ];
                    for (extra, id, target) in extra_items {
                        if hints.width() + 3 + extra.width() + ctx_reserve <= hint_w {
                            hints.push("   ", Style::plain());
                            let ex_x = frame.hints.x + hints.width() as u16;
                            hints.push(extra, hint_style(id));
                            self.hits.push(
                                layout::Rect::new(ex_x, frame.hints.y, extra.width() as u16, 1),
                                id,
                                target,
                            );
                        }
                    }
                }
                // Only show ctx % in the bottom hints bar when the Overview rail is hidden
                // (avoids duplicating Context % right under the rail, matching overview.png).
                if frame.rail.is_none() {
                    let indicator = render::context_indicator(live_ctx_pct, live_ctx_over);
                    let ind_w = indicator.width();
                    if hints.width() + ind_w < hint_w {
                        let ind_start = hint_w.saturating_sub(ind_w);
                        hints.pad_to(ind_start, Style::plain());
                        if self.is_hovered(1034) {
                            for span in indicator.spans() {
                                hints.push(
                                    span.text.as_str(),
                                    Style::brand().with_bg(render::CHIP_BG).bold(),
                                );
                            }
                        } else {
                            hints.extend(indicator);
                        }
                        self.hits.push(
                            layout::Rect::new(
                                frame.hints.x + ind_start as u16,
                                frame.hints.y,
                                ind_w as u16,
                                1,
                            ),
                            1034,
                            input::HitTarget::ContextHint,
                        );
                    }
                }
                put_line(
                    &mut self.frame_out,
                    usize::from(frame.hints.x),
                    usize::from(frame.hints.y),
                    &hints,
                    hint_w,
                )?;
            }
        }

        // Always keep the terminal's hardware cursor hidden so only our single crisp `▏`
        // caret is shown (never a blinking white terminal cursor behind `/` or beside `▏`).
        queue!(self.frame_out, Hide, EndSynchronizedUpdate)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&self.frame_out)?;
        stdout.flush()?;
        self.background = self.frame_out.clone();
        Ok(())
    }

    fn header_at(
        &mut self,
        margin: usize,
        top_row: usize,
        content: usize,
        model: &str,
        directory: &Path,
        mark: bool,
    ) -> io::Result<()> {
        let path = render::tail(&crate::folders::display(directory), content);
        let hint = if self.desktop_active {
            tr!(
                "F8 · остановить управление окном",
                "F8 · stop window control"
            )
        } else {
            tr!(
                "/header — скрыть шапку · / команды · Ctrl+C выйти",
                "/header to hide · / commands · Ctrl+C to quit"
            )
        };
        let brand = self.brand_line();
        let model_line = self.model_line(model);
        if !mark {
            put_line(&mut self.frame_out, margin, top_row, &brand, content)?;
            put_line(
                &mut self.frame_out,
                margin,
                top_row + 1,
                &model_line,
                content,
            )?;
            put_line(
                &mut self.frame_out,
                margin,
                top_row + 2,
                &Line::of(path, Style::dim()),
                content,
            )?;
            put_line(
                &mut self.frame_out,
                margin,
                top_row + 3,
                &Line::of(hint, Style::dim()),
                content,
            )?;
            return Ok(());
        }
        let path_line = Line::of(
            render::tail(&path, content.saturating_sub(20)),
            Style::dim(),
        );
        let hint_line = Line::of(hint, Style::dim());
        let info = |row: usize| match row {
            2 => Some(&brand),
            3 => Some(&model_line),
            4 => Some(&path_line),
            6 => Some(&hint_line),
            _ => None,
        };
        let logos = self
            .appearance
            .as_ref()
            .map(|appearance| &appearance.layout().logo);
        let mark_lines = if let Some(rows) = logos.filter(|rows| !rows.is_empty()) {
            (0..8)
                .map(|index| Line::of(rows.get(index).map_or("", String::as_str), Style::brand()))
                .collect()
        } else {
            render::logo()
        };
        for (row, mark_line) in mark_lines.iter().enumerate() {
            put_line(&mut self.frame_out, margin, top_row + row, mark_line, 16)?;
            if let Some(line) = info(row) {
                put_line(
                    &mut self.frame_out,
                    margin + 18,
                    top_row + row,
                    line,
                    content.saturating_sub(18),
                )?;
            }
        }
        Ok(())
    }

    fn brand_line(&self) -> Line {
        let mut line = Line::new();
        line.push("Karry", Style::fg(render::FG).bold());
        line.push("Code", Style::fg(render::BRAND).bold());
        line.push(format!(" v{}", crate::RELEASE_VERSION), Style::dim());
        line
    }

    fn model_line(&self, model: &str) -> Line {
        let mut line = Line::new();
        line.push(model, Style::dim());
        if self.context_limit > 0 {
            line.push(
                format!(
                    " · ctx {} · in {} · out {}",
                    render::human(self.context_limit),
                    render::human(self.input_limit),
                    render::human(self.output_limit)
                ),
                Style::dim(),
            );
        }
        if !matches!(
            self.reasoning,
            super::Reasoning::Off | super::Reasoning::ProviderDefault
        ) {
            line.push(
                format!(" · r {}", self.reasoning.label()),
                Style::fg(render::BRAND),
            );
        }
        if self.diagnose {
            line.push(
                tr!(" · диагностика", " · diagnose"),
                Style::fg(render::BRAND),
            );
        }
        if self
            .turn
            .as_ref()
            .map_or(self.dialog_mode, |turn| turn.mode)
            == DialogMode::Chat
        {
            line.push(format!(" · {}", DialogMode::Chat.label()), Style::dim());
        }
        line
    }

    fn effective_context_base(&self) -> Option<u32> {
        match (self.input_estimate, self.actual_context_tokens) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn context_percent_for(&self, used: u32) -> u64 {
        if used == 0 {
            return 0;
        }
        (u64::from(used) * 100)
            .div_ceil(u64::from(self.input_limit.max(1)))
            .max(1)
    }

    fn input_percentage(&self) -> Option<u64> {
        self.effective_context_base()
            .map(|used| self.context_percent_for(used))
    }

    fn live_context_usage(&self, directory: &Path) -> (Option<u64>, Option<u32>, bool) {
        let Some(base) = self.effective_context_base() else {
            return (None, None, false);
        };
        let extra = self.draft.estimated_extra_tokens(directory);
        let used = base.saturating_add(extra);
        let pct = self.context_percent_for(used);
        (Some(pct), Some(used), used > self.input_limit)
    }

    #[cfg(test)]
    fn footer(&self, model: &str, width: usize, streaming: bool) -> Line {
        if self.armed && !streaming {
            return self.status_line(model, width);
        }
        let over_limit = self
            .input_estimate
            .is_some_and(|used| used > self.input_limit);
        let indicator = render::context_indicator(self.input_percentage(), over_limit);
        let indicator_start = width.saturating_sub(indicator.width());
        let left_width = indicator_start.saturating_sub(2);
        let mut line = if streaming {
            self.spinner_line(left_width)
        } else if self
            .appearance
            .as_ref()
            .is_some_and(|appearance| appearance.layout().compact_status)
        {
            Line::of(model, Style::dim()).truncate(left_width)
        } else {
            self.status_line(model, left_width)
        };
        line.pad_to(indicator_start, Style::plain());
        line.extend(indicator);
        line.truncate(width)
    }

    #[cfg(test)]
    fn status_line(&self, model: &str, width: usize) -> Line {
        let model = if width < 60 {
            model.rsplit(" / ").next().unwrap_or(model)
        } else {
            model
        };
        if self.armed {
            let mut line = Line::new();
            line.push("  ", Style::plain());
            line.push(
                tr!(
                    "Нажми Ctrl-C ещё раз, чтобы выйти",
                    "Press Ctrl-C again to exit"
                ),
                Style::dim(),
            );
            return line.truncate(width);
        }
        let mut segments: Vec<Line> = Vec::new();
        let mut head = Line::new();
        head.push("  ", Style::plain());
        head.push("● ", Style::brand());
        head.push(model, Style::fg(render::FG));
        segments.push(head);
        if !matches!(
            self.reasoning,
            super::Reasoning::Off | super::Reasoning::ProviderDefault
        ) {
            segments.push(Line::of(
                format!("r {}", self.reasoning.label()),
                Style::dim(),
            ));
        }
        if self.scroll > 0 {
            segments.push(Line::of(format!("↑{}", self.scroll), Style::dim()));
        }
        join_segments(&segments, width)
    }

    pub(super) fn reset_stream_escape(&mut self) {
        self.escape = EscapeGate::default();
    }

    fn spinner_line(&self, width: usize) -> Line {
        let frame = render::SPIN[(self.tick / 2) % render::SPIN.len()];
        let Some(turn) = &self.turn else {
            return Line::of(tr!("  Думаю…", "  Thinking…"), Style::brand());
        };
        let elapsed = render::dur(turn.started.elapsed().as_secs());
        let stage = if turn.writing {
            tr!("Пишу", "Writing")
        } else {
            tr!("Думаю", "Thinking")
        };
        if width < 58 {
            let mut line = Line::new();
            line.push("  ", Style::plain());
            line.push(frame, Style::brand());
            line.push(format!(" {stage}… {elapsed} · Esc ×2"), Style::dim());
            return line.truncate(width);
        }
        let mut line = Line::new();
        line.push("  ", Style::plain());
        line.push(frame, Style::brand());
        line.push(format!(" {stage}…"), Style::brand());
        line.push(
            trf!(
                " ({elapsed} · Esc ×2 — прервать)",
                " ({elapsed} · Esc twice to interrupt)"
            ),
            Style::dim(),
        );
        line
    }

    pub(super) fn status_panel(&mut self, model: &str, directory: &Path) -> Result<()> {
        let show_limit = |limit| {
            if limit == 0 {
                "—".into()
            } else {
                render::human(limit)
            }
        };
        let used = self
            .input_estimate
            .map_or("—".into(), |used| format!("~{used}"));
        let remaining = self.input_estimate.map_or("—".into(), |used| {
            format!("~{}", self.input_limit.saturating_sub(used))
        });
        let available = self.input_estimate.map_or("—".into(), |used| {
            format!(
                "~{}",
                super::available_output(
                    self.context_limit,
                    self.input_limit,
                    self.output_limit,
                    used
                )
            )
        });
        let mode = if self.planning {
            tr!("планирование", "plan")
        } else if self.diagnose {
            tr!("диагностика", "diagnose")
        } else {
            tr!("кодинг", "code")
        };
        let rows = [
            (tr!("модель", "model"), model.to_owned()),
            (tr!("окно", "window"), show_limit(self.context_limit)),
            (
                tr!("лимит входа", "input limit"),
                show_limit(self.input_limit),
            ),
            (
                tr!("лимит выхода", "output limit"),
                show_limit(self.output_limit),
            ),
            (tr!("занято (оценка)", "used (estimate)"), used),
            (tr!("осталось", "remaining"), remaining),
            (tr!("доступный выход", "available output"), available),
            (
                tr!("reasoning", "reasoning"),
                if self.reasoning == super::Reasoning::Off {
                    tr!("выкл", "off").to_owned()
                } else {
                    self.reasoning.label().to_owned()
                },
            ),
            (
                tr!("токены", "tokens"),
                format!(
                    "↑ ~{}  ↓ ~{}",
                    render::human(self.stats.tin),
                    render::human(self.stats.tout)
                ),
            ),
            (
                tr!("скорость", "speed"),
                self.stats
                    .last
                    .as_ref()
                    .map_or("—".into(), |reply| format!("{:.0} tok/s", reply.speed)),
            ),
            (
                tr!("последний", "last"),
                self.stats
                    .last
                    .as_ref()
                    .map_or("—".into(), |reply| format!("{:.1}s", reply.duration)),
            ),
            (
                tr!("сеанс", "session"),
                trf!("{} запросов", "{} turns", self.stats.turns),
            ),
            (tr!("режим", "mode"), mode.to_owned()),
            (
                tr!("диалог", "conversation"),
                self.turn
                    .as_ref()
                    .map_or(self.dialog_mode, |turn| turn.mode)
                    .label()
                    .into(),
            ),
            (tr!("проект", "project"), crate::folders::display(directory)),
        ];
        let mut body = Vec::new();
        for (key, value) in rows {
            let mut line = Line::new();
            line.push(format!("{key:<16} "), Style::dim());
            line.push(value, Style::fg(render::FG));
            body.push(line);
        }
        self.overlay(tr!("Состояние сеанса", "Session status"), body)
    }

    fn overlay(&mut self, title: &str, body: Vec<Line>) -> Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        let mut scroll = 0usize;
        let mut click = PanelClick::default();
        loop {
            let panel = self.draw_panel(
                title,
                tr!("Esc / Enter — закрыть", "Esc / Enter — close"),
                &body,
                scroll,
                None,
            )?;
            scroll = scroll.min(body.len().saturating_sub(panel.visible));
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => return Ok(()),
                        KeyCode::Up => scroll = scroll.saturating_sub(1),
                        KeyCode::Down => scroll = scroll.saturating_add(1),
                        KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                        KeyCode::PageDown => scroll = scroll.saturating_add(10),
                        KeyCode::Home => scroll = 0,
                        KeyCode::End => scroll = body.len(),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => scroll = scroll.saturating_sub(3),
                    MouseEventKind::ScrollDown => scroll = scroll.saturating_add(3),
                    MouseEventKind::Down(MouseButton::Left) => {
                        let _ = click.down(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if matches!(
                            click.up(&panel, mouse.column, mouse.row),
                            Some(PanelTarget::Close | PanelTarget::Outside)
                        ) {
                            return Ok(());
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }
}

/// Geometry of a bottom-docked inline panel (replaces the composer in the left column).
pub(super) struct Panel {
    pub(super) visible: usize,
    pub(super) left: usize,
    pub(super) body_top: usize,
    pub(super) width: usize,
    pub(super) scroll: usize,
    pub(super) close_rect: layout::Rect,
    pub(super) box_rect: layout::Rect,
}

impl Panel {
    pub(super) fn hit(&self, column: u16, row: u16) -> Option<usize> {
        let column = usize::from(column).checked_sub(self.left)?;
        let row = usize::from(row).checked_sub(self.body_top)?;
        (column > 0 && column < self.width.saturating_sub(1) && row < self.visible)
            .then_some(self.scroll + row)
    }

    pub(super) fn classify(&self, column: u16, row: u16) -> PanelTarget {
        if self.close_rect.contains(column, row) {
            PanelTarget::Close
        } else if let Some(idx) = self.hit(column, row) {
            PanelTarget::Row(idx)
        } else if !self.box_rect.contains(column, row) {
            PanelTarget::Outside
        } else {
            PanelTarget::Frame
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelTarget {
    Row(usize),
    Close,
    Outside,
    Frame,
}

/// Reliable press-release click tracker for inline panels (tolerates 0–1 cell Windows Terminal jitter).
#[derive(Default)]
pub(super) struct PanelClick {
    epoch: u64,
    active: Option<(u64, PanelTarget, (u16, u16))>,
}

impl PanelClick {
    pub(super) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active = None;
    }

    pub(super) fn down(&mut self, panel: &Panel, col: u16, row: u16) -> PanelTarget {
        let target = panel.classify(col, row);
        self.active = (target != PanelTarget::Frame).then_some((self.epoch, target, (col, row)));
        target
    }

    pub(super) fn drag(&mut self, panel: &Panel, col: u16, row: u16) {
        if let Some((_, target, origin)) = self.active {
            let still = panel.classify(col, row) == target;
            if !still || row != origin.1 || col.abs_diff(origin.0) > 1 {
                self.active = None;
            }
        }
    }

    pub(super) fn up(&mut self, panel: &Panel, col: u16, row: u16) -> Option<PanelTarget> {
        let (e, target, _) = self.active.take()?;
        (e == self.epoch && panel.classify(col, row) == target).then_some(target)
    }
}

struct PanelFrame {
    size: (u16, u16),
    left: usize,
    top: usize,
    width: usize,
    rows: Vec<Line>,
    cursor: Option<(usize, usize)>,
}

impl Screen {
    pub(super) fn panel_inner_width(&self) -> Result<usize> {
        let (tw, th) = terminal::size()?;
        let overview = !self.background.is_empty() && self.overview_wanted;
        let ed = layout::compute_panel_box(tw, th, overview, 10).editor;
        Ok(usize::from(ed.w).max(12).saturating_sub(4).max(4))
    }

    pub(super) fn panel_visible_cap(&self) -> Result<usize> {
        let (tw, th) = terminal::size()?;
        let overview = !self.background.is_empty() && self.overview_wanted;
        let compact = th < 19;
        let max_h = usize::from(th).saturating_sub(3) as u16;
        let ed = layout::compute_panel_box(tw, th, overview, max_h.max(7)).editor;
        let gap_row = usize::from(!compact && ed.h >= 7);
        Ok(usize::from(ed.h).saturating_sub(4 + gap_row).max(2))
    }

    fn draw_panel(
        &mut self,
        title: &str,
        footer: &str,
        body: &[Line],
        scroll: usize,
        cursor: Option<(usize, usize)>,
    ) -> Result<Panel> {
        // Panels wait for keys; reaching one headless means a prompt was missed.
        anyhow::ensure!(
            self.headless.is_none(),
            "{}",
            tr!(
                "Это действие требует интерактивного терминала.",
                "This action needs an interactive terminal."
            )
        );
        let (terminal_width, terminal_height) = terminal::size()?;
        let height = usize::from(terminal_height);
        // Bottom-docked inline panel inside the left column (never overlaps Overview rail),
        // matching access.png & KarryCode-Full-Preview.py:639-770.
        let compact = terminal_height < 19;
        let has_footer = !footer.trim().is_empty();
        let footer_rows = usize::from(has_footer);
        let gap_needed = usize::from(!compact);
        let wanted_h =
            (body.len() + 3 + gap_needed + footer_rows).min(height.saturating_sub(3)) as u16;
        let box_layout = if self.background.is_empty() {
            // During first-run onboarding (before chat draws), center cleanly in left column.
            layout::compute_panel_box(terminal_width, terminal_height, false, wanted_h.max(7))
        } else {
            layout::compute_panel_box(
                terminal_width,
                terminal_height,
                self.overview_wanted,
                wanted_h.max(7),
            )
        };
        let ed = box_layout.editor;
        let panel_width = usize::from(ed.w).max(12);
        let panel_height = usize::from(ed.h).max(5);
        let left = usize::from(ed.x);
        let top = usize::from(ed.y);
        let inner = panel_width.saturating_sub(4).max(4);
        let gap_row = usize::from(!compact && panel_height >= 7);
        let visible = panel_height
            .saturating_sub(2 + 1 + gap_row + footer_rows)
            .max(1);
        let scroll = scroll.min(body.len().saturating_sub(visible));
        let body_top = top + 2 + gap_row;

        // Always use the calm neutral border (#71869F), never an orange box border.
        let border = Style::fg(render::LINE);
        let frame = self
            .appearance
            .as_ref()
            .map_or(super::appearance::Border::default(), |appearance| {
                appearance.layout().border
            })
            .frame();

        let mut rows = Vec::with_capacity(panel_height);
        // Top border: clean ╭───...───╮
        let mut top_border = Line::of(frame.tl, border);
        top_border.push(frame.line.repeat(panel_width.saturating_sub(2)), border);
        top_border.push(frame.tr, border);
        rows.push(top_border);

        // Title row inside box: bold title left + clickable × right
        let title_style = if self.approval_card {
            Style::fg(render::WARN).bold()
        } else {
            Style::fg(render::FG).bold()
        };
        let mut title_row = Line::of(frame.side, border);
        title_row.push("  ", Style::plain());
        let close_w = 3usize; // " × "
        let title_budget = panel_width.saturating_sub(6 + close_w).max(4);
        title_row.push(clip(title, title_budget), title_style);
        let close_start = panel_width.saturating_sub(2 + close_w);
        if title_row.width() > close_start {
            title_row = title_row.truncate(close_start);
        }
        title_row.pad_to(close_start, Style::plain());
        let close_x = left + title_row.width();
        title_row.push(
            " × ",
            if self.panel_hover == Some(PanelTarget::Close) {
                Style::fg(render::BG).with_bg(render::BRAND).bold()
            } else {
                Style::dim()
            },
        );
        title_row.push(" ", Style::plain());
        title_row.push(frame.side, border);
        rows.push(title_row);

        if gap_row > 0 {
            let mut gap = Line::of(frame.side, border);
            gap.push(" ".repeat(panel_width.saturating_sub(2)), Style::plain());
            gap.push(frame.side, border);
            rows.push(gap);
        }

        // Body rows on clean canvas BG (preserving CHIP_BG on selected rows, SURFACE on hover)
        for row in 0..visible {
            let mut line = Line::of(frame.side, border);
            line.push(" ", Style::plain());
            if let Some(source) = body.get(scroll + row) {
                let row_fill_bg = source
                    .spans()
                    .first()
                    .and_then(|s| s.style.bg)
                    .filter(|bg| *bg == render::CHIP_BG);
                let row_hovered = row_fill_bg.is_none()
                    && self.panel_hover == Some(PanelTarget::Row(scroll + row));
                let fill_style = match row_fill_bg {
                    Some(bg) => Style::plain().with_bg(bg),
                    None if row_hovered => Style::plain().with_bg(render::SURFACE),
                    None => Style::plain(),
                };
                let clipped = if source.width() > inner && inner > 1 {
                    let mut c = source.truncate(inner - 1);
                    c.push("…", Style::dim());
                    c
                } else {
                    source.clone()
                };
                if row_hovered {
                    for span in clipped.spans() {
                        let st = if span.style.bg.is_none() {
                            span.style.with_bg(render::SURFACE)
                        } else {
                            span.style
                        };
                        line.push(span.text.as_str(), st);
                    }
                } else {
                    line.extend(clipped);
                }
                line.pad_to(panel_width.saturating_sub(2), fill_style);
            } else {
                line.pad_to(panel_width.saturating_sub(2), Style::plain());
            }
            line.push(" ", Style::plain());
            line.push(frame.side, border);
            rows.push(line);
        }

        // Optional hint row inside the bottom of the panel
        if has_footer {
            let mut hint_row = Line::of(frame.side, border);
            hint_row.push("  ", Style::plain());
            hint_row.push(clip(footer.trim(), inner.saturating_sub(1)), Style::dim());
            hint_row.pad_to(panel_width.saturating_sub(1), Style::plain());
            hint_row.push(frame.side, border);
            rows.push(hint_row);
        }

        // Bottom border: clean ╰───...───╯
        let mut bot_border = Line::of(frame.bl, border);
        bot_border.push(frame.line.repeat(panel_width.saturating_sub(2)), border);
        bot_border.push(frame.br, border);
        rows.push(bot_border);

        let cursor = cursor.and_then(|(row, column)| {
            let row = row.checked_sub(scroll)?;
            (row < visible).then_some((
                left + 2 + column.min(inner.saturating_sub(1)),
                body_top + row,
            ))
        });
        let size = (terminal_width, terminal_height);
        let previous = self.panel_frame.as_ref().filter(|previous| {
            previous.size == size
                && previous.left == left
                && previous.top == top
                && previous.width == panel_width
                && previous.rows.len() == rows.len()
        });
        let changed = |row: usize| previous.is_none_or(|frame| frame.rows[row] != rows[row]);
        if (0..rows.len()).any(changed) || previous.is_none_or(|frame| frame.cursor != cursor) {
            let mut out = io::BufWriter::new(io::stdout().lock());
            queue!(out, BeginSynchronizedUpdate)?;
            if previous.is_none() {
                if self.background.is_empty()
                    || self
                        .panel_frame
                        .as_ref()
                        .is_some_and(|frame| frame.size != size)
                {
                    fill_canvas(
                        &mut out,
                        usize::from(terminal_width),
                        usize::from(terminal_height),
                    )?;
                } else {
                    out.write_all(&self.background)?;
                    queue!(out, BeginSynchronizedUpdate)?;
                    // Clear the entire old composer zone in the left column so zero scraps
                    // of the composer bleed around the bottom-docked inline panel.
                    let clear_w = usize::from(box_layout.tabs.w);
                    let clear_top = top.min(usize::from(self.layout.editor.y));
                    let clear_bottom = usize::from(box_layout.hints.y);
                    let blank = Line::of(" ".repeat(clear_w), Style::plain());
                    for y in clear_top..clear_bottom {
                        put_line(&mut out, 0, y, &blank, clear_w)?;
                    }
                }
            }
            for (row, line) in rows.iter().enumerate().filter(|(row, _)| changed(*row)) {
                put_line(&mut out, left, top + row, line, panel_width)?;
            }
            if let Some((x, y)) = cursor {
                queue!(out, MoveTo(x as u16, y as u16), Show)?;
            } else {
                queue!(out, Hide)?;
            }
            queue!(out, EndSynchronizedUpdate)?;
            out.flush()?;
            self.panel_frame = Some(PanelFrame {
                size,
                left,
                top,
                width: panel_width,
                rows,
                cursor,
            });
        }
        Ok(Panel {
            visible,
            left,
            body_top,
            width: panel_width,
            scroll,
            close_rect: layout::Rect::new(close_x as u16, (top + 1) as u16, close_w as u16, 1),
            box_rect: ed,
        })
    }

    pub(super) fn drain_pending_stop(&mut self) -> Result<bool> {
        if self.headless.is_some() {
            return Ok(false);
        }
        let release = cfg!(windows);
        #[cfg(unix)]
        let release = release || self.enhanced_keys;
        while event::poll(Duration::ZERO)? {
            let ev = event::read()?;
            if let Event::Key(key) = ev {
                if key.kind == KeyEventKind::Release {
                    if key.code == KeyCode::Esc {
                        self.escape.held = false;
                    }
                    continue;
                }
                let key = normalize_key(key);
                if key.code == KeyCode::Esc && self.escape.press(Instant::now(), release) {
                    return Ok(true);
                }
                if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Yes/no panel for destructive or privileged actions outside a turn.
    pub fn confirm(&mut self, title: &str, body: &str) -> Result<bool> {
        self.review_card_with_default(title, body, false, true)
    }

    pub(super) fn confirm_in_turn(&mut self, title: &str, body: &str) -> Result<ReviewOutcome> {
        self.review_in_turn(title, body)
    }
}

impl Screen {
    /// A transient panel for a bounded provider or MCP request.
    pub fn busy(&mut self, text: &str) -> Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        self.draw_panel(text, "", &[Line::new()], 0, None)?;
        Ok(())
    }
}

pub enum McpAction {
    Close,
    Restart,
    Approve(usize),
    Import(Vec<usize>),
}

impl Screen {
    /// Scrollable preview used by `/init`: Enter accepts, Esc declines.
    pub fn stage_input(&mut self, input: String) {
        self.queued = Some(Draft::from_text(&input));
        self.submit_queued = true;
    }

    pub fn ask_text(&mut self, title: &str, secret: bool) -> Result<Option<String>> {
        if let Some(headless) = &self.headless {
            headless.declined(title);
            return Ok(None);
        }
        let mut editor = Editor::new();
        let mut click = PanelClick::default();
        loop {
            let inner_w = self.panel_inner_width()?;
            let (mut shown, caret) = editor.view(inner_w.max(1));
            if secret {
                shown = "•".repeat(shown.width());
            }
            let mut line = Line::new();
            let text_style = if editor.is_all_selected() {
                Style::fg(render::BG).with_bg(render::BRAND)
            } else {
                Style::fg(render::FG)
            };
            line.push(shown, text_style);
            let panel = self.draw_panel(
                title,
                tr!("Enter — принять · Esc — назад", "Enter accept · Esc back"),
                &[line],
                0,
                (!editor.is_all_selected()).then_some((0, caret)),
            )?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc => {
                            if editor.is_all_selected() {
                                editor.clear_selection();
                            } else {
                                return Ok(None);
                            }
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if editor.is_all_selected() && !secret {
                                let _ = selection::copy(&editor.text());
                                editor.clear_selection();
                            } else {
                                return Ok(None);
                            }
                        }
                        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => {
                            if editor.is_all_selected() && !secret {
                                let _ = selection::copy(&editor.text());
                                editor.clear();
                            }
                        }
                        KeyCode::Enter if !editor.text().trim().is_empty() => {
                            return Ok(Some(editor.text()));
                        }
                        KeyCode::Left => editor.left(),
                        KeyCode::Right => editor.right(),
                        KeyCode::Home => editor.home(),
                        KeyCode::End => editor.end(),
                        KeyCode::Backspace => editor.backspace(),
                        KeyCode::Delete => editor.delete(),
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                            editor.select_all();
                        }
                        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                            editor.end();
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            editor.kill_to_start();
                        }
                        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                            editor.kill_to_end();
                        }
                        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                            editor.kill_word();
                        }
                        KeyCode::Char(c)
                            if text_key(key) && !c.is_control() && editor.buffer.len() < 2048 =>
                        {
                            editor.insert([c]);
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let _ = click.down(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if matches!(
                            click.up(&panel, mouse.column, mouse.row),
                            Some(PanelTarget::Close)
                        ) {
                            return Ok(None);
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                Event::Paste(text) => {
                    let room = 2048usize.saturating_sub(editor.buffer.len());
                    editor.insert(text.chars().filter(|c| !c.is_control()).take(room));
                }
                _ => {}
            }
        }
    }

    pub fn choose(&mut self, title: &str, options: &[String]) -> Result<Option<usize>> {
        if let Some(headless) = &self.headless {
            headless.declined(title);
            return Ok(None);
        }
        if options.is_empty() {
            return Ok(None);
        }
        let mut selected = options
            .iter()
            .position(|option| option.starts_with('●'))
            .unwrap_or(0);
        let mut click = PanelClick::default();
        loop {
            let lines: Vec<_> = options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    let mut row = Line::new();
                    if index == selected {
                        row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                        row.push(option, Style::brand().with_bg(render::CHIP_BG).bold());
                    } else {
                        row.push("   ", Style::plain());
                        row.push(option, Style::fg(render::FG));
                    }
                    row
                })
                .collect();
            let visible = self.panel_visible_cap()?;
            let scroll = selected.saturating_add(1).saturating_sub(visible);
            let panel = self.draw_panel(
                title,
                tr!(
                    "↑↓ — выбор · Enter — открыть · Esc — назад",
                    "↑↓ select · Enter open · Esc back"
                ),
                &lines,
                scroll,
                None,
            )?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Up => {
                            selected = (selected + options.len() - 1) % options.len();
                        }
                        KeyCode::Down => selected = (selected + 1) % options.len(),
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = options.len() - 1,
                        KeyCode::PageUp => selected = selected.saturating_sub(panel.visible.max(1)),
                        KeyCode::PageDown => {
                            selected = (selected + panel.visible.max(1)).min(options.len() - 1)
                        }
                        KeyCode::Char(c @ '1'..='9') => {
                            let idx = (c as u8 - b'1') as usize;
                            if idx < options.len() {
                                return Ok(Some(idx));
                            }
                        }
                        KeyCode::Enter => return Ok(Some(selected)),
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(None);
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => selected = selected.saturating_sub(1),
                    MouseEventKind::ScrollDown => selected = (selected + 1).min(options.len() - 1),
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && row < options.len()
                        {
                            selected = row;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(row)) if row < options.len() => {
                                return Ok(Some(row));
                            }
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(None),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    pub fn tool_background(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
    ) -> Result<()> {
        if let Some(headless) = &mut self.headless {
            headless.progress(history);
            return Ok(());
        }
        self.draw(history, None, model, directory)
    }

    /// Waits for a scoped isolation probe without covering the screen with a modal.
    /// Shows a single status line above the composer after 300 ms while keeping typing,
    /// pasting, scrolling, F6 permissions, and Esc cancellation active.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn wait_for_probe<T: Send + 'static>(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        label: &str,
        probe: &mut super::events::Probe,
        cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        receiver: std::sync::mpsc::Receiver<(super::events::OpKey, T)>,
    ) -> Result<Option<T>> {
        if self.headless.is_some() {
            return match receiver.recv() {
                Ok((key, value)) => Ok(probe.accept(key).then_some(value)),
                Err(_) => Ok(None),
            };
        }
        let started = Instant::now();
        let mut shown = false;
        let status_text = trf!(
            "{} · F6 — разрешения · Esc — отменить",
            "{} · F6 permissions · Esc to cancel",
            label
        );
        loop {
            match receiver.try_recv() {
                Ok((key, value)) => {
                    self.probe_status = None;
                    if shown {
                        self.draw(history, None, model, directory)?;
                    }
                    return Ok(probe.accept(key).then_some(value));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.probe_status = None;
                    if shown {
                        self.draw(history, None, model, directory)?;
                    }
                    return Ok(None);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }

            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            if !shown && probe.visible(elapsed_ms) {
                shown = true;
                self.probe_status = Some(status_text.clone());
                self.draw(history, None, model, directory)?;
            }

            if !event::poll(Duration::from_millis(40))? {
                continue;
            }
            let ev = event::read()?;
            if ignored_event(&ev) {
                continue;
            }
            let mut redraw = false;
            match ev {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc => {
                            probe.cancel();
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            self.probe_status = None;
                            self.draw(history, None, model, directory)?;
                            return Ok(None);
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if !self.copy_selection() {
                                probe.cancel();
                                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                                self.probe_status = None;
                                self.draw(history, None, model, directory)?;
                                return Ok(None);
                            }
                            redraw = true;
                        }
                        KeyCode::F(4) => {
                            self.toggle_overview(model, directory)?;
                            redraw = true;
                        }
                        KeyCode::Char('s' | 'S' | 'ы' | 'Ы')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.toggle_overview(model, directory)?;
                            redraw = true;
                        }
                        KeyCode::F(6) => {
                            self.access_menu()?;
                            redraw = true;
                        }
                        KeyCode::Char('a' | 'A' | 'ф' | 'Ф')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.access_menu()?;
                            redraw = true;
                        }
                        KeyCode::F(2) => {
                            self.selection = None;
                            self.toggle_latest_details();
                            redraw = true;
                        }
                        KeyCode::Char('d' | 'D' | 'в' | 'В')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_details();
                            redraw = true;
                        }
                        KeyCode::F(3) => {
                            self.selection = None;
                            self.toggle_latest_tools();
                            redraw = true;
                        }
                        KeyCode::Char('e' | 'E' | 'у' | 'У')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_tools();
                            redraw = true;
                        }
                        KeyCode::Char('r' | 'R' | 'к' | 'К')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_reasoning();
                            redraw = true;
                        }
                        _ if newline_key(key) => {
                            self.draft.insert("\n");
                            redraw = true;
                        }
                        #[cfg(windows)]
                        KeyCode::F(7) => {
                            self.paste_clipboard();
                            redraw = true;
                        }
                        #[cfg(windows)]
                        _ if is_composer_paste_key(key) => {
                            self.paste_clipboard();
                            redraw = true;
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll = self.scroll.saturating_add(5);
                            redraw = true;
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll = self.scroll.saturating_sub(5);
                            redraw = true;
                        }
                        KeyCode::PageUp => {
                            self.scroll = self.scroll.saturating_add(10);
                            redraw = true;
                        }
                        KeyCode::PageDown => {
                            self.scroll = self.scroll.saturating_sub(10);
                            redraw = true;
                        }
                        KeyCode::Left => {
                            self.draft.left();
                            redraw = true;
                        }
                        KeyCode::Right => {
                            self.draft.right();
                            redraw = true;
                        }
                        KeyCode::Home => {
                            self.draft.home();
                            redraw = true;
                        }
                        KeyCode::End => {
                            self.draft.end();
                            redraw = true;
                        }
                        KeyCode::Backspace => {
                            self.draft.backspace();
                            redraw = true;
                        }
                        KeyCode::Delete => {
                            self.draft.delete();
                            redraw = true;
                        }
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.select_all();
                            redraw = true;
                        }
                        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.end();
                            redraw = true;
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_start();
                            redraw = true;
                        }
                        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_end();
                            redraw = true;
                        }
                        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_word();
                            redraw = true;
                        }
                        KeyCode::Char(ch) if text_key(key) && !ch.is_control() => {
                            let mut buf = [0u8; 4];
                            self.draft.insert(ch.encode_utf8(&mut buf));
                            redraw = true;
                        }
                        _ => {}
                    }
                }
                Event::Paste(text) => {
                    self.selection = None;
                    self.handle_composer_paste(&text);
                    redraw = true;
                }
                Event::Mouse(mouse) => {
                    if matches!(mouse.kind, MouseEventKind::Moved) {
                        if self.update_hover(mouse.column, mouse.row) {
                            redraw = true;
                        }
                    } else {
                        let _ = self.chat_mouse(mouse, 0);
                        redraw = true;
                    }
                }
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    self.selection = None;
                    redraw = true;
                }
                _ => {}
            }
            if redraw {
                self.draw(history, None, model, directory)?;
            }
        }
    }

    pub(super) fn apply_command_event(
        &mut self,
        key: super::events::OpKey,
        event: super::events::CommandEvent,
    ) {
        match event {
            super::events::CommandEvent::Started(cmd) => {
                self.commands
                    .insert(key, details::CommandStream::started(cmd));
                self.details.started(key);
            }
            other => {
                if let Some(stream) = self.commands.get_mut(&key) {
                    stream.apply(other);
                }
            }
        }
        self.commands_version = self.commands_version.wrapping_add(1);
    }

    pub(super) fn wait_for_command<T>(
        &mut self,
        context: (&[Message], &str, &Path),
        op_key: super::events::OpKey,
        cancel: &std::sync::atomic::AtomicBool,
        rx: std::sync::mpsc::Receiver<(super::events::OpKey, super::events::CommandEvent)>,
        worker: std::thread::ScopedJoinHandle<'_, T>,
    ) -> Result<T> {
        let (history, model, directory) = context;
        let mut cancelling = false;
        if self.headless.is_some() {
            while !worker.is_finished() {
                while let Ok((key, ev)) = rx.try_recv() {
                    if key == op_key {
                        self.apply_command_event(key, ev);
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            while let Ok((key, ev)) = rx.try_recv() {
                if key == op_key {
                    self.apply_command_event(key, ev);
                }
            }
            return worker.join().map_err(|_| {
                anyhow::anyhow!(tr!("Инструмент остановился", "Tool worker stopped"))
            });
        }

        let mut redraw = true;
        let mut last_draw = Instant::now()
            .checked_sub(Duration::from_millis(100))
            .unwrap_or_else(Instant::now);
        loop {
            let mut drained = 0usize;
            while drained < super::runtime::EVENT_BATCH_LIMIT {
                match rx.try_recv() {
                    Ok((key, ev)) => {
                        drained += 1;
                        if key == op_key {
                            self.apply_command_event(key, ev);
                            redraw = true;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty)
                    | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
            let hit_limit = drained == super::runtime::EVENT_BATCH_LIMIT;
            if worker.is_finished() && !hit_limit {
                break;
            }
            if redraw && (!hit_limit || last_draw.elapsed() >= Duration::from_millis(33)) {
                self.draw(history, None, model, directory)?;
                last_draw = Instant::now();
                redraw = false;
            }
            let wait = if hit_limit {
                Duration::ZERO
            } else {
                Duration::from_millis(16)
            };
            if !event::poll(wait)? {
                continue;
            }
            let ev = event::read()?;
            if ignored_event(&ev) {
                continue;
            }
            match ev {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc => {
                            if self.history_focus.take().is_some() {
                                redraw = true;
                                continue;
                            }
                            if !cancelling {
                                cancelling = true;
                                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                                self.notice(tr!("Останавливаю команду…", "Stopping command…"));
                                redraw = true;
                            }
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if !self.copy_selection() && !cancelling {
                                cancelling = true;
                                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                                self.notice(tr!("Останавливаю команду…", "Stopping command…"));
                            }
                            redraw = true;
                        }
                        KeyCode::F(4) => {
                            self.toggle_overview(model, directory)?;
                            redraw = true;
                        }
                        KeyCode::Char('s' | 'S' | 'ы' | 'Ы')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.toggle_overview(model, directory)?;
                            redraw = true;
                        }
                        KeyCode::F(6) => {
                            self.access_menu()?;
                            redraw = true;
                        }
                        KeyCode::Char('a' | 'A' | 'ф' | 'Ф')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.access_menu()?;
                            redraw = true;
                        }
                        KeyCode::F(2) => {
                            self.selection = None;
                            self.toggle_latest_details();
                            redraw = true;
                        }
                        KeyCode::Char('d' | 'D' | 'в' | 'В')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_details();
                            redraw = true;
                        }
                        KeyCode::F(3) => {
                            self.selection = None;
                            self.toggle_latest_tools();
                            redraw = true;
                        }
                        KeyCode::Char('e' | 'E' | 'у' | 'У')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_tools();
                            redraw = true;
                        }
                        KeyCode::Char('r' | 'R' | 'к' | 'К')
                            if key.modifiers == KeyModifiers::ALT =>
                        {
                            self.selection = None;
                            self.toggle_latest_reasoning();
                            redraw = true;
                        }
                        KeyCode::Tab => {
                            self.cycle_history_focus(false);
                            redraw = true;
                        }
                        KeyCode::BackTab => {
                            self.cycle_history_focus(true);
                            redraw = true;
                        }
                        KeyCode::Enter if self.history_focus.is_some() => {
                            if let Some(target) = self.history_focus.clone() {
                                self.apply_history_target(target);
                            }
                            redraw = true;
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(5);
                            redraw = true;
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(5);
                            redraw = true;
                        }
                        KeyCode::PageUp => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_add(10);
                            redraw = true;
                        }
                        KeyCode::PageDown => {
                            self.scroll_anchor = None;
                            self.scroll = self.scroll.saturating_sub(10);
                            redraw = true;
                        }
                        _ if newline_key(key) => {
                            self.draft.insert("\n");
                            redraw = true;
                        }
                        #[cfg(windows)]
                        KeyCode::F(7) => {
                            self.paste_clipboard();
                            redraw = true;
                        }
                        #[cfg(windows)]
                        _ if is_composer_paste_key(key) => {
                            self.paste_clipboard();
                            redraw = true;
                        }
                        KeyCode::Left => {
                            self.draft.left();
                            redraw = true;
                        }
                        KeyCode::Right => {
                            self.draft.right();
                            redraw = true;
                        }
                        KeyCode::Home => {
                            self.draft.home();
                            redraw = true;
                        }
                        KeyCode::End => {
                            self.draft.end();
                            redraw = true;
                        }
                        KeyCode::Backspace => {
                            self.draft.backspace();
                            redraw = true;
                        }
                        KeyCode::Delete => {
                            self.draft.delete();
                            redraw = true;
                        }
                        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.select_all();
                            redraw = true;
                        }
                        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.end();
                            redraw = true;
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_start();
                            redraw = true;
                        }
                        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_to_end();
                            redraw = true;
                        }
                        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                            self.draft.kill_word();
                            redraw = true;
                        }
                        KeyCode::Char(ch) if text_key(key) && !ch.is_control() => {
                            let mut buf = [0u8; 4];
                            self.draft.insert(ch.encode_utf8(&mut buf));
                            redraw = true;
                        }
                        _ => {}
                    }
                }
                Event::Paste(text) => {
                    self.selection = None;
                    self.handle_composer_paste(&text);
                    redraw = true;
                }
                Event::Mouse(mouse) => {
                    if matches!(mouse.kind, MouseEventKind::Moved) {
                        if self.update_hover(mouse.column, mouse.row) {
                            redraw = true;
                        }
                    } else {
                        if let Some(target) = self.chat_mouse(mouse, 0) {
                            let _ = self.handle_hit(target, directory, model)?;
                        }
                        redraw = true;
                    }
                }
                Event::Resize(_, _) => {
                    self.hits.invalidate();
                    self.selection = None;
                    redraw = true;
                }
                _ => {}
            }
        }
        while let Ok((key, ev)) = rx.try_recv() {
            if key == op_key {
                self.apply_command_event(key, ev);
            }
        }
        if cancelling {
            self.notice.clear();
        }
        self.draw(history, None, model, directory)?;
        worker
            .join()
            .map_err(|_| anyhow::anyhow!(tr!("Инструмент остановился", "Tool worker stopped")))
    }

    pub fn wait_for_tool<T>(
        &mut self,
        label: &str,
        cancel: &std::sync::atomic::AtomicBool,
        worker: std::thread::ScopedJoinHandle<'_, T>,
    ) -> Result<T> {
        let message = trf!(
            "{} · F6 — разрешения · Esc — остановить",
            "{} · F6 permissions · Esc to stop",
            label
        );
        self.busy(&message)?;
        while !worker.is_finished() {
            if self.poll_tool_stop(&message)? {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        worker
            .join()
            .map_err(|_| anyhow::anyhow!(tr!("Инструмент остановился", "Tool worker stopped")))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn wait_for_compaction<T: Send>(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        banner: CompactionBanner,
        cancel: &std::sync::atomic::AtomicBool,
        progress_rx: std::sync::mpsc::Receiver<super::compact::CompactEvent>,
        delta_rx: std::sync::mpsc::Receiver<super::provider::Delta>,
        worker: std::thread::ScopedJoinHandle<'_, T>,
    ) -> Result<T> {
        if self.headless.is_some() {
            return worker.join().map_err(|_| {
                anyhow::anyhow!(tr!("Сжатие остановилось", "Compaction worker stopped"))
            });
        }
        self.compaction = Some(banner);
        self.draw(history, None, model, directory)?;
        let mut last_draw = Instant::now();
        while !worker.is_finished() {
            let mut dirty = false;
            while let Ok(ev) = progress_rx.try_recv() {
                if let Some(b) = &mut self.compaction {
                    match ev {
                        super::compact::CompactEvent::PartStarted { index, total } => {
                            b.part = index;
                            b.total_parts = total.max(1);
                            b.streamed_bytes = 0;
                            b.phase = CompactionPhase::Summarizing;
                        }
                        super::compact::CompactEvent::Applying => {
                            b.phase = CompactionPhase::Applying;
                        }
                    }
                }
                dirty = true;
            }
            while let Ok(delta) = delta_rx.try_recv() {
                let bytes = match &delta {
                    super::provider::Delta::Content(s) | super::provider::Delta::Reasoning(s) => {
                        s.len()
                    }
                };
                if let Some(b) = &mut self.compaction {
                    b.streamed_bytes = b.streamed_bytes.saturating_add(bytes);
                }
                dirty = true;
            }
            if event::poll(Duration::from_millis(45))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Release => {
                        if key.code == KeyCode::Esc {
                            self.escape.held = false;
                        }
                    }
                    Event::Key(key) => {
                        let key = normalize_key(key);
                        if key.code == KeyCode::Esc
                            || (key.code == KeyCode::Char('c')
                                && key.modifiers == KeyModifiers::CONTROL)
                        {
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            dirty = true;
                        }
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::Moved => {
                            if self.update_hover(mouse.column, mouse.row) {
                                dirty = true;
                            }
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            self.hits.mouse_down(mouse.column, mouse.row);
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            self.hits.mouse_drag(mouse.column, mouse.row);
                        }
                        MouseEventKind::Up(MouseButton::Left)
                            if self.hits.mouse_up(mouse.column, mouse.row)
                                == Some(input::HitTarget::CancelCompaction) =>
                        {
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            dirty = true;
                        }
                        _ => {}
                    },
                    Event::Resize(_, _) => {
                        self.hits.invalidate();
                        dirty = true;
                    }
                    _ => {}
                }
            }
            if dirty || last_draw.elapsed() >= Duration::from_millis(85) {
                self.tick = self.tick.wrapping_add(1);
                self.draw(history, None, model, directory)?;
                last_draw = Instant::now();
            }
        }
        worker
            .join()
            .map_err(|_| anyhow::anyhow!(tr!("Сжатие остановилось", "Compaction worker stopped")))
    }

    pub(super) fn finish_compaction_banner(
        &mut self,
        history: &[Message],
        model: &str,
        directory: &Path,
        after_tokens: u32,
        after_pct: u64,
        auto: bool,
    ) -> Result<()> {
        if self.headless.is_some() {
            self.compaction = None;
            return Ok(());
        }
        if let Some(banner) = &mut self.compaction {
            banner.phase = CompactionPhase::Done {
                after_tokens,
                after_pct,
            };
        }
        self.draw(history, None, model, directory)?;
        let hold = Duration::from_millis(if auto { 550 } else { 1050 });
        let until = Instant::now() + hold;
        while Instant::now() < until {
            let slice = until
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(40));
            if event::poll(slice)? {
                // Leave the user's key/click in the queue and dismiss the beat immediately.
                break;
            }
        }
        self.compaction = None;
        Ok(())
    }

    pub(super) fn clear_compaction_banner(&mut self) {
        self.compaction = None;
    }

    fn format_compaction_lines(
        banner: &CompactionBanner,
        tick: usize,
        width: usize,
        rows: usize,
        cancel_hovered: bool,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        let surf = Style::plain().with_bg(render::SURFACE);
        let fg = Style::fg(render::FG).with_bg(render::SURFACE);
        let dim = Style::dim().with_bg(render::SURFACE);
        let brand = Style::brand().with_bg(render::SURFACE);
        let add = Style::fg(render::ADD).with_bg(render::SURFACE);
        let warn = Style::fg(render::WARN).with_bg(render::SURFACE);
        let track = Style::fg(render::LINE).with_bg(render::SURFACE);

        let is_done = matches!(banner.phase, CompactionPhase::Done { .. });
        let bar_accent = if is_done { add } else { brand };
        let elapsed = format!(
            "{:.1}{}",
            banner.started.elapsed().as_secs_f32().max(0.1),
            tr!("с", "s")
        );

        if rows <= 1 {
            let mut line = Line::of("┃ ", bar_accent.bold());
            let mut cancel_span = None;
            if let CompactionPhase::Done {
                after_tokens,
                after_pct,
            } = banner.phase
            {
                let saved = banner.before_tokens.saturating_sub(after_tokens);
                line.push("✓ ", add.bold());
                line.push(
                    trf!(
                        "Сжато {}%→{}% · −{} ток",
                        "Compacted {}%→{}% · −{} tok",
                        banner.before_pct,
                        after_pct,
                        render::human(saved)
                    ),
                    add,
                );
            } else {
                let spin = render::SPIN[(tick / 2) % render::SPIN.len()];
                line.push(spin, brand.bold());
                line.push(" ", surf);
                let part_txt = if banner.total_parts > 1 {
                    format!(" {}/{}", banner.part, banner.total_parts)
                } else {
                    String::new()
                };
                let compact_label = if banner.before_pct > banner.target_pct {
                    trf!(
                        "Сжатие {}%→~{}%{} · {elapsed}",
                        "Compacting {}%→~{}%{} · {elapsed}",
                        banner.before_pct,
                        banner.target_pct,
                        part_txt
                    )
                } else {
                    trf!(
                        "Сжатие {} ток{} · {elapsed}",
                        "Compacting {} tok{} · {elapsed}",
                        render::human(banner.before_tokens),
                        part_txt
                    )
                };
                line.push(compact_label, fg);
                let cancel_label = " Esc × ";
                let cw = cancel_label.width();
                if width > cw + 12 {
                    let target = width.saturating_sub(cw);
                    if line.width() > target {
                        line = line.truncate(target.saturating_sub(1));
                        line.push("…", dim);
                    }
                    line.pad_to(target, surf);
                    let x0 = line.width();
                    let style = if cancel_hovered {
                        Style::fg(render::BG).with_bg(render::WARN).bold()
                    } else {
                        dim
                    };
                    line.push(cancel_label, style);
                    cancel_span = Some((x0, cw));
                }
            }
            line = line.truncate(width);
            line.pad_to(width, surf);
            return (vec![line], cancel_span);
        }

        // Row 1: Spinner / ✓ · Title · message count · part · elapsed · [Esc ×]
        let mut row1 = Line::of("┃ ", bar_accent.bold());
        let mut cancel_span = None;
        if is_done {
            row1.push("✓ ", add.bold());
            row1.push(tr!("Контекст сжат", "Context compacted"), add.bold());
            row1.push(
                trf!(
                    " · {} сообщ. → сводка · сохранено {}",
                    " · {} msgs → summary · {} kept",
                    banner.cut_messages,
                    banner.kept_messages
                ),
                dim,
            );
            let right = format!(" {elapsed} ");
            let rw = right.width();
            if width > rw + 16 {
                let target = width.saturating_sub(rw);
                if row1.width() > target {
                    row1 = row1.truncate(target.saturating_sub(1));
                    row1.push("…", dim);
                }
                row1.pad_to(target, surf);
                row1.push(right, dim);
            }
        } else {
            let spin = render::SPIN[(tick / 2) % render::SPIN.len()];
            row1.push(spin, brand.bold());
            row1.push(" ", surf);
            let title = match banner.trigger {
                super::compact::Trigger::Auto => {
                    tr!("Авто-сжатие контекста", "Auto-compacting context")
                }
                super::compact::Trigger::Manual => {
                    tr!("Сжатие контекста", "Compacting context")
                }
            };
            row1.push(title, fg.bold());
            let stage_note = if banner.phase == CompactionPhase::Applying {
                tr!(" · применяю…", " · applying…").to_owned()
            } else if banner.total_parts > 1 {
                trf!(
                    " · {} сообщ. · часть {}/{}",
                    " · {} msgs · part {}/{}",
                    banner.cut_messages,
                    banner.part,
                    banner.total_parts
                )
            } else {
                trf!(
                    " · {} сообщ. → сводка",
                    " · {} msgs → summary",
                    banner.cut_messages
                )
            };
            row1.push(stage_note, dim);

            let cancel_label = " Esc × ";
            let right_time = format!(" {elapsed} ");
            let right_total = right_time.width() + cancel_label.width();
            if width > right_total + 18 {
                let target = width.saturating_sub(right_total);
                if row1.width() > target {
                    row1 = row1.truncate(target.saturating_sub(1));
                    row1.push("…", dim);
                }
                row1.pad_to(target, surf);
                row1.push(right_time, dim);
                let x0 = row1.width();
                let c_style = if cancel_hovered {
                    Style::fg(render::BG).with_bg(render::WARN).bold()
                } else {
                    dim
                };
                row1.push(cancel_label, c_style);
                cancel_span = Some((x0, cancel_label.width()));
            }
        }
        row1 = row1.truncate(width);
        row1.pad_to(width, surf);

        // Row 2: Live compaction progress bar (0% → 100%) + context tokens / % change
        let mut row2 = Line::of("┃   ", bar_accent);
        let bar_w = width.saturating_sub(42).clamp(10, 26);
        match banner.phase {
            CompactionPhase::Done {
                after_tokens,
                after_pct,
            } => {
                let saved = banner.before_tokens.saturating_sub(after_tokens);
                if banner.before_pct > after_pct {
                    row2.push(format!("{}%", banner.before_pct), dim);
                    row2.push(" → ", dim);
                    row2.push(format!("{after_pct}%  "), add.bold());
                } else {
                    row2.push(
                        format!(
                            "{} → {}  ",
                            render::human(banner.before_tokens),
                            render::human(after_tokens)
                        ),
                        add.bold(),
                    );
                }
                row2.push("━".repeat(bar_w), add);
                row2.push("  ", surf);
                if saved > 0 {
                    row2.push(trf!("−{} ток", "−{} tok", render::human(saved)), add.bold());
                    if banner.before_pct > after_pct {
                        row2.push(
                            trf!(" ({} ток)", " ({} tok)", render::human(after_tokens)),
                            dim,
                        );
                    }
                } else {
                    row2.push(trf!("{} ток", "{} tok", render::human(after_tokens)), dim);
                }
            }
            CompactionPhase::Summarizing | CompactionPhase::Applying => {
                let frac = banner.progress_fraction();
                let pct_done = (frac * 100.0).round() as u64;
                if banner.before_pct > banner.target_pct {
                    row2.push(
                        format!("{}%", banner.before_pct),
                        if banner.before_pct >= 85 { warn } else { dim },
                    );
                    row2.push(" → ", dim);
                    row2.push(format!("~{}%  ", banner.target_pct), brand);
                } else {
                    row2.push(
                        trf!("{} ток  ", "{} tok  ", render::human(banner.before_tokens)),
                        dim,
                    );
                }

                // Fill bar smoothly left-to-right according to real compaction progress (0% → 100%).
                let filled = ((frac * bar_w as f32).round() as usize).clamp(1, bar_w);
                let solid = filled.saturating_sub(1);
                if solid > 0 {
                    row2.push("━".repeat(solid), brand);
                }
                let head = ["▓", "▒", "▓", "━"][(tick / 2) % 4];
                row2.push(head, brand.bold());
                let empty = bar_w.saturating_sub(filled);
                if empty > 0 {
                    row2.push("─".repeat(empty), track);
                }

                row2.push("  ", surf);
                row2.push(format!("{pct_done}%"), fg.bold());
                if banner.before_pct > banner.target_pct {
                    row2.push(
                        trf!(
                            " · {} ток",
                            " · {} tok",
                            render::human(banner.before_tokens)
                        ),
                        dim,
                    );
                } else {
                    row2.push(
                        if banner.phase == CompactionPhase::Applying {
                            tr!(" · применяю…", " · applying…")
                        } else {
                            tr!(" · сжимаю…", " · compacting…")
                        },
                        dim,
                    );
                }
            }
        }
        row2 = row2.truncate(width);
        row2.pad_to(width, surf);
        (vec![row1, row2], cancel_span)
    }

    fn draw_compaction_banner(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        rows: usize,
        banner: &CompactionBanner,
    ) -> io::Result<()> {
        if width < 8 || rows == 0 {
            return Ok(());
        }
        let cancel_hovered = self.is_hovered(1031);
        let (lines, cancel_span) =
            Self::format_compaction_lines(banner, self.tick, width, rows, cancel_hovered);
        for (i, line) in lines.iter().enumerate() {
            put_line(&mut self.frame_out, x, y + i, line, width)?;
        }
        if let Some((cx, cw)) = cancel_span {
            self.hits.push(
                layout::Rect::new((x + cx) as u16, y as u16, cw as u16, 1),
                1031,
                input::HitTarget::CancelCompaction,
            );
        }
        Ok(())
    }

    fn format_chat_tasks_lines(
        steps: &[super::work_plan::StepSummary],
        width: usize,
        rows: usize,
        expanded: bool,
        toggle_hovered: bool,
        open_hovered: bool,
    ) -> ChatTasksRendered {
        let surf = Style::plain().with_bg(render::SURFACE);
        let fg = Style::fg(render::FG).with_bg(render::SURFACE);
        let dim = Style::dim().with_bg(render::SURFACE);
        let brand = Style::brand().with_bg(render::SURFACE);
        let add = Style::fg(render::ADD).with_bg(render::SURFACE);
        let track = Style::fg(render::LINE).with_bg(render::SURFACE);
        let hover_brand = Style::brand().with_bg(render::CHIP_BG).bold();
        let hover_inv = Style::fg(render::BG).with_bg(render::BRAND).bold();

        let total = steps.len();
        let done = steps.iter().filter(|s| s.done).count();
        let active_idx = steps
            .iter()
            .position(|s| s.active)
            .or_else(|| steps.iter().position(|s| !s.done))
            .unwrap_or(total.saturating_sub(1));

        let open_label = " /tasks ";
        let open_w = open_label.width();
        let fold_glyph = if expanded && rows > 1 {
            " ▾ "
        } else {
            " ▸ "
        };
        let fold_w = fold_glyph.width();

        if !expanded || rows <= 1 {
            let mut line = Line::of("┃ ", brand.bold());
            let (glyph, g_style, cur_title) = if done == total {
                (
                    "✓",
                    add.bold(),
                    tr!("Все задачи выполнены", "All tasks done").to_owned(),
                )
            } else {
                let st = &steps[active_idx];
                (
                    if st.active { "◉" } else { "○" },
                    if st.active { brand.bold() } else { dim },
                    st.title.clone(),
                )
            };
            line.push(glyph, g_style);
            line.push(" ", surf);
            line.push(
                trf!("Задачи {done}/{total}", "Tasks {done}/{total}"),
                if toggle_hovered {
                    hover_brand
                } else {
                    fg.bold()
                },
            );
            // Mini progress bar when wide enough
            if width >= 46 {
                line.push("  ", surf);
                let segs = 6usize;
                let filled = (done * segs).div_ceil(total.max(1)).min(segs);
                if filled > 0 {
                    line.push("━".repeat(filled), add);
                }
                if segs > filled {
                    line.push("─".repeat(segs - filled), track);
                }
            }
            let right_w = fold_w + open_w;
            let title_room = width.saturating_sub(line.width() + right_w + 3);
            if title_room >= 8 {
                line.push("  ", surf);
                line.push(clip(&cur_title, title_room), fg);
            }
            let mut toggle_span = None;
            let mut open_span = None;
            if width > right_w + 10 {
                let target = width.saturating_sub(right_w);
                line = line.truncate(target);
                line.pad_to(target, surf);
                toggle_span = Some((0, target + fold_w));
                line.push(fold_glyph, if toggle_hovered { hover_brand } else { dim });
                let ox = line.width();
                line.push(open_label, if open_hovered { hover_inv } else { brand });
                open_span = Some((ox, open_w));
            }
            line = line.truncate(width);
            line.pad_to(width, surf);
            return ChatTasksRendered {
                lines: vec![line],
                toggle_span,
                open_span,
            };
        }

        // Expanded compact card (header + up to 3–4 steps, strictly <= 5 rows)
        let mut out_lines = Vec::with_capacity(rows);
        let mut head = Line::of("┃ ", brand.bold());
        head.push(
            trf!("Задачи · {done}/{total}", "Tasks · {done}/{total}"),
            if toggle_hovered {
                hover_brand
            } else {
                fg.bold()
            },
        );
        if width >= 44 {
            head.push("  ", surf);
            let bar_w = 10usize;
            let filled = (done * bar_w).div_ceil(total.max(1)).min(bar_w);
            if filled > 0 {
                head.push("━".repeat(filled), add);
            }
            if bar_w > filled {
                head.push("─".repeat(bar_w - filled), track);
            }
        }
        let right_w = fold_w + open_w;
        let mut toggle_span = None;
        let mut open_span = None;
        if width > right_w + 10 {
            let target = width.saturating_sub(right_w);
            head = head.truncate(target);
            head.pad_to(target, surf);
            toggle_span = Some((0, target + fold_w));
            head.push(fold_glyph, if toggle_hovered { hover_brand } else { dim });
            let ox = head.width();
            head.push(open_label, if open_hovered { hover_inv } else { brand });
            open_span = Some((ox, open_w));
        }
        head = head.truncate(width);
        head.pad_to(width, surf);
        out_lines.push(head);

        let body_rows = rows.saturating_sub(1);
        let need_more_row = total > body_rows;
        let visible_steps = if need_more_row {
            body_rows.saturating_sub(1).max(1)
        } else {
            total.min(body_rows)
        };
        let win_start = if total <= visible_steps {
            0
        } else {
            active_idx
                .saturating_sub(visible_steps / 2)
                .min(total.saturating_sub(visible_steps))
        };
        for step in steps.iter().skip(win_start).take(visible_steps) {
            let (glyph, g_style, t_style) = if step.done {
                ("✓", add, dim)
            } else if step.active {
                ("◉", brand.bold(), fg.bold())
            } else {
                ("○", dim, dim)
            };
            let mut row = Line::of("┃   ", brand);
            row.push(glyph, g_style);
            row.push("  ", surf);
            row.push(clip(&step.title, width.saturating_sub(7)), t_style);
            row = row.truncate(width);
            row.pad_to(width, surf);
            out_lines.push(row);
        }
        if need_more_row && out_lines.len() < rows {
            let hidden = total.saturating_sub(visible_steps);
            let mut more = Line::of("┃   ", brand);
            more.push(
                clip(
                    &trf!(
                        "… ещё {} · открой /tasks для полного списка",
                        "… +{} more · open /tasks for full list",
                        hidden
                    ),
                    width.saturating_sub(4),
                ),
                dim,
            );
            more = more.truncate(width);
            more.pad_to(width, surf);
            out_lines.push(more);
        }
        ChatTasksRendered {
            lines: out_lines,
            toggle_span,
            open_span,
        }
    }

    fn draw_chat_tasks_dock(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        rows: usize,
        expanded: bool,
    ) -> io::Result<()> {
        if width < 10 || rows == 0 || self.overview.steps.is_empty() {
            return Ok(());
        }
        let toggle_hov = self.is_hovered(1032);
        let open_hov = self.is_hovered(1033);
        let ChatTasksRendered {
            lines,
            toggle_span,
            open_span,
        } = Self::format_chat_tasks_lines(
            &self.overview.steps,
            width,
            rows,
            expanded,
            toggle_hov,
            open_hov,
        );
        for (i, line) in lines.iter().enumerate() {
            put_line(&mut self.frame_out, x, y + i, line, width)?;
        }
        if let Some((tx, tw)) = toggle_span {
            self.hits.push(
                layout::Rect::new((x + tx) as u16, y as u16, tw as u16, 1),
                1032,
                input::HitTarget::ToggleChatTasks,
            );
        }
        if let Some((ox, ow)) = open_span {
            self.hits.push(
                layout::Rect::new((x + ox) as u16, y as u16, ow as u16, 1),
                1033,
                input::HitTarget::OverviewTasks,
            );
        }
        if lines.len() > 1 {
            self.hits.push(
                layout::Rect::new(
                    x as u16,
                    (y + 1) as u16,
                    width as u16,
                    (lines.len() - 1) as u16,
                ),
                1033,
                input::HitTarget::OverviewTasks,
            );
        }
        Ok(())
    }

    pub(super) fn wait_for_web<T: Send + 'static>(
        &mut self,
        label: &str,
        task: impl FnOnce(&std::sync::atomic::AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<Option<Result<T>>> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let message = trf!(
            "{} · F6 — разрешения · Esc — отменить",
            "{} · F6 permissions · Esc to cancel",
            label
        );
        self.busy(&message)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = std::thread::spawn(move || task(&worker_cancel));
        let started = Instant::now();
        while !worker.is_finished() {
            let stop = self.poll_tool_stop(&message);
            if !matches!(stop, Ok(false)) {
                cancel.store(true, Ordering::Relaxed);
                return stop.map(|_| None);
            }
            if started.elapsed() >= super::web::TIMEOUT && !worker.is_finished() {
                cancel.store(true, Ordering::Relaxed);
                return Ok(Some(Err(anyhow::anyhow!(tr!(
                    "Веб-запрос занял слишком много времени. Проверь соединение и настройку /search.",
                    "The web request timed out. Check your connection and /search settings."
                )))));
            }
        }
        Ok(Some(worker.join().unwrap_or_else(|_| {
            Err(anyhow::anyhow!(tr!(
                "Веб-запрос остановился",
                "Web worker stopped"
            )))
        })))
    }

    fn poll_tool_stop(&mut self, message: &str) -> Result<bool> {
        if self.headless.is_some() {
            std::thread::sleep(Duration::from_millis(55));
            return Ok(false);
        }
        if !event::poll(Duration::from_millis(55))? {
            return Ok(false);
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let key = normalize_key(key);
                if key.code == KeyCode::F(6) {
                    self.access_menu()?;
                    self.busy(message)?;
                }
                return Ok(key.code == KeyCode::Esc
                    || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL));
            }
            Event::Resize(_, _) => self.busy(message)?,
            _ => {}
        }
        Ok(false)
    }

    pub fn permission_mode(&self) -> super::permissions::Mode {
        self.permission_mode
    }

    pub(super) fn set_permission_mode(&mut self, mode: super::permissions::Mode) {
        self.permission_mode = mode;
    }

    pub(super) fn set_default_permission_mode(&mut self, mode: super::permissions::Mode) {
        self.default_permission_mode = mode;
    }

    pub(super) fn take_default_permission_changed(&mut self) -> Option<super::permissions::Mode> {
        std::mem::take(&mut self.default_permission_dirty).then_some(self.default_permission_mode)
    }

    pub(super) fn dialog_mode(&self) -> DialogMode {
        if self.recovery {
            DialogMode::Chat
        } else {
            self.dialog_mode
        }
    }

    pub(super) fn set_dialog_mode(&mut self, mode: DialogMode) {
        if !self.recovery {
            self.dialog_mode = mode;
        }
    }

    pub(super) fn set_recovery(&mut self) {
        self.recovery = true;
        self.dialog_mode = DialogMode::Chat;
    }

    /// Direct 3-row Access mode menu opened by F6 or clicking the mode badge.
    /// Changing access mode never approves an already pending operation.
    pub fn access_menu(&mut self) -> Result<()> {
        if self.recovery {
            self.localized_notice(
                "Безопасный запуск работает в режиме «Только чат».",
                "Recovery mode uses Chat only.",
            );
            return Ok(());
        }
        if self.headless.is_some() {
            return Ok(());
        }
        self.access_menu_inner()
    }

    fn access_menu_inner(&mut self) -> Result<()> {
        use super::permissions::Mode;
        let modes = Mode::ALL;
        let mut selected = modes
            .iter()
            .position(|&m| m == self.permission_mode)
            .unwrap_or(1);
        let mut click = PanelClick::default();
        loop {
            let (tw, th) = terminal::size()?;
            let overview = !self.background.is_empty() && self.overview_wanted;
            let panel_box = layout::compute_panel_box(tw, th, overview, 12).editor;
            let box_w = usize::from(panel_box.w);
            let inner_w = box_w.saturating_sub(4).max(4);
            let show_desc = box_w >= 63 && th >= 19;
            let mut lines = Vec::new();
            let mut row_to_mode = Vec::new();
            for (index, &mode) in modes.iter().enumerate() {
                let on = index == selected;
                let is_default = mode == self.default_permission_mode;
                let default_tag = if is_default {
                    tr!("  ★ по умолч.", "  ★ default")
                } else {
                    ""
                };
                let mut row = Line::new();
                if on {
                    row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                    row.push(
                        if mode == self.permission_mode {
                            "●  "
                        } else {
                            "○  "
                        },
                        Style::brand().with_bg(render::CHIP_BG),
                    );
                    row.push(mode.label(), Style::brand().with_bg(render::CHIP_BG).bold());
                    if !default_tag.is_empty() {
                        row.push(
                            default_tag,
                            Style::fg(render::WARN).with_bg(render::CHIP_BG),
                        );
                    }
                } else {
                    row.push("   ", Style::plain());
                    row.push(
                        if mode == self.permission_mode {
                            "●  "
                        } else {
                            "○  "
                        },
                        Style::dim(),
                    );
                    row.push(mode.label(), Style::fg(render::FG));
                    if !default_tag.is_empty() {
                        row.push(default_tag, Style::dim());
                    }
                }
                lines.push(row);
                row_to_mode.push(index);
                if show_desc {
                    let mut desc = Line::of("      ", Style::plain());
                    desc.push(
                        clip(mode.short_description(), inner_w.saturating_sub(6)),
                        Style::dim(),
                    );
                    lines.push(desc);
                    row_to_mode.push(index);
                }
            }
            let footer = if show_desc {
                tr!(
                    "↑↓ выбрать · 1–3 · Enter применить · Пробел по умолч. · Esc",
                    "↑↓ select · 1–3 · Enter apply · Space default · Esc"
                )
            } else {
                modes[selected].short_description()
            };
            let panel =
                self.draw_panel(tr!("Режим доступа", "Access mode"), footer, &lines, 0, None)?;
            let apply_choice = |screen: &mut Self, mode: Mode, as_default: bool| -> Result<bool> {
                if mode != Mode::Full {
                    screen.permission_mode = mode;
                    if as_default {
                        screen.default_permission_mode = mode;
                        screen.default_permission_dirty = true;
                        screen.notice(&trf!(
                            "Режим по умолчанию: {}",
                            "Default access mode: {}",
                            mode.label()
                        ));
                    } else {
                        screen.notice.clear();
                    }
                    return Ok(true);
                }
                let was_approval = std::mem::replace(&mut screen.approval_card, true);
                let approved =
                    screen.review_card_with_default(mode.label(), mode.description(), false, false);
                screen.approval_card = was_approval;
                if approved? {
                    screen.permission_mode = mode;
                    if as_default {
                        screen.default_permission_mode = mode;
                        screen.default_permission_dirty = true;
                        screen.notice(&trf!(
                            "Режим по умолчанию: {}",
                            "Default access mode: {}",
                            mode.label()
                        ));
                    } else {
                        screen.notice.clear();
                    }
                    return Ok(true);
                }
                Ok(false)
            };
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Up => selected = (selected + modes.len() - 1) % modes.len(),
                        KeyCode::Down => selected = (selected + 1) % modes.len(),
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = modes.len() - 1,
                        KeyCode::Char(c @ '1'..='3') => {
                            let idx = (c as u8 - b'1') as usize;
                            if apply_choice(self, modes[idx], false)? {
                                return Ok(());
                            }
                        }
                        KeyCode::Char(' ') => {
                            let _ = apply_choice(self, modes[selected], true)?;
                        }
                        KeyCode::Enter => {
                            if apply_choice(self, modes[selected], false)? {
                                return Ok(());
                            }
                        }
                        KeyCode::Esc => return Ok(()),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => {
                        selected = (selected + modes.len() - 1) % modes.len();
                    }
                    MouseEventKind::ScrollDown => {
                        selected = (selected + 1) % modes.len();
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && let Some(&idx) = row_to_mode.get(row)
                        {
                            selected = idx;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(row)) => {
                                if let Some(&idx) = row_to_mode.get(row)
                                    && apply_choice(self, modes[idx], false)?
                                {
                                    return Ok(());
                                }
                            }
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(()),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    pub fn permissions_menu(&mut self) -> Result<()> {
        if self.recovery {
            self.localized_notice(
                "Безопасный запуск работает в режиме «Только чат».",
                "Recovery mode uses Chat only.",
            );
            return Ok(());
        }
        self.edit_permissions()
    }

    fn edit_permissions(&mut self) -> Result<()> {
        use super::permissions::Mode;
        #[derive(Clone, Copy)]
        enum PermChoice {
            Dialog(DialogMode),
            Access(Mode),
        }
        let choices = [
            PermChoice::Dialog(DialogMode::Agent),
            PermChoice::Dialog(DialogMode::Chat),
            PermChoice::Access(Mode::Ask),
            PermChoice::Access(Mode::Auto),
            PermChoice::Access(Mode::Full),
        ];
        let mut selected = 2 + Mode::ALL
            .iter()
            .position(|&m| m == self.permission_mode)
            .unwrap_or(1);
        let mut click = PanelClick::default();
        loop {
            let inner_w = self.panel_inner_width()?;
            let mut lines: Vec<Line> = Vec::new();
            let mut row_to_choice: Vec<Option<usize>> = Vec::new();

            lines.push(Line::of(
                tr!("  Режим диалога", "  Conversation mode"),
                Style::dim().bold(),
            ));
            row_to_choice.push(None);
            for (idx, dialog) in DialogMode::ALL.iter().copied().enumerate() {
                let on = idx == selected;
                let active = dialog == self.dialog_mode;
                let desc = match dialog {
                    DialogMode::Agent => {
                        tr!("Инструменты, файлы и команды", "Tools, files, and commands")
                    }
                    DialogMode::Chat => {
                        tr!("Только переписка без инструментов", "Chat only, no tools")
                    }
                };
                let mut row = Line::new();
                if on {
                    row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                    row.push(
                        if active { "●  " } else { "○  " },
                        Style::brand().with_bg(render::CHIP_BG),
                    );
                    row.push(
                        dialog.label(),
                        Style::brand().with_bg(render::CHIP_BG).bold(),
                    );
                    row.push("  ·  ", Style::dim().with_bg(render::CHIP_BG));
                    row.push(
                        clip(desc, inner_w.saturating_sub(row.width())),
                        Style::fg(render::FG).with_bg(render::CHIP_BG),
                    );
                } else {
                    row.push("   ", Style::plain());
                    row.push(if active { "●  " } else { "○  " }, Style::dim());
                    row.push(dialog.label(), Style::fg(render::FG));
                    row.push("  ·  ", Style::dim());
                    row.push(
                        clip(desc, inner_w.saturating_sub(row.width())),
                        Style::dim(),
                    );
                }
                lines.push(row);
                row_to_choice.push(Some(idx));
            }

            lines.push(Line::new());
            row_to_choice.push(None);
            lines.push(Line::of(
                tr!("  Режим доступа (Alt+A / F6)", "  Access mode (Alt+A / F6)"),
                Style::dim().bold(),
            ));
            row_to_choice.push(None);
            for (offset, mode) in Mode::ALL.iter().copied().enumerate() {
                let idx = 2 + offset;
                let on = idx == selected;
                let active = mode == self.permission_mode;
                let is_default = mode == self.default_permission_mode;
                let mut row = Line::new();
                if on {
                    row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                    row.push(
                        if active { "●  " } else { "○  " },
                        Style::brand().with_bg(render::CHIP_BG),
                    );
                    row.push(mode.label(), Style::brand().with_bg(render::CHIP_BG).bold());
                    if is_default {
                        row.push(" ★", Style::fg(render::WARN).with_bg(render::CHIP_BG));
                    }
                    row.push("  ·  ", Style::dim().with_bg(render::CHIP_BG));
                    row.push(
                        clip(
                            mode.short_description(),
                            inner_w.saturating_sub(row.width()),
                        ),
                        Style::fg(render::FG).with_bg(render::CHIP_BG),
                    );
                } else {
                    row.push("   ", Style::plain());
                    row.push(if active { "●  " } else { "○  " }, Style::dim());
                    row.push(mode.label(), Style::fg(render::FG));
                    if is_default {
                        row.push(" ★", Style::dim());
                    }
                    row.push("  ·  ", Style::dim());
                    row.push(
                        clip(
                            mode.short_description(),
                            inner_w.saturating_sub(row.width()),
                        ),
                        Style::dim(),
                    );
                }
                lines.push(row);
                row_to_choice.push(Some(idx));
            }

            let panel = self.draw_panel(
                tr!("Режим и доступ", "Mode & access"),
                tr!(
                    "↑↓ · 1–5 · Enter применить · Пробел по умолч. · Esc",
                    "↑↓ · 1–5 · Enter apply · Space default · Esc"
                ),
                &lines,
                0,
                None,
            )?;

            let apply = |screen: &mut Self, pick: usize, as_default: bool| -> Result<bool> {
                match choices[pick] {
                    PermChoice::Dialog(mode) => {
                        screen.dialog_mode = mode;
                        if screen
                            .turn
                            .as_ref()
                            .is_some_and(|turn| turn.mode != screen.dialog_mode)
                        {
                            screen.notice(&trf!(
                                "{} · со следующего сообщения.",
                                "{} · applies to the next message.",
                                screen.dialog_mode.label()
                            ));
                        } else {
                            screen.notice.clear();
                        }
                        Ok(true)
                    }
                    PermChoice::Access(mode) => {
                        if mode != Mode::Full {
                            screen.permission_mode = mode;
                            if as_default {
                                screen.default_permission_mode = mode;
                                screen.default_permission_dirty = true;
                                screen.notice(&trf!(
                                    "Режим по умолчанию: {}",
                                    "Default access mode: {}",
                                    mode.label()
                                ));
                            } else {
                                screen.notice.clear();
                            }
                            return Ok(true);
                        }
                        let was_approval = std::mem::replace(&mut screen.approval_card, true);
                        let approved = screen.review_card_with_default(
                            mode.label(),
                            mode.description(),
                            false,
                            false,
                        );
                        screen.approval_card = was_approval;
                        if approved? {
                            screen.permission_mode = mode;
                            if as_default {
                                screen.default_permission_mode = mode;
                                screen.default_permission_dirty = true;
                                screen.notice(&trf!(
                                    "Режим по умолчанию: {}",
                                    "Default access mode: {}",
                                    mode.label()
                                ));
                            } else {
                                screen.notice.clear();
                            }
                            return Ok(true);
                        }
                        Ok(false)
                    }
                }
            };

            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Up => selected = (selected + choices.len() - 1) % choices.len(),
                        KeyCode::Down => selected = (selected + 1) % choices.len(),
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = choices.len() - 1,
                        KeyCode::Char(c @ '1'..='5') => {
                            let idx = (c as u8 - b'1') as usize;
                            selected = idx;
                            let _ = apply(self, idx, false)?;
                        }
                        KeyCode::Char(' ') => {
                            let _ = apply(self, selected, true)?;
                        }
                        KeyCode::Enter => {
                            let _ = apply(self, selected, false)?;
                        }
                        KeyCode::Esc => return Ok(()),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => {
                        selected = (selected + choices.len() - 1) % choices.len();
                    }
                    MouseEventKind::ScrollDown => {
                        selected = (selected + 1) % choices.len();
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && let Some(Some(idx)) = row_to_choice.get(row)
                        {
                            selected = *idx;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(()),
                            Some(PanelTarget::Row(row)) => {
                                if let Some(Some(idx)) = row_to_choice.get(row) {
                                    selected = *idx;
                                    let _ = apply(self, *idx, false)?;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    pub(super) fn request_permission(
        &mut self,
        mode: super::permissions::Mode,
        reason: &str,
    ) -> Result<ReviewOutcome> {
        let detail = format!(
            "{} → {}\n{}\n\n{}",
            self.permission_mode.label(),
            mode.label(),
            mode.description(),
            reason
        );
        let outcome = self.review_in_turn(
            tr!("Агент запрашивает разрешение", "Agent requests permission"),
            &detail,
        )?;
        if outcome == ReviewOutcome::Confirm {
            self.permission_mode = mode;
        }
        Ok(outcome)
    }

    pub(super) fn choose_theme(&mut self, current: theme::Theme) -> Result<Option<theme::Theme>> {
        let mut selected = theme::Theme::ALL
            .iter()
            .position(|&item| item == current)
            .unwrap_or_default();
        let mut click = PanelClick::default();
        loop {
            let rows: Vec<_> = theme::Theme::ALL
                .iter()
                .enumerate()
                .map(|(index, &item)| {
                    let on = index == selected;
                    let mut line = if on {
                        Line::of(" › ", Style::brand().with_bg(render::CHIP_BG).bold())
                    } else {
                        Line::of("   ", Style::plain())
                    };
                    let dot = if item == current { "● " } else { "  " };
                    line.push(
                        dot,
                        if on {
                            Style::brand().with_bg(render::CHIP_BG)
                        } else {
                            Style::dim()
                        },
                    );
                    let mut label_style = item.preview(Style::brand().bold());
                    if on {
                        label_style = label_style.with_bg(render::CHIP_BG);
                    }
                    line.push(item.label(), label_style);
                    line.push(
                        "  ",
                        if on {
                            Style::plain().with_bg(render::CHIP_BG)
                        } else {
                            Style::plain()
                        },
                    );
                    line.push(
                        " code ",
                        item.preview(Style::fg(render::CODEFG).with_bg(render::CODE)),
                    );
                    line
                })
                .collect();
            let panel = self.draw_panel(
                tr!("Тема агента", "Agent theme"),
                tr!(
                    "↑↓ Выбор · Enter Применить · Esc Назад",
                    "↑↓ Select · Enter Apply · Esc Back"
                ),
                &rows,
                selected.saturating_sub(1),
                None,
            )?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    let len = theme::Theme::ALL.len();
                    match key.code {
                        KeyCode::Up => selected = (selected + len - 1) % len,
                        KeyCode::Down => selected = (selected + 1) % len,
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = len - 1,
                        KeyCode::PageUp => selected = selected.saturating_sub(panel.visible.max(1)),
                        KeyCode::PageDown => {
                            selected = (selected + panel.visible.max(1)).min(len - 1);
                        }
                        KeyCode::Enter => return Ok(Some(theme::Theme::ALL[selected])),
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(None);
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => selected = selected.saturating_sub(1),
                    MouseEventKind::ScrollDown => {
                        selected = (selected + 1).min(theme::Theme::ALL.len() - 1);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && row < theme::Theme::ALL.len()
                        {
                            selected = row;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(row)) if row < theme::Theme::ALL.len() => {
                                return Ok(Some(theme::Theme::ALL[row]));
                            }
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(None),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    pub(super) fn set_theme(&mut self, selected: theme::Theme) {
        self.theme = selected;
        theme::set(selected);
        self.cache = None;
        self.background.clear();
        self.panel_frame = None;
    }

    pub(super) fn set_appearance(
        &mut self,
        appearance: Option<super::appearance::Appearance>,
        custom_locale: bool,
    ) -> Result<()> {
        if let Some(next) = &appearance
            && custom_locale
        {
            next.apply_language()?;
        } else {
            crate::language::set_dictionary(None)?;
        }
        theme::set_overlay(
            appearance
                .as_ref()
                .map_or([None; 7], |appearance| appearance.palette),
        );
        self.appearance = appearance;
        self.custom_locale = custom_locale;
        self.cache = None;
        self.panel_frame = None;
        Ok(())
    }

    pub(super) fn preview_appearance(
        &mut self,
        appearance: &super::appearance::Appearance,
        details: &str,
    ) -> Result<bool> {
        let before = self.appearance.clone();
        let original_locale = self.custom_locale;
        self.set_appearance(Some(appearance.clone()), true)?;
        let sample = format!(
            "{details}\n\n{}\n{}",
            appearance.layout().logo.join("\n"),
            tr!(
                "Текст ответа · статус · поле ввода",
                "Reply text · status · composer"
            )
        );
        let result = self.custom_panel(
            tr!("Предпросмотр оформления", "Appearance preview"),
            &sample,
            &[tr!("Применить оформление", "Apply appearance").into()],
        );
        self.set_appearance(before, original_locale)?;
        Ok(result?.is_some())
    }

    pub(super) fn custom_panel(
        &mut self,
        title: &str,
        text: &str,
        actions: &[String],
    ) -> Result<Option<usize>> {
        let mut selected = 0usize;
        let mut scroll = 0usize;
        let mut click = PanelClick::default();
        loop {
            let width = self.panel_inner_width()?;
            let mut lines = text
                .lines()
                .flat_map(|text| render::wrap(&Line::of(text, Style::fg(render::FG)), width))
                .collect::<Vec<_>>();
            let action_start = lines.len();
            for (index, action) in actions.iter().enumerate() {
                if index == selected {
                    lines.push(Line::of(
                        format!(" › {action}"),
                        Style::brand().with_bg(render::CHIP_BG).bold(),
                    ));
                } else {
                    lines.push(Line::of(format!("   {action}"), Style::dim()));
                }
            }
            let panel = self.draw_panel(
                title,
                tr!(
                    "Tab / ↑↓ выбор · Enter действие · PgUp/PgDn прокрутка · Esc назад",
                    "Tab / ↑↓ select · Enter act · PgUp/PgDn scroll · Esc back"
                ),
                &lines,
                scroll,
                None,
            )?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(None);
                        }
                        KeyCode::Enter => return Ok((!actions.is_empty()).then_some(selected)),
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            scroll = scroll.saturating_sub(3);
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            scroll = (scroll + 3).min(lines.len().saturating_sub(panel.visible));
                        }
                        KeyCode::Down | KeyCode::Tab if !actions.is_empty() => {
                            selected = (selected + 1) % actions.len();
                            scroll = (action_start + selected + 1).saturating_sub(panel.visible);
                        }
                        KeyCode::Up | KeyCode::BackTab if !actions.is_empty() => {
                            selected = (selected + actions.len() - 1) % actions.len();
                            scroll = (action_start + selected + 1).saturating_sub(panel.visible);
                        }
                        KeyCode::PageUp | KeyCode::Up => {
                            scroll = scroll.saturating_sub(panel.visible.max(1))
                        }
                        KeyCode::PageDown | KeyCode::Down => {
                            scroll = (scroll + panel.visible)
                                .min(lines.len().saturating_sub(panel.visible))
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => scroll = scroll.saturating_sub(3),
                    MouseEventKind::ScrollDown => {
                        scroll = (scroll + 3).min(lines.len().saturating_sub(panel.visible));
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && let Some(idx) = row.checked_sub(action_start)
                            && idx < actions.len()
                        {
                            selected = idx;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(row)) => {
                                if let Some(idx) = row.checked_sub(action_start)
                                    && idx < actions.len()
                                {
                                    return Ok(Some(idx));
                                }
                            }
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(None),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    pub(super) fn toggle_header(&mut self) {
        self.header_hidden = !self.header_hidden;
        self.cache = None;
    }

    pub(super) fn set_planning(&mut self, planning: bool) {
        self.planning = planning;
    }

    pub(super) fn review_plan(&mut self, text: &str) -> Result<bool> {
        let title = tr!("Перейти к реализации?", "Switch to coding mode?");
        self.review_card(title, text, false)
    }

    pub fn review(&mut self, title: &str, text: &str) -> Result<bool> {
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let result = self.review_card(title, text, true);
        self.approval_card = was_approval;
        result
    }

    pub(super) fn review_in_turn(&mut self, title: &str, text: &str) -> Result<ReviewOutcome> {
        let was_approval = std::mem::replace(&mut self.approval_card, true);
        let result = self.review_card_inner(title, text, true, true, true);
        self.approval_card = was_approval;
        result
    }

    fn review_card(&mut self, title: &str, text: &str, permissions_shortcut: bool) -> Result<bool> {
        self.review_card_with_default(title, text, permissions_shortcut, true)
    }

    /// Scrollable review/confirmation panel with vertical ↑↓ navigation.
    /// When `default_accept` is `false` (e.g. Full Access), initial focus stays on Back.
    fn review_card_with_default(
        &mut self,
        title: &str,
        text: &str,
        permissions_shortcut: bool,
        default_accept: bool,
    ) -> Result<bool> {
        Ok(
            self.review_card_inner(title, text, permissions_shortcut, default_accept, false)?
                == ReviewOutcome::Confirm,
        )
    }

    fn review_card_inner(
        &mut self,
        title: &str,
        text: &str,
        permissions_shortcut: bool,
        default_accept: bool,
        in_turn: bool,
    ) -> Result<ReviewOutcome> {
        if let Some(headless) = &self.headless {
            headless.declined(title);
            return Ok(ReviewOutcome::DeclineStep);
        }
        // Drain stale buffered events without discarding an Esc/Ctrl+C stop request!
        while event::poll(Duration::ZERO)? {
            let ev = event::read()?;
            if in_turn && let Event::Key(key) = ev {
                if key.kind == KeyEventKind::Release {
                    if key.code == KeyCode::Esc {
                        self.escape.held = false;
                    }
                    continue;
                }
                let key = normalize_key(key);
                if key.code == KeyCode::Esc
                    || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
                {
                    return Ok(ReviewOutcome::StopTurn);
                }
            }
        }
        let choices: Vec<(ReviewOutcome, &str, bool)> = if in_turn {
            vec![
                (ReviewOutcome::Confirm, tr!("Подтвердить", "Confirm"), false),
                (
                    ReviewOutcome::DeclineStep,
                    tr!("Отклонить шаг", "Decline step"),
                    false,
                ),
                (
                    ReviewOutcome::StopTurn,
                    tr!("Остановить ход", "Stop turn"),
                    true,
                ),
            ]
        } else {
            vec![
                (ReviewOutcome::Confirm, tr!("Подтвердить", "Confirm"), false),
                (ReviewOutcome::DeclineStep, tr!("Назад", "Back"), false),
            ]
        };
        let mut scroll = 0usize;
        let mut selected: usize = if default_accept { 0 } else { 1 };
        let mut click = PanelClick::default();
        loop {
            let width = self.panel_inner_width()?;
            let mut body_lines = Vec::new();
            for paragraph in text.lines() {
                if paragraph.trim().is_empty() {
                    body_lines.push(Line::new());
                    continue;
                }
                let mut line = Line::new();
                let style = if paragraph.starts_with('⚠') {
                    Style::fg(render::WARN).bold()
                } else {
                    Style::fg(render::FG)
                };
                line.push(paragraph, style);
                body_lines.extend(render::wrap(&line, width));
            }
            let btn_count = choices.len();
            let max_visible = self.panel_visible_cap()?.max(btn_count + 1);
            let body_cap = max_visible.saturating_sub(btn_count).max(1);
            let scrollable = body_lines.len() > body_cap;
            scroll = scroll.min(body_lines.len().saturating_sub(body_cap));
            let mut lines: Vec<Line> = body_lines
                .iter()
                .skip(scroll)
                .take(body_cap)
                .cloned()
                .collect();
            let first_btn_row = lines.len();
            for (idx, (_, label, danger_btn)) in choices.iter().enumerate() {
                let active = idx == selected;
                let mut btn_line = if active {
                    Line::of(" › ", Style::brand().with_bg(render::CHIP_BG).bold())
                } else {
                    Line::of("   ", Style::plain())
                };
                let style = if active {
                    if *danger_btn {
                        Style::fg(render::WARN).with_bg(render::CHIP_BG).bold()
                    } else {
                        Style::brand().with_bg(render::CHIP_BG).bold()
                    }
                } else if *danger_btn {
                    Style::fg(render::WARN)
                } else if idx == 0 {
                    Style::fg(render::FG)
                } else {
                    Style::dim()
                };
                btn_line.push(*label, style);
                lines.push(btn_line);
            }

            let footer = match (in_turn, permissions_shortcut, scrollable) {
                (true, true, true) => tr!(
                    "↑↓ выбор · Enter · Esc стоп · Alt+A доступ · PgUp/PgDn текст",
                    "↑↓ select · Enter · Esc stop · Alt+A access · PgUp/PgDn scroll"
                ),
                (true, true, false) => tr!(
                    "↑↓ выбор · Enter · Esc стоп · Alt+A доступ",
                    "↑↓ select · Enter · Esc stop · Alt+A access"
                ),
                (true, false, true) => tr!(
                    "↑↓ выбор · Enter · Esc стоп · PgUp/PgDn текст",
                    "↑↓ select · Enter · Esc stop · PgUp/PgDn scroll"
                ),
                (true, false, false) => tr!(
                    "↑↓ выбор · Enter · Esc стоп",
                    "↑↓ select · Enter · Esc stop"
                ),
                (false, true, true) => tr!(
                    "↑↓ выбор · Enter · Esc назад · Alt+A доступ · PgUp/PgDn текст",
                    "↑↓ select · Enter · Esc back · Alt+A access · PgUp/PgDn scroll"
                ),
                (false, true, false) => tr!(
                    "↑↓ выбор · Enter · Esc назад · Alt+A доступ",
                    "↑↓ select · Enter · Esc back · Alt+A access"
                ),
                (false, false, true) => tr!(
                    "↑↓ выбор · Enter · Esc назад · PgUp/PgDn текст",
                    "↑↓ select · Enter · Esc back · PgUp/PgDn scroll"
                ),
                (false, false, false) => tr!(
                    "↑↓ выбор · Enter · Esc назад",
                    "↑↓ select · Enter · Esc back"
                ),
            };
            let panel = self.draw_panel(title, footer, &lines, 0, None)?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    let dismiss = if in_turn {
                        ReviewOutcome::StopTurn
                    } else {
                        ReviewOutcome::DeclineStep
                    };
                    match key.code {
                        KeyCode::Enter => return Ok(choices[selected].0),
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            scroll = scroll.saturating_sub(3);
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            scroll = (scroll + 3).min(body_lines.len().saturating_sub(body_cap));
                        }
                        KeyCode::Up | KeyCode::BackTab => {
                            selected = (selected + btn_count - 1) % btn_count;
                        }
                        KeyCode::Down | KeyCode::Tab => {
                            selected = (selected + 1) % btn_count;
                        }
                        KeyCode::Char(c @ '1'..='3')
                            if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            let idx = (c as u8 - b'1') as usize;
                            if idx < btn_count {
                                return Ok(choices[idx].0);
                            }
                        }
                        KeyCode::F(6) if permissions_shortcut => {
                            // Changing Access mode never approves this pending operation.
                            self.access_menu()?;
                        }
                        KeyCode::Char('a' | 'A' | 'ф' | 'Ф')
                            if permissions_shortcut && key.modifiers == KeyModifiers::ALT =>
                        {
                            self.access_menu()?;
                        }
                        KeyCode::Esc => return Ok(dismiss),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(dismiss);
                        }
                        KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                        KeyCode::PageDown => {
                            scroll = (scroll + 10).min(body_lines.len().saturating_sub(body_cap));
                        }
                        KeyCode::Home => scroll = 0,
                        KeyCode::End => scroll = body_lines.len().saturating_sub(body_cap),
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => scroll = scroll.saturating_sub(3),
                    MouseEventKind::ScrollDown => {
                        scroll = (scroll + 3).min(body_lines.len().saturating_sub(body_cap));
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row)
                            && row >= first_btn_row
                            && row < first_btn_row + btn_count
                        {
                            selected = row - first_btn_row;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let dismiss = if in_turn {
                            ReviewOutcome::StopTurn
                        } else {
                            ReviewOutcome::DeclineStep
                        };
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(row))
                                if row >= first_btn_row && row < first_btn_row + btn_count =>
                            {
                                return Ok(choices[row - first_btn_row].0);
                            }
                            Some(PanelTarget::Close) => return Ok(dismiss),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    /// The `/skills` browser: list with sources, Enter opens the instruction
    /// body, Esc goes back to the list.
    pub fn skills(&mut self, catalog: &super::skills::Catalog) -> Result<()> {
        if catalog.is_empty() {
            return self.overlay(
                tr!("Скиллы", "Skills"),
                vec![
                    Line::of(
                        tr!("Скиллов не найдено.", "No skills found."),
                        Style::fg(render::FG),
                    ),
                    Line::new(),
                    Line::of(
                        tr!(
                            "Проект: .karrycode/skills · пользователь: ~/.karrycode/skills",
                            "Project: .karrycode/skills · user: ~/.karrycode/skills"
                        ),
                        Style::dim(),
                    ),
                    Line::of(
                        tr!(
                            "Также читаются ~/.agents/skills, ~/.claude/skills и ~/.codex/skills.",
                            "Also reads ~/.agents/skills, ~/.claude/skills and ~/.codex/skills."
                        ),
                        Style::dim(),
                    ),
                ],
            );
        }
        let mut selected = 0usize;
        let mut scroll = 0usize;
        let mut preview: Option<usize> = None;
        let mut preview_scroll = 0usize;
        let mut click = PanelClick::default();
        loop {
            if let Some(index) = preview {
                let Some(skill) = catalog.get(index) else {
                    preview = None;
                    continue;
                };
                let body = match super::skills::body(skill) {
                    Ok(body) => body,
                    Err(error) => error.to_string(),
                };
                let width = self.panel_inner_width()?;
                let mut lines = Vec::new();
                for paragraph in body.lines() {
                    if paragraph.trim().is_empty() {
                        lines.push(Line::new());
                        continue;
                    }
                    let mut line = Line::new();
                    line.push(paragraph, Style::fg(render::FG));
                    lines.extend(render::wrap(&line, width));
                }
                let panel = self.draw_panel(
                    &trf!("Скилл: {}", "Skill: {}", skill.name),
                    tr!(
                        "↑↓ · PgUp/PgDn — прокрутка · Esc — назад",
                        "↑↓ · PgUp/PgDn — scroll · Esc — back"
                    ),
                    &lines,
                    preview_scroll,
                    None,
                )?;
                match self.read_panel_event(&panel)? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        let key = normalize_key(key);
                        match key.code {
                            KeyCode::Esc => preview = None,
                            KeyCode::Up => preview_scroll = preview_scroll.saturating_sub(1),
                            KeyCode::Down => preview_scroll = preview_scroll.saturating_add(1),
                            KeyCode::PageUp => preview_scroll = preview_scroll.saturating_sub(10),
                            KeyCode::PageDown => preview_scroll = preview_scroll.saturating_add(10),
                            KeyCode::Home => preview_scroll = 0,
                            KeyCode::End => {
                                preview_scroll = lines.len().saturating_sub(panel.visible)
                            }
                            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                                return Ok(());
                            }
                            _ => {}
                        }
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::Moved => {
                            self.update_panel_hover(&panel, mouse.column, mouse.row);
                        }
                        MouseEventKind::ScrollUp => {
                            preview_scroll = preview_scroll.saturating_sub(3);
                        }
                        MouseEventKind::ScrollDown => {
                            preview_scroll =
                                (preview_scroll + 3).min(lines.len().saturating_sub(panel.visible));
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            let _ = click.down(&panel, mouse.column, mouse.row);
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            click.drag(&panel, mouse.column, mouse.row);
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            if matches!(
                                click.up(&panel, mouse.column, mouse.row),
                                Some(PanelTarget::Close | PanelTarget::Outside)
                            ) {
                                preview = None;
                            }
                        }
                        _ => {}
                    },
                    Event::Resize(_, _) => click.invalidate(),
                    _ => {}
                }
                continue;
            }
            let mut lines = Vec::new();
            for (index, skill) in catalog.skills.iter().enumerate() {
                let is_selected = index == selected;
                let mut row = Line::new();
                if is_selected {
                    row.push(" › ", Style::brand().with_bg(render::CHIP_BG).bold());
                    row.push(
                        skill.name.clone(),
                        Style::brand().with_bg(render::CHIP_BG).bold(),
                    );
                    row.push("  ", Style::plain().with_bg(render::CHIP_BG));
                    row.push(skill.source.label(), Style::dim().with_bg(render::CHIP_BG));
                } else {
                    row.push("   ", Style::plain());
                    row.push(skill.name.clone(), Style::fg(render::FG));
                    row.push("  ", Style::plain());
                    row.push(skill.source.label(), Style::dim());
                }
                lines.push(row);
                let description = if skill.description.is_empty() {
                    tr!("без описания", "no description").to_owned()
                } else {
                    skill.description.clone()
                };
                let mut detail = Line::new();
                detail.push("   ", Style::plain());
                detail.push(description, Style::dim());
                lines.push(detail);
                lines.push(Line::new());
            }
            let visible = self.panel_visible_cap()?;
            let row = selected * 3;
            if row < scroll {
                scroll = row;
            }
            if row + 1 >= scroll + visible {
                scroll = (row + 1).saturating_sub(visible.saturating_sub(1));
            }
            let panel = self.draw_panel(
                &trf!("Скиллы · {}", "Skills · {}", catalog.skills.len()),
                tr!(
                    "↑↓ — выбор · Enter — инструкции · Esc — закрыть",
                    "↑↓ — select · Enter — instructions · Esc — close"
                ),
                &lines,
                scroll,
                None,
            )?;
            scroll = scroll.min(lines.len().saturating_sub(panel.visible));
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match key.code {
                        KeyCode::Up => selected = selected.saturating_sub(1),
                        KeyCode::Down => selected = (selected + 1).min(catalog.skills.len() - 1),
                        KeyCode::Home => selected = 0,
                        KeyCode::End => selected = catalog.skills.len() - 1,
                        KeyCode::PageUp => selected = selected.saturating_sub(10),
                        KeyCode::PageDown => {
                            selected = (selected + 10).min(catalog.skills.len() - 1)
                        }
                        KeyCode::Enter => {
                            preview = Some(selected);
                            preview_scroll = 0;
                        }
                        KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => selected = selected.saturating_sub(1),
                    MouseEventKind::ScrollDown => {
                        selected = (selected + 1).min(catalog.skills.len() - 1);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(hit_row) =
                            click.down(&panel, mouse.column, mouse.row)
                        {
                            let idx = hit_row / 3;
                            if idx < catalog.skills.len() {
                                selected = idx;
                            }
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Row(hit_row)) => {
                                let idx = hit_row / 3;
                                if idx < catalog.skills.len() {
                                    selected = idx;
                                    preview = Some(idx);
                                    preview_scroll = 0;
                                }
                            }
                            Some(PanelTarget::Close | PanelTarget::Outside) => return Ok(()),
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }

    /// `/mcp`: server states, tool lists and import from other CLIs.
    pub fn mcp(
        &mut self,
        servers: &[super::mcp::ServerStatus],
        tools: &[super::mcp::ToolInfo],
        candidates: &[super::mcp::Candidate],
    ) -> Result<McpAction> {
        #[derive(Clone, Copy)]
        enum Mode {
            Servers,
            Tools(usize),
            Import,
        }
        let mut mode = Mode::Servers;
        let mut selected = 0usize;
        let mut scroll = 0usize;
        let mut checked: Vec<bool> = candidates.iter().map(|item| item.enabled).collect();
        let mut error: Option<String> = None;
        let mut click = PanelClick::default();
        loop {
            let (title, footer, body) = match mode {
                Mode::Servers => {
                    let mut lines = Vec::new();
                    if servers.is_empty() {
                        lines.push(Line::of(
                            tr!("  MCP-серверов нет.", "  No MCP servers."),
                            Style::fg(render::FG),
                        ));
                        lines.push(Line::of(
                            tr!(
                                "  i — импортировать из Claude Code, Codex или OpenCode.",
                                "  i — import from Claude Code, Codex or OpenCode."
                            ),
                            Style::dim(),
                        ));
                    }
                    for (index, server) in servers.iter().enumerate() {
                        let is_selected = index == selected;
                        let mut row = Line::new();
                        let bg_opt = is_selected.then_some(render::CHIP_BG);
                        let with_bg = |s: Style| match bg_opt {
                            Some(bg) => s.with_bg(bg),
                            None => s,
                        };
                        row.push(
                            if is_selected { " › " } else { "   " },
                            with_bg(if is_selected {
                                Style::brand().bold()
                            } else {
                                Style::plain()
                            }),
                        );
                        row.push(
                            if server.running { "●" } else { "○" },
                            with_bg(if server.running {
                                Style::brand()
                            } else {
                                Style::dim()
                            }),
                        );
                        row.push(" ", with_bg(Style::plain()));
                        row.push(
                            server.name.clone(),
                            with_bg(if is_selected {
                                Style::brand().bold()
                            } else {
                                Style::fg(render::FG)
                            }),
                        );
                        row.push("  ", with_bg(Style::plain()));
                        let detail = if server.running {
                            trf!("{} инстр.", "{} tools", server.tools)
                        } else if server.pending.is_some() {
                            tr!("требуется согласие", "approval required").to_owned()
                        } else if let Some(error) = &server.error {
                            trf!("ошибка: {}", "error: {}", error)
                        } else {
                            tr!("выключен", "disabled").to_owned()
                        };
                        row.push(
                            detail,
                            with_bg(if server.error.is_some() {
                                Style::fg(render::WARN)
                            } else {
                                Style::dim()
                            }),
                        );
                        row.push("  ", with_bg(Style::plain()));
                        row.push(server.source.clone(), with_bg(Style::dim()));
                        lines.push(row);
                    }
                    if let Some(error) = &error {
                        lines.push(Line::new());
                        lines.push(Line::of(format!("! {error}"), Style::fg(render::WARN)));
                    }
                    (
                        tr!("MCP-серверы", "MCP servers"),
                        tr!(
                            "Enter — открыть · r — перезапуск · i — импорт · Esc — закрыть",
                            "Enter — open · r — restart · i — import · Esc — close"
                        ),
                        lines,
                    )
                }
                Mode::Tools(index) => {
                    let server = servers.get(index);
                    let mut lines = Vec::new();
                    if let Some(server) = server {
                        let matching: Vec<_> = tools
                            .iter()
                            .filter(|tool| server.running && tool.server == server.name)
                            .collect();
                        if matching.is_empty() {
                            lines.push(Line::of(
                                tr!(
                                    "  У сервера нет доступных инструментов.",
                                    "  The server exposes no tools."
                                ),
                                Style::dim(),
                            ));
                        }
                        for tool in matching {
                            let mut row = Line::new();
                            row.push("  ", Style::plain());
                            row.push(tool.name.clone(), Style::brand());
                            row.push("  ", Style::plain());
                            row.push(tool.description.clone(), Style::dim());
                            lines.push(row);
                            lines.push(Line::new());
                        }
                    }
                    (
                        tr!("Инструменты MCP", "MCP tools"),
                        tr!(
                            "↑↓ · PgUp/PgDn — прокрутка · Esc — назад",
                            "↑↓ · PgUp/PgDn — scroll · Esc — back"
                        ),
                        lines,
                    )
                }
                Mode::Import => {
                    let mut lines = Vec::new();
                    if candidates.is_empty() {
                        lines.push(Line::of(
                            tr!(
                                "  Новых серверов в конфигах Claude Code, Codex и OpenCode нет.",
                                "  No new servers in the Claude Code, Codex or OpenCode configs."
                            ),
                            Style::dim(),
                        ));
                    }
                    for (index, candidate) in candidates.iter().enumerate() {
                        let is_selected = index == selected;
                        let bg_opt = is_selected.then_some(render::CHIP_BG);
                        let with_bg = |s: Style| match bg_opt {
                            Some(bg) => s.with_bg(bg),
                            None => s,
                        };
                        let mut row = Line::new();
                        row.push(
                            if is_selected { " › " } else { "   " },
                            with_bg(if is_selected {
                                Style::brand().bold()
                            } else {
                                Style::plain()
                            }),
                        );
                        row.push(
                            if checked.get(index).copied().unwrap_or(false) {
                                "[x] "
                            } else {
                                "[ ] "
                            },
                            with_bg(Style::brand()),
                        );
                        row.push(
                            candidate.name.clone(),
                            with_bg(if is_selected {
                                Style::brand().bold()
                            } else {
                                Style::fg(render::FG)
                            }),
                        );
                        row.push("  ", with_bg(Style::plain()));
                        row.push(candidate.source.clone(), with_bg(Style::dim()));
                        lines.push(row);
                        let mut command = Line::new();
                        command.push("       ", Style::plain());
                        command.push(candidate.command.clone(), Style::dim());
                        for argument in &candidate.args {
                            command.push(" ", Style::dim());
                            command.push(argument.clone(), Style::dim());
                        }
                        lines.push(command);
                        lines.push(Line::new());
                    }
                    if let Some(error) = &error {
                        lines.push(Line::of(format!("! {error}"), Style::fg(render::WARN)));
                    }
                    (
                        tr!("Импорт MCP", "MCP import"),
                        tr!(
                            "Space — отметить · a — все · Enter — импортировать · Esc — назад",
                            "Space — toggle · a — all · Enter — import · Esc — back"
                        ),
                        lines,
                    )
                }
            };
            if matches!(mode, Mode::Servers) {
                selected = selected.min(servers.len().saturating_sub(1));
                let visible = self.panel_visible_cap()?;
                scroll = scroll.clamp(selected.saturating_add(1).saturating_sub(visible), selected);
            }
            let panel = self.draw_panel(title, footer, &body, scroll, None)?;
            match self.read_panel_event(&panel)? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let key = normalize_key(key);
                    match mode {
                        Mode::Servers => match key.code {
                            KeyCode::Up => selected = selected.saturating_sub(1),
                            KeyCode::Down => {
                                selected = (selected + 1).min(servers.len().saturating_sub(1))
                            }
                            KeyCode::Home => selected = 0,
                            KeyCode::End => selected = servers.len().saturating_sub(1),
                            KeyCode::Enter => {
                                if let Some(server) = servers.get(selected) {
                                    if let Some(pending) = server.pending {
                                        return Ok(McpAction::Approve(pending));
                                    }
                                    mode = Mode::Tools(selected);
                                    scroll = 0;
                                }
                            }
                            KeyCode::Char('r') | KeyCode::Char('р') | KeyCode::Char('к') => {
                                return Ok(McpAction::Restart);
                            }
                            KeyCode::Char('i') | KeyCode::Char('и') | KeyCode::Char('ш') => {
                                error = None;
                                checked = candidates.iter().map(|item| item.enabled).collect();
                                selected = 0;
                                scroll = 0;
                                mode = Mode::Import;
                            }
                            KeyCode::Esc | KeyCode::Char('q') => return Ok(McpAction::Close),
                            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                                return Ok(McpAction::Close);
                            }
                            _ => {}
                        },
                        Mode::Tools(_) => match key.code {
                            KeyCode::Esc => mode = Mode::Servers,
                            KeyCode::Up => scroll = scroll.saturating_sub(1),
                            KeyCode::Down => scroll = scroll.saturating_add(1),
                            KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                            KeyCode::PageDown => scroll = scroll.saturating_add(10),
                            KeyCode::Home => scroll = 0,
                            KeyCode::End => scroll = body.len(),
                            KeyCode::Char('q') => return Ok(McpAction::Close),
                            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                                return Ok(McpAction::Close);
                            }
                            _ => {}
                        },
                        Mode::Import => match key.code {
                            KeyCode::Esc => mode = Mode::Servers,
                            KeyCode::Up => selected = selected.saturating_sub(1),
                            KeyCode::Down => {
                                selected = (selected + 1).min(candidates.len().saturating_sub(1))
                            }
                            KeyCode::Char(' ') if !candidates.is_empty() => {
                                if let Some(value) = checked.get_mut(selected) {
                                    *value = !*value;
                                }
                            }
                            KeyCode::Char('a') | KeyCode::Char('а') | KeyCode::Char('ф') => {
                                let all = checked.iter().all(|value| *value);
                                checked.iter_mut().for_each(|value| *value = !all);
                            }
                            KeyCode::Enter => {
                                let chosen: Vec<usize> = checked
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(index, value)| value.then_some(index))
                                    .collect();
                                if chosen.is_empty() {
                                    error = Some(
                                        tr!(
                                            "Отметь хотя бы один сервер",
                                            "Select at least one server"
                                        )
                                        .to_owned(),
                                    );
                                } else {
                                    return Ok(McpAction::Import(chosen));
                                }
                            }
                            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                                return Ok(McpAction::Close);
                            }
                            _ => {}
                        },
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Moved => {
                        self.update_panel_hover(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::ScrollUp => match mode {
                        Mode::Servers => selected = selected.saturating_sub(1),
                        Mode::Tools(_) => scroll = scroll.saturating_sub(3),
                        Mode::Import => selected = selected.saturating_sub(1),
                    },
                    MouseEventKind::ScrollDown => match mode {
                        Mode::Servers => {
                            selected = (selected + 1).min(servers.len().saturating_sub(1));
                        }
                        Mode::Tools(_) => {
                            scroll = (scroll + 3).min(body.len().saturating_sub(panel.visible));
                        }
                        Mode::Import => {
                            selected = (selected + 1).min(candidates.len().saturating_sub(1));
                        }
                    },
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let PanelTarget::Row(row) = click.down(&panel, mouse.column, mouse.row) {
                            match mode {
                                Mode::Servers if row < servers.len() => selected = row,
                                Mode::Import if row / 3 < candidates.len() => selected = row / 3,
                                _ => {}
                            }
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        click.drag(&panel, mouse.column, mouse.row);
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match click.up(&panel, mouse.column, mouse.row) {
                            Some(PanelTarget::Close | PanelTarget::Outside) => match mode {
                                Mode::Servers => return Ok(McpAction::Close),
                                Mode::Tools(_) | Mode::Import => {
                                    mode = Mode::Servers;
                                    scroll = 0;
                                }
                            },
                            Some(PanelTarget::Row(row)) => match mode {
                                Mode::Servers => {
                                    if let Some(server) = servers.get(row) {
                                        selected = row;
                                        if let Some(pending) = server.pending {
                                            return Ok(McpAction::Approve(pending));
                                        }
                                        mode = Mode::Tools(row);
                                        scroll = 0;
                                    }
                                }
                                Mode::Import => {
                                    let idx = row / 3;
                                    if let Some(value) = checked.get_mut(idx) {
                                        selected = idx;
                                        *value = !*value;
                                    }
                                }
                                Mode::Tools(_) => {}
                            },
                            _ => {}
                        }
                    }
                    _ => {}
                },
                Event::Resize(_, _) => click.invalidate(),
                _ => {}
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.leave();
    }
}

impl Screen {
    fn leave(&mut self) -> io::Result<()> {
        if self.headless.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        if self.enhanced_keys {
            let _ = execute!(io::stdout(), crossterm::event::PopKeyboardEnhancementFlags);
        }
        TERMINAL_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
        let display = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            SetAttribute(Attribute::Reset),
            ResetColor,
            LeaveAlternateScreen,
            Show
        );
        display.and(terminal::disable_raw_mode())
    }
}

static TERMINAL_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: std::sync::Once = std::sync::Once::new();

fn restore_terminal() {
    #[cfg(unix)]
    let _ = execute!(io::stdout(), crossterm::event::PopKeyboardEnhancementFlags);
    let _ = execute!(
        io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        SetAttribute(Attribute::Reset),
        ResetColor,
        LeaveAlternateScreen,
        Show
    );
    let _ = terminal::disable_raw_mode();
}

fn install_terminal_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, std::sync::atomic::Ordering::SeqCst) {
                restore_terminal();
            }
            previous(info);
        }));
    });
}

fn enter() -> io::Result<()> {
    TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        Hide,
        EnableBracketedPaste,
        EnableMouseCapture
    )
}

fn ignored_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(KeyEvent {
            kind: KeyEventKind::Release,
            ..
        })
    )
}

/// Recognizes Ctrl+V (or Ctrl+Shift+V) and Shift+Insert after layout normalization,
/// excluding AltGr / Alt chords so European layouts never trigger accidental pastes.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_paste_key_event(key: KeyEvent) -> bool {
    let key = normalize_key(key);
    (key.code == KeyCode::Char('v')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT))
        || (key.code == KeyCode::Insert && key.modifiers == KeyModifiers::SHIFT)
}

/// Composer paste keys also accept Alt+V / Alt+М, which bypasses Windows Terminal's default
/// Ctrl+V interception when the clipboard holds only an image and no text.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_composer_paste_key(key: KeyEvent) -> bool {
    is_paste_key_event(key)
        || (matches!(key.code, KeyCode::Char('v' | 'V' | 'м' | 'М'))
            && key.modifiers == KeyModifiers::ALT)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_paste_key(event: &Event) -> bool {
    let Event::Key(key) = event else {
        return false;
    };
    is_paste_key_event(*key)
}

fn read_ui_event() -> io::Result<Event> {
    loop {
        let event = event::read()?;
        if !ignored_event(&event) {
            return Ok(event);
        }
    }
}

fn canvas_bg() -> Option<Color> {
    (theme::detect_color_depth() != theme::ColorDepth::Ansi16).then(|| theme::palette().bg)
}

fn fill_canvas(out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
    queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    if let Some(bg) = canvas_bg() {
        queue!(out, SetBackgroundColor(bg))?;
        let fill_w = width.saturating_sub(1);
        if fill_w > 0 && height > 0 {
            let spaces = " ".repeat(fill_w);
            queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
            for row in 0..height {
                queue!(out, MoveTo(0, row as u16))?;
                out.write_all(spaces.as_bytes())?;
            }
            return Ok(());
        }
    }
    queue!(out, MoveTo(0, 0), Clear(ClearType::All))
}

fn put_line(out: &mut impl Write, x: usize, y: usize, line: &Line, width: usize) -> io::Result<()> {
    if width == 0 {
        return Ok(());
    }
    let default_bg = canvas_bg();
    queue!(
        out,
        MoveTo(x as u16, y as u16),
        SetAttribute(Attribute::Reset),
        ResetColor
    )?;
    let mut current = Style::plain();
    let mut remaining = width;
    for span in line.spans() {
        if remaining == 0 {
            break;
        }
        let text = clip(&span.text, remaining);
        if text.is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(text.as_str().width());
        let mut style = theme::resolve(span.style);
        if style.bg.is_none() {
            style.bg = default_bg;
        }
        if style != current {
            apply_style(out, style, &mut current)?;
        }
        queue!(out, Print(text))?;
    }
    queue!(out, SetAttribute(Attribute::Reset), ResetColor)
}

fn apply_style(out: &mut impl Write, style: Style, current: &mut Style) -> io::Result<()> {
    if style.reversed != current.reversed {
        queue!(
            out,
            SetAttribute(if style.reversed {
                Attribute::Reverse
            } else {
                Attribute::NoReverse
            })
        )?;
    }
    if style.bold != current.bold {
        queue!(
            out,
            SetAttribute(if style.bold {
                Attribute::Bold
            } else {
                Attribute::NormalIntensity
            })
        )?;
    }
    if style.fg != current.fg {
        queue!(out, SetForegroundColor(style.fg.unwrap_or(Color::Reset)))?;
    }
    if style.bg != current.bg {
        queue!(out, SetBackgroundColor(style.bg.unwrap_or(Color::Reset)))?;
    }
    *current = style;
    Ok(())
}

fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let cell = character.width().unwrap_or(0);
        if used + cell > width {
            break;
        }
        out.push(character);
        used += cell;
    }
    out
}

fn tail_clip(text: &str, width: usize) -> String {
    let mut chars: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in text.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        chars.push(ch);
        used += w;
    }
    chars.into_iter().rev().collect()
}

fn wanted_questions_height(q: &super::questions::Questions, terminal_height: u16) -> u16 {
    let body = if q.is_summary() {
        q.len() + 5
    } else {
        let item = &q.items()[q.tab];
        let has_desc = item.options.iter().any(|o| !o.description.is_empty());
        let opt_rows = if has_desc && terminal_height >= 22 {
            (item.options.len() + 1) * 2
        } else {
            item.options.len() + 1
        };
        opt_rows + 5
    };
    (body as u16 + 2).clamp(7, 15)
}

fn history_hit_id(target: &input::HitTarget) -> u64 {
    match target {
        input::HitTarget::DetailsToggle(k) => 0x10_0000_0000 ^ (k.turn.wrapping_shl(16)) ^ k.op,
        input::HitTarget::ReasoningToggle(k) => 0x20_0000_0000 ^ (k.turn.wrapping_shl(16)) ^ k.op,
        input::HitTarget::ToolsToggle(k) => 0x30_0000_0000 ^ (k.turn.wrapping_shl(16)) ^ k.op,
        input::HitTarget::ToolItemToggle(k) => 0x40_0000_0000 ^ (k.turn.wrapping_shl(16)) ^ k.op,
        input::HitTarget::ScrollLatest => 0x50_0000_0000,
        _ => 0x60_0000_0000,
    }
}

/// Joins status segments with ` · ` and drops the rightmost ones that do not fit.
#[cfg(test)]
fn join_segments(segments: &[Line], width: usize) -> Line {
    let mut line = Line::new();
    for (index, segment) in segments.iter().enumerate() {
        if index == 0 {
            line = segment.truncate(width);
            continue;
        }
        let mut piece = Line::of(" · ", Style::dim());
        piece.extend(segment.clone());
        if line.width().saturating_add(piece.width()) > width {
            break;
        }
        line.extend(piece);
    }
    line
}

fn help_lines(entries: &[super::catalog::Entry]) -> Vec<Line> {
    let mut lines = Vec::new();
    let heading = |text: &str| Line::of(text, Style::brand().bold());
    let row = |name: &str, description: &str| {
        let mut line = Line::new();
        line.push(format!("  {name:<16}"), Style::fg(render::FG));
        line.push(description.to_owned(), Style::dim());
        line
    };
    lines.push(heading(tr!(
        "Подключение и работа",
        "Connection and workflow"
    )));
    for entry in entries {
        lines.push(row(entry.key, entry.hint));
    }
    lines.push(Line::new());
    lines.push(heading(tr!("Файлы и клавиши", "Files and keys")));
    lines.push(row(
        "@путь",
        tr!(
            "приложить текстовый файл или изображение",
            "attach a text file or image"
        ),
    ));
    lines.push(row("Ctrl+P / /", tr!("открыть команды", "open commands")));
    lines.push(row("Enter", tr!("отправить", "send")));
    lines.push(row(
        "Shift/Ctrl+Enter",
        tr!(
            "новая строка (запасной вариант: Ctrl+J)",
            "new line (fallback: Ctrl+J)"
        ),
    ));
    lines.push(row(
        "Tab / Shift+Tab",
        tr!(
            "дополнить команду или выбрать блок подробностей",
            "complete a command or focus a details fold"
        ),
    ));
    lines.push(row(
        "↑ / ↓",
        tr!(
            "история ввода или выбор в меню",
            "input history or menu selection"
        ),
    ));
    lines.push(row(
        "Esc",
        tr!(
            "дважды за 7 с — прервать ответ; один раз — закрыть меню или очистить ввод",
            "twice within 7 s to stop a reply; once to close menus or clear input"
        ),
    ));
    lines.push(row(
        "Alt+D / F2",
        tr!(
            "раскрыть или свернуть блок «Подробности»",
            "expand or collapse the Details block"
        ),
    ));
    lines.push(row(
        "Alt+E / F3",
        tr!(
            "раскрыть или свернуть список инструментов",
            "expand or collapse the tools list"
        ),
    ));
    lines.push(row(
        "Alt+R",
        tr!(
            "показать пояснение рассуждений от провайдера",
            "toggle provider reasoning summary"
        ),
    ));
    lines.push(row(
        "Alt+S / F4",
        tr!("показать или скрыть обзор", "toggle the overview panel"),
    ));
    lines.push(row(
        "Alt+A / F6",
        tr!(
            "открыть режимы доступа (Ask / Approve for me / Full Access)",
            "open Access mode (Ask / Approve for me / Full Access)"
        ),
    ));
    lines.push(row(
        "Alt+Q / F9",
        tr!(
            "вернуть свёрнутую панель вопросов",
            "reopen a minimized questions panel"
        ),
    ));
    lines.push(row(
        "Alt+X / F8",
        tr!(
            "остановить управление окном рабочего стола",
            "stop desktop window control"
        ),
    ));
    lines.push(row("Alt+M", tr!("выбрать модель", "choose model")));
    lines.push(row(
        "Alt+L",
        tr!("выбрать уровень рассуждений", "choose reasoning level"),
    ));
    lines.push(row(
        "PgUp/PgDn",
        tr!("прокрутить историю", "scroll history"),
    ));
    lines.push(row(
        "Shift+↑/↓",
        tr!("прокрутить историю", "scroll history"),
    ));
    lines.push(row(
        tr!("колесо", "wheel"),
        tr!("прокрутить историю", "scroll history"),
    ));
    lines.push(row(
        "Ctrl+A",
        tr!("выделить весь текст в поле ввода", "select all input text"),
    ));
    lines.push(row(
        "Ctrl+V / Alt+V",
        tr!(
            "вставить текст или изображение из буфера (Alt+V работает в Windows Terminal)",
            "paste text or image from clipboard (Alt+V works inside Windows Terminal)"
        ),
    ));
    lines.push(row(
        "Ctrl-C",
        tr!(
            "копировать выделение; иначе очистить ввод",
            "copy selection; otherwise clear the input"
        ),
    ));
    lines.push(row(
        "Ctrl-D",
        tr!("выйти с пустой строкой", "exit from an empty line"),
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_filters_commands_by_prefix() {
        assert_eq!(menu_items("/", false, false).len(), commands().len());
        let filtered = menu_items("/st", false, false);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "/status");
        assert!(
            menu_items("/co", false, false)
                .iter()
                .any(|(name, _)| *name == "/continue")
        );
        assert!(menu_items("/", true, false).is_empty());
        assert!(menu_items("/", false, true).is_empty());
        assert!(menu_items("/help me", false, false).is_empty());
        assert!(menu_items("hello", false, false).is_empty());
        assert!(menu_items("/usr/bin/env", false, false).is_empty());
        assert_eq!(menu_items("draft /per", false, false)[0].0, "/permissions");
    }

    #[test]
    fn tui12_09_picker_preserves_draft_caret_scroll_and_args() -> Result<()> {
        let mut screen = test_screen();
        let dir = tempfile::tempdir()?;
        screen.draft.insert("hello world");
        screen.draft.left();
        screen.draft.left();
        let before_draft = screen.draft.clone();
        screen.scroll = 7;

        // Open picker over non-empty draft via Ctrl+P, filter, close via Esc -> exact state restored
        screen.picker.open_over_draft();
        screen.picker.push_char('t');
        screen.picker.push_char('h');
        assert!(!screen.picker.matches(screen.picker_scope(false)).is_empty());
        let cmd = screen.handle_picker_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            false,
            "m",
            dir.path(),
        )?;
        assert!(cmd.is_none());
        assert!(!screen.picker.open);
        assert_eq!(screen.draft, before_draft);
        assert_eq!(screen.scroll, 7);

        // Fast typing `/model default` via from_slash + Space keeps exact args
        screen.draft.clear();
        screen.picker.open_from_slash();
        for ch in "model".chars() {
            screen.picker.push_char(ch);
        }
        let _ = screen.handle_picker_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            false,
            "m",
            dir.path(),
        )?;
        assert!(!screen.picker.open);
        screen.draft.insert("default");
        assert_eq!(
            screen.draft.slash_command().as_deref(),
            Some("/model default")
        );

        // Slash file path never executes as a slash command
        screen.draft.clear();
        screen.picker.open_from_slash();
        for ch in "usr".chars() {
            screen.picker.push_char(ch);
        }
        let _ = screen.handle_picker_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            false,
            "m",
            dir.path(),
        )?;
        assert!(!screen.picker.open);
        screen.draft.insert("bin/env");
        assert_eq!(screen.draft.plain(), "/usr/bin/env");
        assert_eq!(screen.draft.slash_command(), None);
        Ok(())
    }

    fn test_screen() -> Screen {
        Screen {
            draft: Draft::default(),
            submitted_draft: None,
            saved_draft: None,
            notice: Notice::default(),
            probe_status: None,
            compaction: None,
            scroll: 0,
            scroll_anchor: None,
            details: details::Details::default(),
            commands: std::collections::HashMap::new(),
            commands_version: 0,
            session_key: 1,
            history_actions: Vec::new(),
            history_focus: None,
            last_details_key: None,
            last_summary_key: None,
            queued: None,
            submit_queued: false,
            submitted: Vec::new(),
            nav: None,
            selected: 0,
            menu_closed: false,
            armed: false,
            diagnose: false,
            planning: false,
            header_hidden: true,
            escape: EscapeGate::default(),
            #[cfg(unix)]
            enhanced_keys: false,
            theme: theme::Theme::Neutral,
            appearance: None,
            custom_locale: false,
            tick: 0,
            turn: None,
            stats: Stats::default(),
            cache: None,
            pending_cache: None,
            context_limit: CTX_TOKENS,
            input_limit: CTX_TOKENS.saturating_sub(4096),
            output_limit: 4096,
            input_estimate: None,
            actual_context_tokens: None,
            reasoning: crate::native::Reasoning::Off,
            background: Vec::new(),
            desktop_active: false,
            panel_frame: None,
            viewport: None,
            selection: None,
            layout: layout::Layout::default(),
            hits: input::HitMap::default(),
            focus: input::Focus::Editor,
            picker: picker::Picker::default(),
            pending_questions: None,
            overview_wanted: true,
            overview: overview::OverviewData::default(),
            workspace_fold: overview::WorkspaceFold::Auto,
            chat_tasks_expanded: None,
            explorer_root: std::path::PathBuf::new(),
            explorer_expanded: std::collections::BTreeSet::new(),
            mentions: Vec::new(),
            change_log: crate::native::changes::ChangeLog::default(),
            draft_layout: None,
            caret_pos: (0, 0),
            frame_out: Vec::new(),
            last_model: String::new(),
            last_streaming: false,
            header_rect: None,
            permission_mode: crate::native::permissions::Mode::Ask,
            default_permission_mode: crate::native::permissions::Mode::Auto,
            default_permission_dirty: false,
            reply_metrics: Default::default(),
            dialog_mode: crate::native::permissions::DialogMode::Agent,
            recovery: false,
            temporary: false,
            approval_card: false,
            tab_bar: Vec::new(),
            tab_bar_has_closed: false,
            tab_bar_scroll: 0,
            tab_bar_last_active: 0,
            tab_bar_manual_scroll: false,
            has_background_turns: false,
            hovered_id: None,
            panel_hover: None,
            headless: None,
        }
    }

    #[test]
    fn switching_dialog_modes_during_a_turn_updates_only_the_next_turn() {
        let mut screen = test_screen();
        screen.begin_turn(Instant::now());
        screen.set_dialog_mode(DialogMode::Chat);
        assert_eq!(screen.turn.as_ref().unwrap().mode, DialogMode::Agent);
        let _ = screen.finish_turn();
        screen.begin_turn(Instant::now());
        assert_eq!(screen.turn.as_ref().unwrap().mode, DialogMode::Chat);
        screen.reset_conversation();
        assert_eq!(screen.dialog_mode(), DialogMode::Agent);
    }

    #[test]
    fn starting_a_turn_clears_the_previous_status_notice() {
        let mut screen = test_screen();
        screen.notice("Enter /continue to resume.");
        screen.begin_turn(Instant::now());
        assert!(screen.notice.is_empty());
    }

    #[test]
    fn a_visible_notice_can_follow_a_language_change_without_being_reissued() {
        let mut screen = test_screen();
        screen.localized_notice("Готов.", "Ready.");
        assert_eq!(screen.notice.text_in(false), "Готов.");
        assert_eq!(screen.notice.text_in(true), "Ready.");
        assert_eq!(screen.notice.text_in(false), "Готов.");
    }

    #[test]
    fn tool_turns_count_every_streamed_reply() {
        let mut screen = test_screen();
        screen.begin_turn(Instant::now() - Duration::from_secs(2));
        screen.track("first", "");
        screen.record_reply(100, 10, false, 0.1);
        screen.track("second", "");
        screen.record_reply(200, 20, true, 0.1);
        let _ = screen.finish_turn();
        let receipt = screen.stats.last.as_ref().expect("receipt");
        assert_eq!(receipt.input, 300);
        assert_eq!(receipt.output, 30);
        assert_eq!(receipt.rounds, 2);
        assert!(receipt.duration >= 2.0 && receipt.estimated);
        assert_eq!(screen.stats.turns, 1);
        screen.stage_input("old draft".to_owned());
        screen.set_input_estimate(Some(500));
        screen.reset_conversation();
        screen.paste_prompt(&"draft line\n".repeat(60));
        assert_eq!(screen.draft.chips(), 1);
        assert!(screen.turn.is_none());
        assert_eq!(screen.submit_draft(), "");
        let taken = screen.take_draft().expect("submitted draft");
        assert_eq!(taken.plain().lines().count(), 60);
        assert!(screen.draft.is_empty() && screen.turn.is_none());
        assert!(screen.permission_mode() == crate::native::permissions::Mode::Auto);
        assert!(screen.stats.last.is_none());
        assert_eq!(screen.stats.turns, 0);
        assert_eq!(screen.input_estimate, None);
        assert!(!screen.submit_queued);
        assert!(screen.queued.is_none());
    }

    #[test]
    fn tool_details_follow_the_f2_toggle() {
        let message = Message {
            role: "user".into(),
            content: "Tool result (untrusted file content)\nfn agent() {}".into(),
            reasoning: None,
            ..Default::default()
        };
        let mut details = details::Details::default();
        let cmds = std::collections::HashMap::new();
        let (compact, last_det, _) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        let group_key = last_det.expect("details group key");
        assert!(
            !compact
                .iter()
                .any(|row| row.line.plain_text().contains("fn agent"))
        );

        // F3 opens the tools list; expanding the tool item shows its output; F2 collapses & preserves state.
        details.toggle_tools(group_key);
        let tool_key = crate::native::events::OpKey {
            session: group_key.session,
            turn: group_key.turn,
            op: 1,
        };
        details.toggle_tool(tool_key);
        let (full, _, _) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        assert!(
            full.iter()
                .any(|row| row.line.plain_text().contains("fn agent"))
        );

        details.toggle_group(group_key);
        let (recollapsed, _, _) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        assert!(
            !recollapsed
                .iter()
                .any(|row| row.line.plain_text().contains("fn agent"))
        );
        details.toggle_group(group_key);
        let (reopened, _, _) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        assert!(
            reopened
                .iter()
                .any(|row| row.line.plain_text().contains("fn agent"))
        );
    }

    #[test]
    fn status_segments_drop_from_the_right() {
        let segments = vec![
            Line::of("● model", Style::plain()),
            Line::of("ctx 1/2", Style::plain()),
            Line::of("session 1s", Style::plain()),
        ];
        let line = join_segments(&segments, 14);
        assert!(line.width() <= 14);
        assert!(!line.plain_text().contains("session"));
        let full = join_segments(&segments, 80);
        assert!(full.plain_text().contains("session"));
    }

    #[test]
    fn the_editor_keeps_the_caret_visible_in_a_narrow_box() {
        let mut editor = Editor::from("abcdefghij");
        let (shown, caret) = editor.view(5);
        assert_eq!(shown, "ghij");
        assert_eq!(caret, 4);
        editor.left();
        editor.left();
        let (shown, caret) = editor.view(5);
        assert!(shown.len() <= 5);
        assert!(caret < 5);
        assert_eq!(editor.text(), "abcdefghij");
    }

    #[test]
    fn editing_keys_move_and_delete_around_the_caret() {
        let mut editor = Editor::from("one two");
        editor.kill_word();
        assert_eq!(editor.text(), "one ");
        editor.kill_to_start();
        assert_eq!(editor.text(), "");
        editor.insert("hello world".chars());
        editor.home();
        editor.delete();
        assert_eq!(editor.text(), "ello world");
        for _ in 0..4 {
            editor.right();
        }
        editor.kill_to_end();
        assert_eq!(editor.text(), "ello");
        editor.insert("!".chars());
        assert_eq!(editor.text(), "ello!");
    }

    #[test]
    fn windows_control_characters_are_normalized() {
        let key = normalize_key(KeyEvent::new(
            KeyCode::Char('\u{15}'),
            KeyModifiers::CONTROL,
        ));
        assert_eq!(key.code, KeyCode::Char('u'));
        assert!(key.modifiers.contains(KeyModifiers::CONTROL));
        let plain = normalize_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(plain.code, KeyCode::Char('u'));
        assert!(plain.modifiers.is_empty());
        let cyrillic = normalize_key(KeyEvent::new(KeyCode::Char('с'), KeyModifiers::CONTROL));
        assert_eq!(cyrillic.code, KeyCode::Char('c'));
        let altgr = normalize_key(KeyEvent::new(
            KeyCode::Char('с'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(altgr.code, KeyCode::Char('с'));
    }

    #[test]
    fn enter_modifiers_insert_lines_and_keep_the_caret_visible() {
        for mods in [KeyModifiers::SHIFT, KeyModifiers::CONTROL] {
            assert!(newline_key(KeyEvent::new(KeyCode::Enter, mods)));
        }
        assert!(!newline_key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        )));
        assert!(newline_key(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL
        )));
        let mut editor = Editor::from("/theme界");
        editor.left();
        editor.insert(['\n']);
        assert_eq!(editor.text(), "/theme\n界");
        assert!(!super::super::slash_command(&editor.text()));
        assert_eq!(
            editor.composer(8, 2),
            (vec!["/theme".into(), "界".into()], 1, 0)
        );
        assert_eq!(editor.composer(8, 1).1, 0);
    }

    #[test]
    fn escape_requires_two_presses_before_the_seven_second_deadline() {
        let t = Instant::now();
        let mut gate = EscapeGate::default();
        assert!(!gate.press(t, true));
        assert!(!gate.press(t + Duration::from_secs(1), true));
        gate.held = false;
        assert!(gate.press(t + Duration::from_secs(6), true));
        let mut gate = EscapeGate::default();
        assert!(!gate.press(t, false));
        assert!(!gate.active(t + Duration::from_secs(7)));
        assert!(!gate.press(t + Duration::from_secs(7), false));
        assert!(gate.press(t + Duration::from_secs(8), false));
    }

    #[test]
    fn pasted_newlines_stay_in_the_draft() {
        assert_eq!(paste_text("a\r\nb\tc\x07"), "a\nb c");
    }

    #[test]
    fn ctrl_v_is_a_paste_key_including_the_cyrillic_layout() {
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::CONTROL));
        assert!(is_paste_key(&key(KeyCode::Char('v'))));
        assert!(is_paste_key(&key(KeyCode::Char('м'))));
        assert!(is_paste_key(&Event::Key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ))));
        assert!(!is_paste_key(&Event::Key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        ))));
        assert!(!is_paste_key(&key(KeyCode::Char('c'))));
        assert!(!is_paste_key(&Event::Key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::NONE
        ))));
        assert!(is_paste_key(&Event::Key(KeyEvent::new(
            KeyCode::Insert,
            KeyModifiers::SHIFT
        ))));
        assert!(!is_paste_key(&Event::Key(KeyEvent::new(
            KeyCode::Insert,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ))));
    }

    #[test]
    fn footer_reserves_space_for_context_in_idle_and_streaming_views() {
        let mut screen = test_screen();
        screen.set_limits(128_000, 100_000, 4_000, super::super::Reasoning::Off);
        screen.set_input_estimate(Some(72_000));
        screen.begin_turn(Instant::now());
        let model = "provider / a-model-with-a-very-long-name-that-can-fill-the-whole-footer";
        for streaming in [false, true] {
            for width in [40, 60, 80, 120] {
                let footer = screen.footer(model, width, streaming);
                let text = footer.plain_text();
                assert_eq!(footer.width(), width);
                assert!(text.ends_with("  ctx 72% "));
                assert!(!text.contains(['▰', '▱']));
            }
        }
        screen.stage_input("draft".repeat(500));
        assert_eq!(screen.input_percentage(), Some(72));
        screen.set_limits(128_000, 72_000, 4_000, super::super::Reasoning::Off);
        assert!(
            screen
                .footer(model, 80, false)
                .plain_text()
                .ends_with("100% ")
        );
        screen.set_input_estimate(Some(72_001));
        assert!(
            screen
                .footer(model, 80, false)
                .plain_text()
                .ends_with("100%+ ")
        );
        screen.reset_conversation();
        assert!(screen.footer(model, 80, false).plain_text().ends_with("— "));
    }
    #[test]
    fn reasoning_history_collapses_and_f3_expands() {
        let message = Message {
            role: "assistant".into(),
            content: "answer".into(),
            reasoning: Some("raw hidden chain of thought".into()),
            public_summary: Some("one\ntwo\nthree\nfour".into()),
            ..Default::default()
        };
        let mut details = details::Details::default();
        let cmds = std::collections::HashMap::new();
        let (compact, _, last_sum) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        let summary_key = last_sum.expect("public summary key");
        let compact_text: Vec<String> = compact.iter().map(|row| row.line.plain_text()).collect();
        assert!(!compact_text.iter().any(|line| line.contains("four")));
        assert!(
            !compact_text
                .iter()
                .any(|line| line.contains("raw hidden chain"))
        );

        // Alt+R expands only the provider's explicit public summary, never raw reasoning.
        details.toggle_reasoning(summary_key);
        let (full, _, _) =
            details::render_history(std::slice::from_ref(&message), 60, 1, &details, &cmds, None);
        let full_text: Vec<String> = full.iter().map(|row| row.line.plain_text()).collect();
        assert!(full_text.iter().any(|line| line.contains("four")));
        assert!(
            !full_text
                .iter()
                .any(|line| line.contains("raw hidden chain"))
        );
    }

    #[test]
    fn tui12_07_headless_does_not_activate_terminal() {
        let screen = Screen::headless("check".into());
        assert!(screen.is_headless());
        assert!(!TERMINAL_ACTIVE.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn tui12_14_headless_declines_questions_and_narrow_panel_draws() -> Result<()> {
        let q = crate::native::questions::Questions::parse(&serde_json::json!({"questions":[
            {
                "title": "Очень длинный заголовок вопроса для узкого терминала 40x14",
                "text": "Выбери сборку для локального прогона",
                "options": [
                    {"label": "Релиз", "description": "Быстро работает", "recommended": true},
                    {"label": "Отладка", "description": "Быстрее собирается"}
                ]
            },
            {
                "title": "Платформа",
                "text": "Какая ОС?",
                "options": [{"label": "Windows"}, {"label": "Linux"}]
            }
        ]}))?;
        let mut headless = Screen::headless("task".into());
        let resp = headless.ask_questions(&[], "m", Path::new("."), q.clone())?;
        assert_eq!(resp, serde_json::json!({"cancelled": true}));

        // Exercise draw_questions_panel on both 40x14 and 120x30 (question tab + summary tab)
        let mut screen = test_screen();
        let mut q_summary = q.clone();
        q_summary.switch_tab(q_summary.len());
        for (cols, rows, state) in [
            (40u16, 14u16, q.clone()),
            (120u16, 30u16, q),
            (40u16, 14u16, q_summary.clone()),
            (120u16, 30u16, q_summary),
        ] {
            let wanted = wanted_questions_height(&state, rows);
            let layout = layout::compute_panel_box(cols, rows, true, wanted);
            screen.pending_questions = Some((state, false));
            screen.frame_out.clear();
            screen.hits.begin_frame(true);
            screen.draw_questions_panel(&layout)?;
            assert!(!screen.frame_out.is_empty());
        }
        Ok(())
    }

    #[test]
    fn compaction_banner_formats_running_done_and_compact_rows_without_box_corners() {
        let mut banner = CompactionBanner::start(
            crate::native::compact::Trigger::Auto,
            112_000,
            86,
            50,
            130_000,
            18,
            6,
            2,
        );
        banner.streamed_bytes = 900;
        let (lines2, cancel_span) = Screen::format_compaction_lines(&banner, 4, 84, 2, false);
        assert_eq!(lines2.len(), 2);
        assert!(cancel_span.is_some());
        let txt2 = format!("{}\n{}", lines2[0].plain_text(), lines2[1].plain_text());
        assert!(txt2.contains("86%") && txt2.contains("~50%") && txt2.contains("Esc ×"));
        assert!(!txt2.contains('╭') && !txt2.contains('╰'));

        let (lines1, cancel_span1) = Screen::format_compaction_lines(&banner, 6, 38, 1, true);
        assert_eq!(lines1.len(), 1);
        assert!(cancel_span1.is_some());
        assert!(lines1[0].plain_text().contains("86%"));

        banner.phase = CompactionPhase::Done {
            after_tokens: 31_000,
            after_pct: 24,
        };
        let (done_lines, done_cancel) = Screen::format_compaction_lines(&banner, 8, 84, 2, false);
        assert_eq!(done_lines.len(), 2);
        assert!(done_cancel.is_none());
        let done_txt = format!(
            "{}\n{}",
            done_lines[0].plain_text(),
            done_lines[1].plain_text()
        );
        assert!(done_txt.contains("✓") && done_txt.contains("86%") && done_txt.contains("24%"));

        // On a 1M-context model (1% context), bar STILL fills with real compaction progress (not 1 cell!)
        let mut low_pct = CompactionBanner::start(
            crate::native::compact::Trigger::Manual,
            11_500,
            1,
            1,
            1_000_000,
            43,
            6,
            1,
        );
        low_pct.streamed_bytes = 2_400;
        let (low_lines, _) = Screen::format_compaction_lines(&low_pct, 4, 84, 2, false);
        let row2 = low_lines[1].plain_text();
        assert!(
            !row2.contains("~15%"),
            "must not show upward target: {row2}"
        );
        assert!(
            row2.matches('━').count() >= 8,
            "bar must visibly fill with compaction progress: {row2}"
        );
    }

    #[test]
    fn chat_tasks_dock_caps_large_lists_and_stays_box_free() {
        let make = |n: usize| -> Vec<crate::native::work_plan::StepSummary> {
            (0..n)
                .map(|i| crate::native::work_plan::StepSummary {
                    title: format!("Step {i}"),
                    done: i < 2,
                    active: i == 2,
                    recheck: false,
                })
                .collect()
        };
        // Small list (3 steps) expanded: 4 lines (header + 3 steps), no ╭╰ corners
        let small = make(3);
        let rendered_small = Screen::format_chat_tasks_lines(&small, 84, 4, true, false, false);
        assert_eq!(rendered_small.lines.len(), 4);
        assert!(rendered_small.toggle_span.is_some() && rendered_small.open_span.is_some());
        let txt_small: String = rendered_small
            .lines
            .iter()
            .map(Line::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(txt_small.contains("2/3") && txt_small.contains("Step 2"));
        assert!(!txt_small.contains('╭') && !txt_small.contains('╰'));

        // Large list (9 steps) collapsed to 1 sleek row
        let large = make(9);
        let rendered_1 = Screen::format_chat_tasks_lines(&large, 84, 1, false, false, false);
        assert_eq!(rendered_1.lines.len(), 1);
        let t1 = rendered_1.lines[0].plain_text();
        assert!(t1.contains("2/9") && t1.contains("Step 2") && t1.contains("/tasks"));

        // Large list manually expanded: strictly capped at 5 rows (header + 3 focal steps + "+6 more")
        let rendered_5 = Screen::format_chat_tasks_lines(&large, 84, 5, true, false, false);
        assert_eq!(rendered_5.lines.len(), 5);
        let t5: String = rendered_5
            .lines
            .iter()
            .map(Line::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(t5.contains("Step 2") && (t5.contains("+6") || t5.contains("6")));
    }

    #[test]
    fn large_context_models_never_stay_stuck_at_zero_and_use_actual_round_tokens() {
        let mut screen = test_screen();
        // 1M context window model (like nemotron-3.5): 8.5k tokens must show >= 1%, not 0%!
        screen.set_limits(1_000_000, 991_808, 8_192, super::super::Reasoning::Off);
        screen.set_input_estimate(Some(8_500));
        let (pct, toks, over) = screen.live_context_usage(Path::new("."));
        assert_eq!(pct, Some(1));
        assert_eq!(toks, Some(8_500));
        assert!(!over);

        // Actual provider-reported context tokens supersede a lower byte estimate.
        screen.set_actual_context_tokens(Some(42_000));
        let (pct2, toks2, _) = screen.live_context_usage(Path::new("."));
        assert_eq!(toks2, Some(42_000));
        assert_eq!(pct2, Some(5));
    }

    #[test]
    fn ctrl_a_selects_all_and_replaces_or_clears_in_draft_and_editor() {
        let mut draft = Draft::from_text("hello world");
        draft.select_all();
        assert!(draft.is_all_selected());
        draft.insert("new");
        assert!(!draft.is_all_selected());
        assert_eq!(draft.plain(), "new");

        draft.select_all();
        draft.backspace();
        assert!(draft.is_empty());

        let mut ed = Editor::from("abc def");
        ed.select_all();
        assert!(ed.is_all_selected());
        ed.insert("xyz".chars());
        assert!(!ed.is_all_selected());
        assert_eq!(ed.text(), "xyz");

        ed.select_all();
        ed.left();
        assert!(!ed.is_all_selected());
        ed.select_all();
        ed.delete();
        assert!(ed.is_empty());
    }

    #[test]
    fn composer_paste_keys_include_alt_v_and_reject_altgr() {
        assert!(is_composer_paste_key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::ALT
        )));
        assert!(is_composer_paste_key(KeyEvent::new(
            KeyCode::Char('м'),
            KeyModifiers::ALT
        )));
        assert!(is_composer_paste_key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_composer_paste_key(KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )));
    }
}
