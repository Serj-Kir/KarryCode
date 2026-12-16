use super::{
    input::HitTarget,
    render::{self, Line, Style},
};
use crate::native::{Message, events::OpKey};
use std::collections::HashSet;

type TurnId = (u128, u64);

/// Tracks per-response (`(session, turn)`) and per-tool (`OpKey`) expand/collapse state.
#[derive(Clone, Debug, Default)]
pub(in crate::native) struct Details {
    open_groups: HashSet<TurnId>,
    open_reasoning: HashSet<TurnId>,
    open_tools_section: HashSet<TurnId>,
    open_tools: HashSet<OpKey>,
    auto_opened: HashSet<OpKey>,
    version: u64,
}

impl Details {
    pub(in crate::native) fn version(&self) -> u64 {
        self.version
    }

    /// Auto-expands parent group, tools list, and this tool ONCE for a newly started `OpKey`.
    /// Subsequent events for the same key never reopen a group the user collapsed.
    pub(in crate::native) fn started(&mut self, key: OpKey) {
        if self.auto_opened.insert(key) {
            let turn = (key.session, key.turn);
            self.open_groups.insert(turn);
            self.open_tools_section.insert(turn);
            self.open_tools.insert(key);
            self.version = self.version.wrapping_add(1);
        }
    }

    pub(in crate::native) fn toggle_group(&mut self, key: OpKey) {
        let turn = (key.session, key.turn);
        if !self.open_groups.remove(&turn) {
            self.open_groups.insert(turn);
        }
        self.version = self.version.wrapping_add(1);
    }

    pub(in crate::native) fn toggle_reasoning(&mut self, key: OpKey) {
        let turn = (key.session, key.turn);
        if !self.open_groups.contains(&turn) {
            self.open_groups.insert(turn);
            self.open_reasoning.insert(turn);
        } else if !self.open_reasoning.remove(&turn) {
            self.open_reasoning.insert(turn);
        }
        self.version = self.version.wrapping_add(1);
    }

    pub(in crate::native) fn toggle_tools(&mut self, key: OpKey) {
        let turn = (key.session, key.turn);
        if !self.open_groups.contains(&turn) {
            self.open_groups.insert(turn);
            self.open_tools_section.insert(turn);
        } else if !self.open_tools_section.remove(&turn) {
            self.open_tools_section.insert(turn);
        }
        self.version = self.version.wrapping_add(1);
    }

    pub(in crate::native) fn toggle_tool(&mut self, key: OpKey) {
        let turn = (key.session, key.turn);
        if !self.open_groups.contains(&turn) {
            self.open_groups.insert(turn);
            self.open_tools_section.insert(turn);
            self.open_tools.insert(key);
        } else if !self.open_tools.remove(&key) {
            self.open_tools.insert(key);
        }
        self.version = self.version.wrapping_add(1);
    }

    pub(in crate::native) fn is_open(&self, key: OpKey) -> bool {
        self.open_groups.contains(&(key.session, key.turn))
    }

    pub(in crate::native) fn reasoning_open(&self, key: OpKey) -> bool {
        let turn = (key.session, key.turn);
        self.open_groups.contains(&turn) && self.open_reasoning.contains(&turn)
    }

    pub(in crate::native) fn tools_open(&self, key: OpKey) -> bool {
        let turn = (key.session, key.turn);
        self.open_groups.contains(&turn) && self.open_tools_section.contains(&turn)
    }

    pub(in crate::native) fn tool_open(&self, key: OpKey) -> bool {
        self.open_tools.contains(&key)
    }
}

#[derive(Clone)]
pub(in crate::native) struct HistoryRow {
    pub line: Line,
    pub action: Option<HitTarget>,
    pub message_id: usize,
    pub line_offset: usize,
}

#[derive(Clone, Debug)]
struct ToolEntry {
    key: OpKey,
    name: String,
    target: String,
    output: String,
    is_command: bool,
    failed: bool,
}

/// Renders history into lines with per-response grouped collapsible details,
/// keeping user public summaries isolated from raw reasoning and keeping
/// errors and pending permissions always visible outside collapsed groups.
pub(in crate::native) fn render_history(
    history: &[Message],
    width: usize,
    session_id: u128,
    details: &Details,
    focused: Option<&HitTarget>,
) -> (Vec<HistoryRow>, Option<OpKey>, Option<OpKey>) {
    let mut rows: Vec<HistoryRow> = Vec::new();
    let mut last_details_key: Option<OpKey> = None;
    let mut last_summary_key: Option<OpKey> = None;

    let mut turn_num = 0u64;
    let mut idx = 0usize;

    while idx < history.len() {
        let msg = &history[idx];
        // Compaction summary stays distinct from model's reasoning explanation.
        if msg.summary {
            let turn_key = OpKey {
                session: session_id,
                turn: u64::MAX.saturating_sub(idx as u64),
                op: 0,
            };
            let open = details.is_open(turn_key);
            let target = HitTarget::DetailsToggle(turn_key);
            let is_focused = focused == Some(&target);
            let bg = if is_focused {
                Some(render::CHIP_BG)
            } else {
                None
            };
            let title = tr!(
                "Сводка предыдущей части диалога",
                "Summary of the earlier conversation"
            );
            let glyph = if open { "⌄ " } else { "› " };
            let mut head = Line::of(
                format!("{glyph}{title}"),
                apply_bg(Style::brand().bold(), bg),
            );
            if open {
                rows.push(HistoryRow {
                    line: head,
                    action: Some(target),
                    message_id: idx,
                    line_offset: 0,
                });
                let body = msg
                    .content
                    .split_once("\n\n")
                    .map_or(msg.content.as_str(), |(_, b)| b);
                let mut offset = 1usize;
                for raw in body.lines() {
                    let wrapped =
                        render::wrap(&Line::of(raw, Style::dim()), width.saturating_sub(4));
                    for line in wrapped {
                        let mut prefixed = Line::of("  │ ", Style::dim());
                        prefixed.extend(line);
                        rows.push(HistoryRow {
                            line: prefixed,
                            action: None,
                            message_id: idx,
                            line_offset: offset,
                        });
                        offset += 1;
                    }
                }
            } else {
                head.push("  ·  F2", apply_bg(Style::dim(), bg));
                rows.push(HistoryRow {
                    line: head,
                    action: Some(target),
                    message_id: idx,
                    line_offset: 0,
                });
            }
            rows.push(blank_row(idx));
            last_details_key = Some(turn_key);
            idx += 1;
            continue;
        }

        // User message starts a new response turn.
        if msg.role == "user" && !msg.content.starts_with("Tool result") {
            turn_num += 1;
            let user_text = msg.display.as_deref().unwrap_or(&msg.content);
            for (line_offset, line) in render::user(user_text, width).into_iter().enumerate() {
                rows.push(HistoryRow {
                    line,
                    action: None,
                    message_id: idx,
                    line_offset,
                });
            }
            rows.push(blank_row(idx));
            idx += 1;
            continue;
        }

        // Standalone errors and permission cards ALWAYS render outside collapsed details.
        if msg.role == "error" || msg.role == "permission" {
            let style = if msg.role == "permission" {
                Style::fg(render::WARN).bold()
            } else {
                Style::fg(render::WARN)
            };
            let mut offset = 0usize;
            for raw in msg.content.lines() {
                for line in render::wrap(&Line::of(raw, style), width) {
                    rows.push(HistoryRow {
                        line,
                        action: None,
                        message_id: idx,
                        line_offset: offset,
                    });
                    offset += 1;
                }
            }
            rows.push(blank_row(idx));
            idx += 1;
            continue;
        }

        if msg.role == "event" {
            let mut offset = 0usize;
            for raw in msg.content.lines() {
                for line in render::wrap(&Line::of(raw, Style::dim()), width) {
                    rows.push(HistoryRow {
                        line,
                        action: None,
                        message_id: idx,
                        line_offset: offset,
                    });
                    offset += 1;
                }
            }
            rows.push(blank_row(idx));
            idx += 1;
            continue;
        }

        // Collect a full assistant response block (tool calls, tool results, public summaries, final reply).
        let group_start_msg = idx;
        let current_turn = if turn_num == 0 {
            turn_num = 1;
            1
        } else {
            turn_num
        };
        let turn_key = OpKey {
            session: session_id,
            turn: current_turn,
            op: 0,
        };
        let mut summaries: Vec<String> = Vec::new();
        let mut tools: Vec<ToolEntry> = Vec::new();
        let mut replies: Vec<(usize, bool, String)> = Vec::new();
        let mut duration_secs: Option<f32> = None;
        let mut op_counter = 0u64;

        while idx < history.len() {
            let m = &history[idx];
            if m.summary
                || m.role == "error"
                || m.role == "permission"
                || m.role == "event"
                || (m.role == "user" && !m.content.starts_with("Tool result"))
            {
                break;
            }
            if let Some(receipt) = m.receipt {
                duration_secs = Some(receipt.duration);
            }
            // ONLY explicit provider user summary (`public_summary`), NEVER raw_reasoning!
            if let Some(pub_sum) = m.public_summary.as_deref()
                && !pub_sum.trim().is_empty()
            {
                summaries.push(pub_sum.trim().to_owned());
            }
            if m.content.starts_with("Tool result") {
                let body = m
                    .content
                    .strip_prefix("Tool result")
                    .and_then(|rest| rest.split_once('\n').map(|(_, body)| body))
                    .unwrap_or(&m.content)
                    .trim_start()
                    .to_owned();
                let failed = body.contains("Exit code") && !body.contains("Exit code 0")
                    || body.contains("Код выхода") && !body.contains("Код выхода 0")
                    || body.starts_with("Error:")
                    || body.starts_with("Ошибка");
                if let Some(last_tool) = tools.last_mut()
                    && last_tool.output.is_empty()
                {
                    last_tool.output = body;
                    last_tool.failed = failed;
                } else {
                    op_counter += 1;
                    tools.push(ToolEntry {
                        key: OpKey {
                            session: session_id,
                            turn: current_turn,
                            op: op_counter,
                        },
                        name: tr!("Инструмент", "Tool").to_owned(),
                        target: String::new(),
                        output: body,
                        is_command: false,
                        failed,
                    });
                }
            } else if matches!(m.role.as_str(), "assistant" | "narration" | "interrupted") {
                if let Some(action) = crate::native::parse_action(&m.content) {
                    op_counter += 1;
                    let raw_name = action["action"].as_str().unwrap_or("action");
                    let is_command = matches!(raw_name, "shell" | "run" | "run_task");
                    let target = ["command", "path", "query", "task", "text"]
                        .iter()
                        .find_map(|k| action[*k].as_str())
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(96)
                        .collect::<String>();
                    tools.push(ToolEntry {
                        key: OpKey {
                            session: session_id,
                            turn: current_turn,
                            op: op_counter,
                        },
                        name: tool_label(raw_name).to_owned(),
                        target,
                        output: String::new(),
                        is_command,
                        failed: false,
                    });
                } else if !m.content.is_empty() || m.role == "interrupted" {
                    replies.push((idx, m.role == "interrupted", m.content.clone()));
                }
            }
            idx += 1;
        }

        let has_summary = !summaries.is_empty();
        let has_tools = !tools.is_empty();
        if has_summary || has_tools {
            last_details_key = Some(turn_key);
            if has_summary {
                last_summary_key = Some(turn_key);
            }
            let open = details.is_open(turn_key);
            let target = HitTarget::DetailsToggle(turn_key);
            let is_focused = focused == Some(&target);
            let bg = is_focused.then_some(render::CHIP_BG);

            let mut head = Line::new();
            head.push(
                if open { "⌄ " } else { "› " },
                apply_bg(Style::brand().bold(), bg),
            );
            head.push(
                tr!("Подробности", "Details"),
                apply_bg(Style::brand().bold(), bg),
            );
            let mut meta = Vec::new();
            if let Some(secs) = duration_secs {
                meta.push(format!("{secs:.1}s"));
            }
            if has_tools {
                let n = tools.len();
                let unit = if !crate::language::english() {
                    if n % 10 == 1 && n % 100 != 11 {
                        "действие"
                    } else if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
                        "действия"
                    } else {
                        "действий"
                    }
                } else if n == 1 {
                    "action"
                } else {
                    "actions"
                };
                meta.push(format!("{n} {unit}"));
            }
            if !meta.is_empty() {
                head.push(
                    format!("  {}", meta.join("  ·  ")),
                    apply_bg(Style::dim(), bg),
                );
            }
            let (added, removed) = response_diff_counts(&tools);
            if added > 0 || removed > 0 {
                head.push("  ·  ", apply_bg(Style::dim(), bg));
                if added > 0 {
                    head.push(format!("+{added}"), apply_bg(Style::fg(render::ADD), bg));
                }
                if added > 0 && removed > 0 {
                    head.push(" ", apply_bg(Style::plain(), bg));
                }
                if removed > 0 {
                    head.push(format!("-{removed}"), apply_bg(Style::fg(render::DEL), bg));
                }
            }
            rows.push(HistoryRow {
                line: head,
                action: Some(target),
                message_id: group_start_msg,
                line_offset: 0,
            });

            if open {
                let mut offset = 1usize;
                if has_summary {
                    let r_open = details.reasoning_open(turn_key);
                    let r_target = HitTarget::ReasoningToggle(turn_key);
                    let r_bg = (focused == Some(&r_target)).then_some(render::CHIP_BG);
                    let mut r_head = Line::of("  ", Style::plain());
                    r_head.push(
                        if r_open { "⌄ " } else { "› " },
                        apply_bg(Style::brand(), r_bg),
                    );
                    r_head.push(
                        tr!("Рассуждения", "Reasoning"),
                        apply_bg(Style::brand().bold(), r_bg),
                    );
                    rows.push(HistoryRow {
                        line: r_head,
                        action: Some(r_target),
                        message_id: group_start_msg,
                        line_offset: offset,
                    });
                    offset += 1;
                    if r_open {
                        for block in &summaries {
                            for raw in block.lines() {
                                for line in render::wrap(
                                    &Line::of(raw, Style::dim()),
                                    width.saturating_sub(6),
                                ) {
                                    let mut prefixed = Line::of("    │ ", Style::dim());
                                    prefixed.extend(line);
                                    rows.push(HistoryRow {
                                        line: prefixed,
                                        action: None,
                                        message_id: group_start_msg,
                                        line_offset: offset,
                                    });
                                    offset += 1;
                                }
                            }
                        }
                    }
                }

                if has_tools {
                    let t_open = details.tools_open(turn_key);
                    let t_target = HitTarget::ToolsToggle(turn_key);
                    let t_bg = (focused == Some(&t_target)).then_some(render::CHIP_BG);
                    let mut t_head = Line::of("  ", Style::plain());
                    t_head.push(
                        if t_open { "⌄ " } else { "› " },
                        apply_bg(Style::brand(), t_bg),
                    );
                    t_head.push(
                        trf!("Инструменты  {}", "Tools  {}", tools.len()),
                        apply_bg(Style::brand().bold(), t_bg),
                    );
                    rows.push(HistoryRow {
                        line: t_head,
                        action: Some(t_target),
                        message_id: group_start_msg,
                        line_offset: offset,
                    });
                    offset += 1;
                    if t_open {
                        for tool in &tools {
                            let item_open = details.tool_open(tool.key);
                            let item_target = HitTarget::ToolItemToggle(tool.key);
                            let item_bg =
                                (focused == Some(&item_target)).then_some(render::CHIP_BG);
                            let mut item_line = Line::of("    ", Style::plain());
                            let marker = if item_open { "⌄ " } else { "› " };
                            if tool.is_command {
                                item_line.push(
                                    format!("{marker}$ {}", tool.target),
                                    apply_bg(Style::fg(render::ADD), item_bg),
                                );
                            } else {
                                item_line.push(marker, apply_bg(Style::brand(), item_bg));
                                item_line.push(&tool.name, apply_bg(Style::brand(), item_bg));
                                if !tool.target.is_empty() {
                                    item_line.push("   ", apply_bg(Style::plain(), item_bg));
                                    item_line.push(&tool.target, apply_bg(Style::dim(), item_bg));
                                }
                            }
                            if tool.failed {
                                item_line.push(
                                    tr!("  · ошибка", "  · failed"),
                                    apply_bg(Style::fg(render::WARN), item_bg),
                                );
                            }
                            rows.push(HistoryRow {
                                line: item_line.truncate(width),
                                action: Some(item_target),
                                message_id: group_start_msg,
                                line_offset: offset,
                            });
                            offset += 1;
                            if item_open && !tool.output.is_empty() {
                                for raw in tool.output.lines().take(60) {
                                    let style = if raw.starts_with("Код выхода 0")
                                        || raw.starts_with("Exit code 0")
                                    {
                                        Style::fg(render::ADD)
                                    } else if raw.starts_with("Остановлено")
                                        || raw.starts_with("Stopped")
                                        || raw.starts_with("Код выхода")
                                        || raw.starts_with("Exit code")
                                    {
                                        Style::fg(render::WARN)
                                    } else {
                                        Style::dim()
                                    };
                                    let wrapped = render::wrap(
                                        &Line::of(raw, style),
                                        width.saturating_sub(8),
                                    );
                                    if wrapped.is_empty() {
                                        rows.push(HistoryRow {
                                            line: Line::of("      │", Style::dim()),
                                            action: None,
                                            message_id: group_start_msg,
                                            line_offset: offset,
                                        });
                                        offset += 1;
                                    } else {
                                        for line in wrapped {
                                            let mut prefixed = Line::of("      │ ", Style::dim());
                                            prefixed.extend(line);
                                            rows.push(HistoryRow {
                                                line: prefixed,
                                                action: None,
                                                message_id: group_start_msg,
                                                line_offset: offset,
                                            });
                                            offset += 1;
                                        }
                                    }
                                }
                                if tool.output.lines().nth(60).is_some() {
                                    rows.push(HistoryRow {
                                        line: Line::of("      │ …", Style::dim()),
                                        action: None,
                                        message_id: group_start_msg,
                                        line_offset: offset,
                                    });
                                    offset += 1;
                                }
                            }
                        }
                    }
                }
            }

            // Failed command/tool error summary stays visible even when collapsed!
            if !open {
                for tool in tools.iter().filter(|t| t.failed) {
                    let first_err = tool
                        .output
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("");
                    let mut err_line =
                        Line::of(format!("! {} ", tool.name), Style::fg(render::WARN).bold());
                    if !tool.target.is_empty() {
                        err_line.push(&tool.target, Style::fg(render::WARN));
                        err_line.push(" · ", Style::dim());
                    }
                    err_line.push(first_err, Style::fg(render::WARN));
                    rows.push(HistoryRow {
                        line: err_line.truncate(width),
                        action: Some(HitTarget::ToolItemToggle(tool.key)),
                        message_id: group_start_msg,
                        line_offset: 0,
                    });
                }
            }
        }

        for (reply_idx, interrupted, content) in replies {
            let mut offset = 0usize;
            if interrupted {
                rows.push(HistoryRow {
                    line: Line::of(tr!("Остановлено", "Stopped"), Style::dim()),
                    action: None,
                    message_id: reply_idx,
                    line_offset: offset,
                });
                offset += 1;
            }
            if !content.is_empty() {
                for line in render::assistant(&content, width) {
                    rows.push(HistoryRow {
                        line,
                        action: None,
                        message_id: reply_idx,
                        line_offset: offset,
                    });
                    offset += 1;
                }
            }
        }
        rows.push(blank_row(group_start_msg));
    }

    while rows.last().is_some_and(|r| r.line.is_blank()) {
        rows.pop();
    }
    (rows, last_details_key, last_summary_key)
}

fn blank_row(message_id: usize) -> HistoryRow {
    HistoryRow {
        line: Line::new(),
        action: None,
        message_id,
        line_offset: 0,
    }
}

fn apply_bg(style: Style, bg: Option<crossterm::style::Color>) -> Style {
    match bg {
        Some(c) => style.with_bg(c),
        None => style,
    }
}

fn response_diff_counts(tools: &[ToolEntry]) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for tool in tools {
        if tool.is_command || tool.output.is_empty() {
            continue;
        }
        for line in tool.output.lines() {
            if line.starts_with('+') && !line.starts_with("+++") {
                added += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                removed += 1;
            }
        }
    }
    (added, removed)
}

pub(in crate::native) fn find_anchor(rows: &[HistoryRow], anchor: (usize, usize)) -> Option<usize> {
    if let Some(exact) = rows
        .iter()
        .position(|r| r.message_id == anchor.0 && r.line_offset == anchor.1)
    {
        return Some(exact);
    }
    if let Some(same_msg) = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.message_id == anchor.0)
        .min_by_key(|(_, r)| r.line_offset.abs_diff(anchor.1))
        .map(|(i, _)| i)
    {
        return Some(same_msg);
    }
    rows.iter().position(|r| r.message_id >= anchor.0)
}

fn tool_label(raw: &str) -> &'static str {
    match raw {
        "read" | "read_many" | "read_tool_result" => tr!("Чтение", "Read"),
        "edit" | "create_file" | "apply_changes" | "apply_patch" => tr!("Правка", "Edit"),
        "shell" | "run" | "run_task" => tr!("Команда", "Command"),
        "search" | "glob" | "list" | "stat" => tr!("Поиск", "Search"),
        "web_search" | "web_fetch" => tr!("Веб", "Web"),
        _ => tr!("Действие", "Action"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_12_group() {
        let k = OpKey {
            session: 8,
            turn: 1,
            op: 3,
        };
        let mut d = Details::default();
        assert!(!d.is_open(k));
        d.started(k);
        d.toggle_group(k);
        d.started(k);
        assert!(!d.is_open(k));
        d.toggle_group(k);
        assert!(d.tool_open(k));
        assert!(!d.is_open(OpKey { session: 9, ..k }));
    }

    #[test]
    fn tui12_12_renders_only_public_summary_and_keeps_errors_visible() {
        let history = vec![
            Message {
                role: "user".into(),
                content: "check".into(),
                ..Default::default()
            },
            Message {
                role: "assistant".into(),
                content: "final answer".into(),
                // Internal raw reasoning must NEVER appear as public summary
                reasoning: Some("SECRET_INTERNAL_COT".into()),
                public_summary: None,
                ..Default::default()
            },
            Message {
                role: "error".into(),
                content: "Disk full".into(),
                ..Default::default()
            },
        ];
        let mut d = Details::default();
        let (rows, last_det, last_sum) = render_history(&history, 60, 1, &d, None);
        assert!(last_det.is_none());
        assert!(last_sum.is_none());
        let joined: String = rows
            .iter()
            .map(|r| r.line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("SECRET_INTERNAL_COT"));
        assert!(joined.contains("Disk full"));
        assert!(joined.contains("final answer"));

        // With an explicit public summary, Alt+R (toggle_reasoning) reveals it
        let mut with_summary = history;
        with_summary[1].public_summary = Some("Checked the parser limits.".into());
        let (collapsed, last_det, last_sum) = render_history(&with_summary, 60, 1, &d, None);
        let key = last_det.unwrap();
        assert_eq!(last_sum, Some(key));
        let text_collapsed: String = collapsed
            .iter()
            .map(|r| r.line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text_collapsed.contains("Checked the parser limits."));

        d.toggle_reasoning(key);
        let (expanded, _, _) = render_history(&with_summary, 60, 1, &d, None);
        let text_expanded: String = expanded
            .iter()
            .map(|r| r.line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text_expanded.contains("Checked the parser limits."));
        assert!(!text_expanded.contains("SECRET_INTERNAL_COT"));
    }
}
