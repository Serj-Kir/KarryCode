use super::{
    Message, Protocol, Visual, WireCalls, changes, effort, events, model_config, project_tools, ui,
    work_plan, writes,
};
use anyhow::Result;
use std::{collections::HashSet, ops::Range, path::PathBuf};

/// Generates a non-zero 128-bit session identifier using OS CSPRNG.
pub(in crate::native) fn fresh_id() -> Result<u128> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("getrandom failed for session id: {error}"))?;
    let id = u128::from_be_bytes(bytes);
    Ok(if id == 0 { 1 } else { id })
}

/// Formats a session ID as 32 lowercase hexadecimal characters.
pub(in crate::native) fn format_id(id: u128) -> String {
    format!("{id:032x}")
}

/// Parses a 32-character lowercase hex session ID.
pub(in crate::native) fn parse_id(raw: &str) -> Option<u128> {
    if raw.len() != 32 || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u128::from_str_radix(raw, 16).ok().filter(|&v| v != 0)
}

/// Extracts the parsed persistent session ID from a `Session`.
pub(in crate::native) fn session_id(session: &super::Session) -> Option<u128> {
    session.id.as_deref().and_then(parse_id)
}

/// Assigns unique 32-hex IDs to any sessions missing one or having duplicate/invalid IDs,
/// preserving existing valid unique IDs across reorders. Does not touch disk.
pub(in crate::native) fn assign_ids(sessions: &mut [super::Session]) -> Result<()> {
    let mut seen: HashSet<u128> = HashSet::with_capacity(sessions.len());
    for session in sessions.iter_mut() {
        if let Some(id) = session.id.as_deref().and_then(parse_id)
            && seen.insert(id)
        {
            continue;
        }
        let mut id = fresh_id()?;
        while !seen.insert(id) {
            id = fresh_id()?;
        }
        session.id = Some(format_id(id));
    }
    Ok(())
}

/// Derives a concise tab title from the first ordinary user line (excluding attachment bodies),
/// or falls back to "Новая сессия" / "New session".
pub(in crate::native) fn session_title(history: &[Message]) -> String {
    history
        .iter()
        .find(|msg| msg.role == "user" && !msg.summary && !msg.content.starts_with("Tool result"))
        .and_then(|msg| {
            let src = msg.display.as_deref().unwrap_or(&msg.content);
            src.lines()
                .map(str::trim)
                .find(|line| {
                    !line.is_empty()
                        && !line.starts_with("Attached file:")
                        && !line.starts_with("Pasted text")
                        && !line.starts_with("```")
                })
                .map(ui::sanitize_text)
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| tr!("Новая сессия", "New session").to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct TabBarItem {
    pub title: String,
    pub active: bool,
    pub busy: bool,
    pub asking: bool,
    pub conflict: bool,
    pub done: bool,
    pub temporary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum TabCommand {
    New,
    Switch(usize),
    Close(usize),
    CloseActive,
    Restore,
    Step(isize),
    SelectSlot(usize),
    PollBg,
}

const CONTROL_PREFIX: &str = "\0__tab:";

pub(in crate::native) fn encode_control(cmd: TabCommand) -> String {
    match cmd {
        TabCommand::New => format!("{CONTROL_PREFIX}new"),
        TabCommand::Switch(i) => format!("{CONTROL_PREFIX}switch:{i}"),
        TabCommand::Close(i) => format!("{CONTROL_PREFIX}close:{i}"),
        TabCommand::CloseActive => format!("{CONTROL_PREFIX}close_active"),
        TabCommand::Restore => format!("{CONTROL_PREFIX}restore"),
        TabCommand::Step(d) => format!("{CONTROL_PREFIX}step:{d}"),
        TabCommand::SelectSlot(i) => format!("{CONTROL_PREFIX}slot:{i}"),
        TabCommand::PollBg => format!("{CONTROL_PREFIX}poll_bg"),
    }
}

pub(in crate::native) fn parse_control(input: &str) -> Option<TabCommand> {
    let rest = input.strip_prefix(CONTROL_PREFIX)?;
    if rest == "new" {
        return Some(TabCommand::New);
    }
    if rest == "close_active" {
        return Some(TabCommand::CloseActive);
    }
    if rest == "restore" {
        return Some(TabCommand::Restore);
    }
    if rest == "poll_bg" {
        return Some(TabCommand::PollBg);
    }
    if let Some(n) = rest.strip_prefix("switch:") {
        return n.parse::<usize>().ok().map(TabCommand::Switch);
    }
    if let Some(n) = rest.strip_prefix("close:") {
        return n.parse::<usize>().ok().map(TabCommand::Close);
    }
    if let Some(n) = rest.strip_prefix("step:") {
        return n.parse::<isize>().ok().map(TabCommand::Step);
    }
    if let Some(n) = rest.strip_prefix("slot:") {
        return n.parse::<usize>().ok().map(TabCommand::SelectSlot);
    }
    None
}

/// Ordered open tabs, active pointer, closed restore stack, and busy markers.
#[derive(Clone, Debug, Default)]
pub(in crate::native) struct Tabs {
    order: Vec<u128>,
    active: usize,
    closed: Vec<u128>,
    busy: HashSet<u128>,
    scroll: usize,
}

const MAX_CLOSED_HISTORY: usize = 32;

impl Tabs {
    pub(in crate::native) fn new(initial: u128) -> Self {
        Self {
            order: vec![initial],
            active: 0,
            closed: Vec::new(),
            busy: HashSet::new(),
            scroll: 0,
        }
    }

    pub(in crate::native) fn open(&mut self, session: u128) {
        if let Some(pos) = self.order.iter().position(|&id| id == session) {
            self.active = pos;
            return;
        }
        self.closed.retain(|&id| id != session);
        self.order.push(session);
        self.active = self.order.len() - 1;
    }

    /// Closes an idle tab without deleting its persisted session.
    /// Returns `false` if the tab is currently busy or not open.
    pub(in crate::native) fn close_idle(&mut self, session: u128) -> bool {
        if self.busy.contains(&session) {
            return false;
        }
        self.remove_open(session)
    }

    /// Closes a tab after user explicitly stopped its active work.
    pub(in crate::native) fn close_stopped(&mut self, session: u128) -> bool {
        self.busy.remove(&session);
        self.remove_open(session)
    }

    fn remove_open(&mut self, session: u128) -> bool {
        let Some(pos) = self.order.iter().position(|&id| id == session) else {
            return false;
        };
        self.order.remove(pos);
        self.closed.retain(|&id| id != session);
        self.closed.push(session);
        if self.closed.len() > MAX_CLOSED_HISTORY {
            let overflow = self.closed.len() - MAX_CLOSED_HISTORY;
            self.closed.drain(..overflow);
        }
        if self.order.is_empty() {
            self.active = 0;
            self.scroll = 0;
        } else if pos < self.active || self.active >= self.order.len() {
            self.active = self.active.saturating_sub(1).min(self.order.len() - 1);
        }
        true
    }

    /// Restores the most recently closed tab and activates it.
    pub(in crate::native) fn restore(&mut self) -> Option<u128> {
        while let Some(id) = self.closed.pop() {
            if !self.order.contains(&id) {
                self.order.push(id);
                self.active = self.order.len() - 1;
                return Some(id);
            }
        }
        None
    }

    pub(in crate::native) fn active(&self) -> Option<u128> {
        self.order.get(self.active).copied()
    }

    #[allow(dead_code)]
    pub(in crate::native) fn active_index(&self) -> usize {
        self.active
    }

    pub(in crate::native) fn order(&self) -> &[u128] {
        &self.order
    }

    #[allow(dead_code)]
    pub(in crate::native) fn len(&self) -> usize {
        self.order.len()
    }

    pub(in crate::native) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(in crate::native) fn has_closed(&self) -> bool {
        !self.closed.is_empty()
    }

    pub(in crate::native) fn set_busy(&mut self, session: u128, busy: bool) {
        if busy {
            self.busy.insert(session);
        } else {
            self.busy.remove(&session);
        }
    }

    pub(in crate::native) fn is_busy(&self, session: u128) -> bool {
        self.busy.contains(&session)
    }

    pub(in crate::native) fn switch_index(&mut self, index: usize) -> Option<u128> {
        let id = *self.order.get(index)?;
        self.active = index;
        Some(id)
    }

    pub(in crate::native) fn step(&mut self, delta: isize) -> Option<u128> {
        if self.order.is_empty() {
            return None;
        }
        let len = self.order.len() as isize;
        let next = ((self.active as isize + delta).rem_euclid(len)) as usize;
        self.active = next;
        self.order.get(next).copied()
    }

    #[allow(dead_code)]
    pub(in crate::native) fn visible_window(&mut self, cap: usize) -> Range<usize> {
        let cap = cap.max(1);
        let len = self.order.len();
        if len <= cap {
            self.scroll = 0;
            return 0..len;
        }
        let max_scroll = len.saturating_sub(cap);
        if self.active < self.scroll {
            self.scroll = self.active;
        } else if self.active >= self.scroll + cap {
            self.scroll = self.active + 1 - cap;
        }
        self.scroll = self.scroll.min(max_scroll);
        self.scroll..(self.scroll + cap).min(len)
    }
}

/// Complete isolated state of one conversation tab (non-serializable runtime & draft fields stay
/// in memory only; persisted fields sync to `State.sessions` by `session_id`).
pub(in crate::native) struct TabState {
    pub session_id: u128,
    pub history: Vec<Message>,
    pub directory: PathBuf,
    pub plan: work_plan::WorkPlan,
    pub proposed_plan: Option<String>,
    pub planning: bool,
    pub diagnose: bool,
    pub temporary: bool,
    pub choice: Option<model_config::Choice>,
    pub efforts: effort::Efforts,
    pub wire: WireCalls,
    pub wire_route: Option<(u32, Protocol, String, String)>,
    pub resume_turn: bool,
    pub images: Vec<Visual>,
    pub batch_undo: Option<changes::Batch>,
    pub undo_baseline: Option<writes::Baseline>,
    pub baseline: writes::Baseline,
    pub pending_cd: Option<PathBuf>,
    pub results: project_tools::Results,
    pub authoring: bool,
    pub last_check: Option<String>,
    pub keys: events::KeyGen,
    pub browser_enabled: bool,
    pub ui: ui::TabUiState,
}

impl TabState {
    pub(in crate::native) fn fresh(session_id: u128, directory: PathBuf, temporary: bool) -> Self {
        Self {
            session_id,
            history: Vec::new(),
            directory,
            plan: work_plan::WorkPlan::default(),
            proposed_plan: None,
            planning: false,
            diagnose: false,
            temporary,
            choice: None,
            efforts: effort::Efforts::default(),
            wire: std::collections::BTreeMap::new(),
            wire_route: None,
            resume_turn: false,
            images: Vec::new(),
            batch_undo: None,
            undo_baseline: None,
            baseline: writes::Baseline::default(),
            pending_cd: None,
            results: project_tools::Results::default(),
            authoring: false,
            last_check: None,
            keys: events::KeyGen::for_session(session_id),
            browser_enabled: true,
            ui: ui::TabUiState::fresh(session_id),
        }
    }

    pub(in crate::native) fn from_session(
        session_id: u128,
        session: &super::Session,
        directory: PathBuf,
    ) -> Self {
        let mut ui_state = ui::TabUiState::fresh(session_id);
        ui_state.dialog_mode = session.mode;
        let planning = session.proposal.is_some();
        Self {
            session_id,
            history: session.messages.clone(),
            directory,
            plan: session.plan.clone(),
            proposed_plan: session.proposal.clone(),
            planning,
            diagnose: false,
            temporary: false,
            choice: session.model.clone(),
            efforts: session.efforts.clone(),
            wire: std::collections::BTreeMap::new(),
            wire_route: None,
            resume_turn: false,
            images: Vec::new(),
            batch_undo: None,
            undo_baseline: None,
            baseline: writes::Baseline::default(),
            pending_cd: None,
            results: project_tools::Results::default(),
            authoring: false,
            last_check: None,
            keys: events::KeyGen::for_session(session_id),
            browser_enabled: true,
            ui: ui_state,
        }
    }

    pub(in crate::native) fn with_permission_mode(
        mut self,
        mode: super::permissions::Mode,
    ) -> Self {
        self.ui.permission_mode = mode;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{Session, compact, draft::Draft};
    use std::collections::HashMap;

    #[test]
    fn tui12_15_migrate() -> anyhow::Result<()> {
        let mut s = vec![Session::default(), Session::default()];
        assign_ids(&mut s)?;
        let id = s[0].id.clone().unwrap();
        assert_eq!(id.len(), 32);
        assert_ne!(s[0].id, s[1].id);
        s.swap(0, 1);
        assign_ids(&mut s)?;
        assert_eq!(s[1].id.as_deref(), Some(id.as_str()));
        Ok(())
    }

    #[test]
    fn tui12_15_dedupes_duplicates_and_reads_legacy_json() -> anyhow::Result<()> {
        let legacy = r#"{"project":"proj","portable":false,"messages":[]}"#;
        let s0: Session = serde_json::from_str(legacy)?;
        assert!(s0.id.is_none());
        let dup = "0123456789abcdef0123456789abcdef".to_owned();
        let mut sessions = vec![
            Session {
                id: Some(dup.clone()),
                ..Default::default()
            },
            Session {
                id: Some(dup.clone()),
                ..Default::default()
            },
            Session {
                id: Some("not-a-valid-id".into()),
                ..Default::default()
            },
            s0,
        ];
        assign_ids(&mut sessions)?;
        assert_eq!(sessions[0].id.as_deref(), Some(dup.as_str()));
        let unique: HashSet<_> = sessions.iter().map(|s| s.id.clone().unwrap()).collect();
        assert_eq!(unique.len(), 4);
        for id in &unique {
            assert!(parse_id(id).is_some());
        }
        Ok(())
    }

    #[test]
    fn tui12_15_ten_tabs_drafts_navigation_restore_and_compact() -> anyhow::Result<()> {
        let dir = PathBuf::from(".");
        let mut ids = Vec::new();
        let mut states: HashMap<u128, TabState> = HashMap::new();
        let first_id = fresh_id()?;
        let mut tabs = Tabs::new(first_id);
        ids.push(first_id);
        let mut st0 = TabState::fresh(first_id, dir.clone(), false);
        st0.ui.draft = Draft::from_text("draft zero");
        states.insert(first_id, st0);

        for i in 1..10usize {
            let id = fresh_id()?;
            tabs.open(id);
            let mut st = TabState::fresh(id, dir.clone(), false);
            st.ui.draft = Draft::from_text(&format!("draft #{i} hello world"));
            st.ui.draft.kill_word(); // Ctrl+W kills a word, never closes the tab
            assert_eq!(st.ui.draft.plain(), format!("draft #{i} hello "));
            states.insert(id, st);
            ids.push(id);
        }
        assert_eq!(tabs.len(), 10);
        assert_eq!(tabs.active(), Some(ids[9]));

        // Window keeps active tab visible at narrow width (cap=2) and wide width (cap=4)
        let w_narrow = tabs.visible_window(2);
        assert!(w_narrow.contains(&tabs.active_index()));
        assert_eq!(w_narrow.len(), 2);
        let w_wide = tabs.visible_window(4);
        assert!(w_wide.contains(&tabs.active_index()));

        // Alt+1..9 direct selection + Alt+Left / Alt+Right stepping
        assert_eq!(tabs.switch_index(0), Some(ids[0]));
        assert_eq!(states[&ids[0]].ui.draft.plain(), "draft zero");
        assert_eq!(tabs.step(-1), Some(ids[9]));
        assert_eq!(tabs.step(1), Some(ids[0]));
        assert_eq!(tabs.switch_index(4), Some(ids[4]));
        assert_eq!(states[&ids[4]].ui.draft.plain(), "draft #4 hello ");

        // Busy tab cannot be closed via close_idle
        tabs.set_busy(ids[4], true);
        assert!(!tabs.close_idle(ids[4]));
        assert_eq!(tabs.len(), 10);

        // Idle close + restore preserves exact session ID & draft
        tabs.set_busy(ids[4], false);
        assert!(tabs.close_idle(ids[4]));
        assert_eq!(tabs.len(), 9);
        assert!(tabs.has_closed());
        assert_eq!(tabs.restore(), Some(ids[4]));
        assert_eq!(tabs.active(), Some(ids[4]));
        assert_eq!(states[&ids[4]].ui.draft.plain(), "draft #4 hello ");

        // Opening an already-open session ID activates it instead of duplicating
        tabs.open(ids[2]);
        assert_eq!(tabs.len(), 10);
        assert_eq!(tabs.active(), Some(ids[2]));

        // Compacting history preserves persistent session_id
        let mut session = Session {
            id: Some(format_id(ids[2])),
            messages: vec![
                Message {
                    role: "user".into(),
                    content: "first prompt".into(),
                    ..Default::default()
                },
                Message {
                    role: "assistant".into(),
                    content: "first reply".into(),
                    ..Default::default()
                },
                Message {
                    role: "user".into(),
                    content: "second prompt".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut wire = WireCalls::new();
        let summary = compact::summary_message("brief", Some("first prompt"));
        compact::apply(&mut session.messages, &mut wire, 2, summary);
        assert_eq!(session_id(&session), Some(ids[2]));
        assert_eq!(session_title(&session.messages), "second prompt");

        // Tab title ignores attachment body lines and falls back cleanly
        let attached_msg = Message {
            role: "user".into(),
            content: "Attached file: secret.txt\nbody\nactual question".into(),
            display: Some("check login [src/auth.rs]".into()),
            ..Default::default()
        };
        assert_eq!(session_title(&[attached_msg]), "check login [src/auth.rs]");
        Ok(())
    }
}
