use super::{
    layout::{Layout, Rect},
    normalize_key,
};
use crate::native::events::OpKey;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};

/// Tracks a mouse press bound to a specific geometry epoch and hit target ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) struct Press {
    epoch: u64,
    id: u64,
}

impl Press {
    pub(in crate::native) const fn new(epoch: u64, id: u64) -> Self {
        Self { epoch, id }
    }

    pub(in crate::native) const fn release(self, epoch: u64, id: u64, dragged: bool) -> bool {
        !dragged && self.epoch == epoch && self.id == id
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::native) enum Focus {
    #[default]
    Editor,
    Picker,
    Panel,
    History,
    Questions,
    Overview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::native) enum HitTarget {
    Tab(usize),
    CloseTab(usize),
    NewTab,
    RestoreTab,
    TabScroll(i8),
    OverviewToggle,
    OverviewTasks,
    OverviewChanges,
    OverviewFolder,
    OverviewToggleWorkspace,
    OverviewToggleDir(String),
    OverviewAttachDir(String),
    OverviewAttachFile(String),
    OverviewContextMenu { rel: Option<String>, is_dir: bool },
    OverviewContext,
    ComposerAdd,
    ComposerSubmit,
    ChipInspect(usize),
    ChipRemove(usize),
    ModelButton,
    ReasoningButton,
    AccessButton,
    CommandsButton,
    DetailsHint,
    ContextHint,
    DismissNotice,
    RetractQueued,
    CancelCompaction,
    ToggleChatTasks,
    QuestionsBadge,
    QuestionTab(usize),
    QuestionPrev,
    QuestionNext,
    QuestionOption(usize),
    QuestionCollapse,
    QuestionCancel,
    QuestionConfirm,
    PickerItem(usize),
    PickerClose,
    DetailsToggle(OpKey),
    ReasoningToggle(OpKey),
    ToolsToggle(OpKey),
    ToolItemToggle(OpKey),
    ScrollLatest,
    ConfirmAction { key: OpKey, accept: bool },
    PanelItem(usize),
    PanelClose,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::native) enum UiAction {
    StopDesktop,
    ToggleOverview,
    OpenCommands,
    OpenAccess,
    OpenModel,
    OpenReasoning,
    ToggleDetails,
    ToggleTools,
    ToggleReasoningSummary,
    OpenQuestions,
    ClosePicker,
    ScrollHistory(i16),
    ScrollPicker(i16),
    ScrollRail(i16),
    ScrollTabs(i16),
    TabNew,
    TabClose,
    TabRestore,
    TabStep(isize),
    TabSelect(usize),
    ClickComposer { col: u16, row: u16 },
    Resize(u16, u16),
    Hit(HitTarget),
}

#[derive(Clone, Debug)]
struct ActivePress {
    press: Press,
    rect: Rect,
    origin: (u16, u16),
    dragged: bool,
    target: HitTarget,
}

/// Shared hit-map built from the same coordinates as the rendered frame.
#[derive(Clone, Debug, Default)]
pub(in crate::native) struct HitMap {
    epoch: u64,
    regions: Vec<(Rect, u64, HitTarget)>,
    active: Option<ActivePress>,
}

#[allow(dead_code)]
impl HitMap {
    pub(in crate::native) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(in crate::native) fn begin_frame(&mut self, bump_epoch: bool) {
        self.regions.clear();
        if bump_epoch {
            self.epoch = self.epoch.wrapping_add(1);
            self.active = None;
        }
    }

    pub(in crate::native) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active = None;
    }

    pub(in crate::native) fn push(&mut self, rect: Rect, id: u64, target: HitTarget) {
        if !rect.is_empty() {
            self.regions.push((rect, id, target));
        }
    }

    pub(in crate::native) fn hit(&self, col: u16, row: u16) -> Option<(u64, Rect, &HitTarget)> {
        self.regions
            .iter()
            .rev()
            .find(|(rect, _, _)| rect.contains(col, row))
            .map(|(rect, id, target)| (*id, *rect, target))
    }

    pub(in crate::native) fn mouse_down(&mut self, col: u16, row: u16) -> bool {
        self.active = self.hit(col, row).map(|(id, rect, target)| ActivePress {
            press: Press::new(self.epoch, id),
            rect,
            origin: (col, row),
            dragged: false,
            target: target.clone(),
        });
        self.active.is_some()
    }

    pub(in crate::native) fn mouse_drag(&mut self, col: u16, row: u16) {
        let same_control = self.active.as_ref().is_some_and(|active| {
            active.rect.contains(col, row)
                || self
                    .hit(col, row)
                    .is_some_and(|(id, _, _)| id == active.press.id)
        });
        if let Some(active) = &mut self.active {
            // Tolerate 0–1 cell horizontal jitter inside the pressed control in Windows Terminal;
            // mark dragged if pointer leaves the control, changes row, or moves >1 cell.
            if !same_control || row != active.origin.1 || col.abs_diff(active.origin.0) > 1 {
                active.dragged = true;
            }
        }
    }

    pub(in crate::native) fn mouse_up(&mut self, col: u16, row: u16) -> Option<HitTarget> {
        let active = self.active.take()?;
        let (id, _, _) = self.hit(col, row)?;
        active
            .press
            .release(self.epoch, id, active.dragged)
            .then_some(active.target)
    }
}

/// Routes keyboard and mouse events against the active layout and focus priority.
#[allow(dead_code)]
pub(in crate::native) fn route(
    event: Event,
    layout: &Layout,
    focus: &mut Focus,
) -> Option<UiAction> {
    match event {
        Event::Resize(cols, rows) => Some(UiAction::Resize(cols, rows)),
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let key = normalize_key(key);
            // F8 and Alt+X always stop active desktop window control regardless of open panel or focus.
            if key.code == KeyCode::F(8)
                || (matches!(key.code, KeyCode::Char('x' | 'X' | 'ч' | 'Ч'))
                    && key.modifiers == KeyModifiers::ALT)
            {
                return Some(UiAction::StopDesktop);
            }
            match *focus {
                Focus::Picker => match key.code {
                    KeyCode::Esc => {
                        *focus = Focus::Editor;
                        Some(UiAction::ClosePicker)
                    }
                    _ => None,
                },
                Focus::Panel | Focus::Questions => None,
                Focus::Editor | Focus::History | Focus::Overview => match key.code {
                    KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
                        *focus = Focus::Picker;
                        Some(UiAction::OpenCommands)
                    }
                    KeyCode::F(4) => Some(UiAction::ToggleOverview),
                    KeyCode::Char('s' | 'S' | 'ы' | 'Ы') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::ToggleOverview)
                    }
                    KeyCode::F(6) => Some(UiAction::OpenAccess),
                    KeyCode::Char('a' | 'A' | 'ф' | 'Ф') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::OpenAccess)
                    }
                    KeyCode::F(2) => Some(UiAction::ToggleDetails),
                    KeyCode::Char('d' | 'D' | 'в' | 'В') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::ToggleDetails)
                    }
                    KeyCode::F(3) => Some(UiAction::ToggleTools),
                    KeyCode::Char('e' | 'E' | 'у' | 'У') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::ToggleTools)
                    }
                    KeyCode::F(9) => Some(UiAction::OpenQuestions),
                    KeyCode::Char('q' | 'Q' | 'й' | 'Й') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::OpenQuestions)
                    }
                    KeyCode::Char('m' | 'M' | 'ь' | 'Ь') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::OpenModel)
                    }
                    KeyCode::Char('l' | 'L' | 'д' | 'Д') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::OpenReasoning)
                    }
                    KeyCode::Char('r' | 'R' | 'к' | 'К') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::ToggleReasoningSummary)
                    }
                    KeyCode::Char('n' | 'N' | 'т' | 'Т') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabNew)
                    }
                    KeyCode::Char('w' | 'W' | 'ц' | 'Ц') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabClose)
                    }
                    KeyCode::Char('t' | 'T' | 'е' | 'Е') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabRestore)
                    }
                    KeyCode::Left if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabStep(-1))
                    }
                    KeyCode::Right if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabStep(1))
                    }
                    KeyCode::Tab if key.modifiers == KeyModifiers::CONTROL => {
                        Some(UiAction::TabStep(1))
                    }
                    KeyCode::Tab
                        if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
                    {
                        Some(UiAction::TabStep(-1))
                    }
                    KeyCode::BackTab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        Some(UiAction::TabStep(-1))
                    }
                    KeyCode::Char(d @ '1'..='9') if key.modifiers == KeyModifiers::ALT => {
                        Some(UiAction::TabSelect(usize::from(d as u8 - b'1')))
                    }
                    _ => None,
                },
            }
        }
        Event::Mouse(mouse) => {
            let (col, row) = (mouse.column, mouse.row);
            match mouse.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                        -3
                    } else {
                        3
                    };
                    if layout.picker.is_some_and(|r| r.contains(col, row)) {
                        Some(UiAction::ScrollPicker(delta))
                    } else if layout.rail.is_some_and(|r| r.contains(col, row)) {
                        Some(UiAction::ScrollRail(delta))
                    } else if layout.tabs.contains(col, row) {
                        Some(UiAction::ScrollTabs(delta))
                    } else if layout.history.contains(col, row) {
                        Some(UiAction::ScrollHistory(delta))
                    } else {
                        None
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if layout.text.contains(col, row) {
                        *focus = Focus::Editor;
                        Some(UiAction::ClickComposer { col, row })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::ui::layout::compute;
    use crossterm::event::{KeyEvent, MouseEvent};

    #[test]
    fn tui12_07_stale() {
        assert!(!Press::new(1, 7).release(2, 7, false));
        assert!(!Press::new(1, 7).release(1, 8, false));
        assert!(!Press::new(1, 7).release(1, 7, true));
        assert!(Press::new(1, 7).release(1, 7, false));
    }

    #[test]
    fn tui12_07_resize_invalidates_pending_confirm_and_wheel_targets_pointer() {
        let mut hits = HitMap::default();
        let confirm_rect = Rect::new(10, 10, 12, 1);
        let key = OpKey {
            session: 1,
            turn: 2,
            op: 3,
        };
        hits.push(
            confirm_rect,
            42,
            HitTarget::ConfirmAction { key, accept: true },
        );
        assert!(hits.mouse_down(12, 10));
        // Resize before mouse_up bumps epoch and drops active press -> never approves!
        hits.invalidate();
        assert!(hits.mouse_up(12, 10).is_none());

        // Same-epoch click without drag succeeds; dragging cancels click
        assert!(hits.mouse_down(12, 10));
        hits.mouse_drag(15, 10);
        assert!(hits.mouse_up(12, 10).is_none());

        assert!(hits.mouse_down(12, 10));
        assert_eq!(
            hits.mouse_up(12, 10),
            Some(HitTarget::ConfirmAction { key, accept: true })
        );

        // Wheel routes strictly by pointer zone; borders are inert; F8 always stops desktop
        let layout = compute(120, 30, true, 1, 4);
        let mut focus = Focus::Picker;
        let f8 = Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE));
        assert_eq!(route(f8, &layout, &mut focus), Some(UiAction::StopDesktop));

        let picker_wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: layout.picker.unwrap().x + 1,
            row: layout.picker.unwrap().y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            route(picker_wheel, &layout, &mut focus),
            Some(UiAction::ScrollPicker(3))
        );

        let rail_wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: layout.rail.unwrap().x + 1,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            route(rail_wheel, &layout, &mut focus),
            Some(UiAction::ScrollRail(-3))
        );

        // Editor border is inert
        let border_click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: layout.editor.x,
            row: layout.editor.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(route(border_click, &layout, &mut focus), None);

        // Tab shortcuts work in Editor focus and Ctrl+W stays reserved for draft.kill_word()
        focus = Focus::Editor;
        let tabs_wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: layout.tabs.x + 2,
            row: layout.tabs.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            route(tabs_wheel, &layout, &mut focus),
            Some(UiAction::ScrollTabs(3))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabNew)
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabClose)
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabRestore)
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabStep(-1))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabStep(1))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabStep(1))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(
                    KeyCode::BackTab,
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                )),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabStep(-1))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::ALT)),
                &layout,
                &mut focus
            ),
            Some(UiAction::TabSelect(4))
        );
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
                &layout,
                &mut focus
            ),
            None
        );
        // Ergonomic left-hand Alt shortcuts (EN + RU) match F-key aliases
        for (ch, expected) in [
            ('a', UiAction::OpenAccess),
            ('ф', UiAction::OpenAccess),
            ('s', UiAction::ToggleOverview),
            ('ы', UiAction::ToggleOverview),
            ('d', UiAction::ToggleDetails),
            ('в', UiAction::ToggleDetails),
            ('e', UiAction::ToggleTools),
            ('у', UiAction::ToggleTools),
            ('q', UiAction::OpenQuestions),
            ('й', UiAction::OpenQuestions),
            ('x', UiAction::StopDesktop),
            ('ч', UiAction::StopDesktop),
        ] {
            assert_eq!(
                route(
                    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)),
                    &layout,
                    &mut focus
                ),
                Some(expected)
            );
        }
        let mut panel_focus = Focus::Panel;
        assert_eq!(
            route(
                Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
                &layout,
                &mut panel_focus
            ),
            Some(UiAction::StopDesktop)
        );
    }
}
