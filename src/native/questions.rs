//! Editable grouped questions and summary state for `ask_user`.

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

const MAX_QUESTIONS: usize = 12;
const MAX_OPTIONS: usize = 8;
const MAX_TITLE_CHARS: usize = 64;
const MAX_TEXT_CHARS: usize = 400;
const MAX_OPTION_CHARS: usize = 160;
const MAX_CUSTOM_CHARS: usize = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct QuestionOption {
    pub label: String,
    pub description: String,
    pub recommended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct QuestionItem {
    pub title: String,
    pub text: String,
    pub options: Vec<QuestionOption>,
}

/// Interactive state for a multi-question `ask_user` group with an editable Summary tab.
/// Internal indices are 0-based; rendered numbers on screen are 1-based.
#[derive(Clone, Debug)]
pub(in crate::native) struct Questions {
    items: Vec<QuestionItem>,
    answers: Vec<Option<String>>,
    custom_drafts: Vec<String>,
    custom_carets: Vec<usize>,
    selected_rows: Vec<usize>,
    pub tab: usize,
    pub summary_row: usize,
}

impl Questions {
    pub(in crate::native) fn has_group(action: &Value) -> bool {
        action.get("questions").is_some()
    }

    pub(in crate::native) fn parse(action: &Value) -> Result<Self> {
        let obj = action.as_object().ok_or_else(|| {
            anyhow::anyhow!(tr!(
                "Некорректный формат вопросов.",
                "Invalid questions payload."
            ))
        })?;
        // Never mix the legacy single-question format with grouped questions.
        if obj
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || obj
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            bail!(tr!(
                "Нельзя смешивать одиночный вопрос (text/options) с группой questions.",
                "Do not mix legacy single-question fields (text/options) with grouped questions."
            ));
        }
        let raw_items = obj
            .get("questions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "Поле questions должно быть массивом.",
                    "The questions field must be an array."
                ))
            })?;
        ensure!(
            !raw_items.is_empty() && raw_items.len() <= MAX_QUESTIONS,
            tr!(
                "Нужно от 1 до 12 вопросов в группе.",
                "A question group must contain between 1 and 12 questions."
            )
        );
        let mut items = Vec::with_capacity(raw_items.len());
        for (idx, raw) in raw_items.iter().enumerate() {
            let map = raw.as_object().ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "Каждый элемент questions должен быть объектом.",
                    "Each entry in questions must be an object."
                ))
            })?;
            let raw_title = map
                .get("title")
                .and_then(Value::as_str)
                .map(clean_inline)
                .unwrap_or_default();
            let raw_text = map
                .get("text")
                .and_then(Value::as_str)
                .map(clean_inline)
                .unwrap_or_default();
            let title = if raw_title.is_empty() {
                trf!("Вопрос {}", "Question {}", idx + 1)
            } else {
                truncate_chars(&raw_title, MAX_TITLE_CHARS)
            };
            let text = if raw_text.is_empty() {
                title.clone()
            } else {
                truncate_chars(&raw_text, MAX_TEXT_CHARS)
            };
            let mut options = Vec::new();
            if let Some(arr) = map.get("options").and_then(Value::as_array) {
                for opt in arr.iter().take(MAX_OPTIONS) {
                    if let Some(s) = opt.as_str() {
                        let label = truncate_chars(&clean_inline(s), MAX_OPTION_CHARS);
                        if !label.is_empty() {
                            options.push(QuestionOption {
                                label,
                                description: String::new(),
                                recommended: false,
                            });
                        }
                    } else if let Some(o) = opt.as_object() {
                        let label = o
                            .get("label")
                            .and_then(Value::as_str)
                            .map(|s| truncate_chars(&clean_inline(s), MAX_OPTION_CHARS))
                            .unwrap_or_default();
                        if label.is_empty() {
                            continue;
                        }
                        let description = o
                            .get("description")
                            .and_then(Value::as_str)
                            .map(|s| truncate_chars(&clean_inline(s), MAX_OPTION_CHARS))
                            .unwrap_or_default();
                        let recommended = o
                            .get("recommended")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        options.push(QuestionOption {
                            label,
                            description,
                            recommended,
                        });
                    }
                }
            }
            items.push(QuestionItem {
                title,
                text,
                options,
            });
        }
        let n = items.len();
        Ok(Self {
            items,
            answers: vec![None; n],
            custom_drafts: vec![String::new(); n],
            custom_carets: vec![0; n],
            selected_rows: vec![0; n],
            tab: 0,
            summary_row: n, // Confirm button focused by default when arriving at Summary
        })
    }

    pub(in crate::native) fn len(&self) -> usize {
        self.items.len()
    }

    pub(in crate::native) fn items(&self) -> &[QuestionItem] {
        &self.items
    }

    pub(in crate::native) fn answered_count(&self) -> usize {
        self.answers.iter().filter(|a| a.is_some()).count()
    }

    pub(in crate::native) fn answer_of(&self, index: usize) -> Option<&str> {
        self.answers.get(index).and_then(|a| a.as_deref())
    }

    pub(in crate::native) fn is_summary(&self) -> bool {
        self.tab >= self.items.len()
    }

    pub(in crate::native) fn is_complete(&self) -> bool {
        self.answers.iter().all(Option::is_some)
    }

    pub(in crate::native) fn first_unanswered(&self) -> Option<usize> {
        self.answers.iter().position(Option::is_none)
    }

    pub(in crate::native) fn custom_index(&self, q: usize) -> usize {
        self.items.get(q).map_or(0, |item| item.options.len())
    }

    pub(in crate::native) fn row_count(&self, q: usize) -> usize {
        self.custom_index(q) + 1
    }

    pub(in crate::native) fn selected_row(&self, q: usize) -> usize {
        self.selected_rows
            .get(q)
            .copied()
            .unwrap_or(0)
            .min(self.custom_index(q))
    }

    pub(in crate::native) fn set_selected_row(&mut self, q: usize, row: usize) {
        if let Some(slot) = self.selected_rows.get_mut(q) {
            *slot = row.min(self.items[q].options.len());
        }
    }

    pub(in crate::native) fn custom_draft(&self, q: usize) -> &str {
        self.custom_drafts.get(q).map_or("", String::as_str)
    }

    pub(in crate::native) fn push_custom_char(&mut self, q: usize, ch: char) {
        if let Some(draft) = self.custom_drafts.get_mut(q)
            && !ch.is_control()
            && draft.chars().count() < MAX_CUSTOM_CHARS
        {
            let chars_len = draft.chars().count();
            let caret = self.custom_carets.get_mut(q);
            let pos = caret
                .as_deref()
                .copied()
                .unwrap_or(chars_len)
                .min(chars_len);
            let byte_idx = char_to_byte(draft, pos);
            draft.insert(byte_idx, ch);
            if let Some(c) = caret {
                *c = pos + 1;
            }
        }
    }

    pub(in crate::native) fn pop_custom_char(&mut self, q: usize) {
        if let Some(draft) = self.custom_drafts.get_mut(q) {
            let chars_len = draft.chars().count();
            let caret = self.custom_carets.get_mut(q);
            let pos = caret
                .as_deref()
                .copied()
                .unwrap_or(chars_len)
                .min(chars_len);
            if pos > 0 {
                let start = char_to_byte(draft, pos - 1);
                let end = char_to_byte(draft, pos);
                draft.replace_range(start..end, "");
                if let Some(c) = caret {
                    *c = pos - 1;
                }
            }
        }
    }

    pub(in crate::native) fn custom_delete(&mut self, q: usize) {
        if let Some(draft) = self.custom_drafts.get_mut(q) {
            let chars_len = draft.chars().count();
            let pos = self
                .custom_carets
                .get(q)
                .copied()
                .unwrap_or(chars_len)
                .min(chars_len);
            if pos < chars_len {
                let start = char_to_byte(draft, pos);
                let end = char_to_byte(draft, pos + 1);
                draft.replace_range(start..end, "");
            }
        }
    }

    pub(in crate::native) fn custom_left(&mut self, q: usize) {
        if let Some(c) = self.custom_carets.get_mut(q) {
            *c = c.saturating_sub(1);
        }
    }

    pub(in crate::native) fn custom_right(&mut self, q: usize) {
        if let (Some(draft), Some(c)) = (self.custom_drafts.get(q), self.custom_carets.get_mut(q)) {
            *c = (*c + 1).min(draft.chars().count());
        }
    }

    pub(in crate::native) fn custom_home(&mut self, q: usize) {
        if let Some(c) = self.custom_carets.get_mut(q) {
            *c = 0;
        }
    }

    pub(in crate::native) fn custom_end(&mut self, q: usize) {
        if let (Some(draft), Some(c)) = (self.custom_drafts.get(q), self.custom_carets.get_mut(q)) {
            *c = draft.chars().count();
        }
    }

    pub(in crate::native) fn custom_kill_word(&mut self, q: usize) {
        if let Some(draft) = self.custom_drafts.get_mut(q) {
            let chars: Vec<char> = draft.chars().collect();
            let pos = self
                .custom_carets
                .get(q)
                .copied()
                .unwrap_or(chars.len())
                .min(chars.len());
            let mut start = pos;
            while start > 0 && chars[start - 1] == ' ' {
                start -= 1;
            }
            while start > 0 && chars[start - 1] != ' ' {
                start -= 1;
            }
            let b0 = char_to_byte(draft, start);
            let b1 = char_to_byte(draft, pos);
            draft.replace_range(b0..b1, "");
            if let Some(c) = self.custom_carets.get_mut(q) {
                *c = start;
            }
        }
    }

    pub(in crate::native) fn clear_custom_draft(&mut self, q: usize) {
        if let Some(draft) = self.custom_drafts.get_mut(q) {
            draft.clear();
        }
        if let Some(c) = self.custom_carets.get_mut(q) {
            *c = 0;
        }
    }

    /// Records a non-empty trimmed answer for question `index` without altering other answers.
    pub(in crate::native) fn answer(&mut self, index: usize, text: &str) {
        let trimmed = clean_inline(text);
        if trimmed.is_empty() {
            return;
        }
        if let Some(slot) = self.answers.get_mut(index) {
            *slot = Some(truncate_chars(&trimmed, MAX_CUSTOM_CHARS));
        }
    }

    /// Accepts a preset option or the current custom text for question `q` and moves to
    /// the next unanswered question (or Summary once every question is answered).
    /// Returns `true` if a non-empty answer was accepted.
    pub(in crate::native) fn choose_row(&mut self, q: usize, row: usize) -> bool {
        let Some(custom_idx) = self.items.get(q).map(|item| item.options.len()) else {
            return false;
        };
        self.set_selected_row(q, row);
        let text = if row < custom_idx {
            self.items[q].options[row].label.clone()
        } else {
            self.custom_drafts[q].trim().to_owned()
        };
        if text.is_empty() {
            return false;
        }
        self.answer(q, &text);
        self.tab = self.next_target_after(q);
        if self.is_summary() {
            self.summary_row = self.items.len();
        }
        true
    }

    fn next_target_after(&self, current: usize) -> usize {
        for offset in 1..=self.items.len() {
            let idx = (current + offset) % self.items.len();
            if self.answers[idx].is_none() {
                return idx;
            }
        }
        self.items.len()
    }

    pub(in crate::native) fn switch_tab(&mut self, next: usize) {
        let max_tab = self.items.len();
        self.tab = next.min(max_tab);
        if self.tab == max_tab {
            self.summary_row = if self.is_complete() {
                self.items.len()
            } else {
                self.first_unanswered().unwrap_or(0)
            };
        }
    }

    pub(in crate::native) fn step_tab(&mut self, delta: isize) {
        let total = self.items.len() + 1;
        let next = (self.tab as isize + delta).rem_euclid(total as isize) as usize;
        self.switch_tab(next);
    }

    /// Jumps from the Summary tab to edit ONLY question `index`, preserving all other answers.
    pub(in crate::native) fn edit_from_summary(&mut self, index: usize) {
        if index >= self.items.len() {
            return;
        }
        self.tab = index;
        if let Some(existing) = self.answers[index].clone() {
            if let Some(opt_idx) = self.items[index]
                .options
                .iter()
                .position(|o| o.label == existing)
            {
                self.selected_rows[index] = opt_idx;
            } else {
                self.selected_rows[index] = self.items[index].options.len();
                self.custom_drafts[index] = existing;
            }
        }
    }

    pub(in crate::native) fn confirm(&self) -> Result<Value> {
        let mut answers = Vec::with_capacity(self.items.len());
        for (index, slot) in self.answers.iter().enumerate() {
            let Some(answer) = slot.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                bail!(trf!(
                    "Сначала ответь на вопрос {}.",
                    "Answer question {} first.",
                    index + 1
                ));
            };
            answers.push(json!({"index": index, "answer": answer}));
        }
        Ok(json!({"answers": answers}))
    }

    pub(in crate::native) fn cancel(&self) -> Value {
        json!({"cancelled": true})
    }
}

fn clean_inline(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_14_summary() -> anyhow::Result<()> {
        let mut q = Questions::parse(&json!({"questions":[
            {"title":"ОС","text":"Где?","options":[]},
            {"title":"Тесты","text":"Какие?","options":[]}
        ]}))?;
        q.answer(1, "все");
        assert!(q.confirm().is_err());
        q.answer(0, "Win");
        q.answer(0, "Linux");
        assert_eq!(
            q.confirm()?,
            json!({"answers":[
                {"index":0,"answer":"Linux"},{"index":1,"answer":"все"}
            ]})
        );
        assert_eq!(q.cancel(), json!({"cancelled":true}));
        Ok(())
    }

    #[test]
    fn tui12_14_tab_draft_preservation_and_isolated_summary_edits() -> anyhow::Result<()> {
        let mut q = Questions::parse(&json!({"questions":[
            {"title":"Очень длинный заголовок вопроса который не должен ломать верстку","text":"Какая цель?","options":[
                {"label":"Релиз","description":"Оптимизированная сборка","recommended":true},
                {"label":"Отладка","description":"Быстрая сборка"}
            ]},
            {"title":"Платформа","text":"Целевая ОС?","options":[
                {"label":"Windows"},
                {"label":"Linux"}
            ]}
        ]}))?;
        // Empty / whitespace answer must NEVER count as answered
        q.answer(0, "   ");
        assert_eq!(q.answered_count(), 0);
        assert!(q.confirm().is_err());

        // Type custom draft on Q0, Tab to Q1, Shift+Tab back -> custom text preserved!
        q.set_selected_row(0, q.custom_index(0));
        for ch in "профилирование".chars() {
            q.push_custom_char(0, ch);
        }
        q.step_tab(1);
        assert_eq!(q.tab, 1);
        q.step_tab(-1);
        assert_eq!(q.tab, 0);
        assert_eq!(q.custom_draft(0), "профилирование");

        // Accepting custom draft advances to next unanswered Q1
        assert!(q.choose_row(0, q.custom_index(0)));
        assert_eq!(q.tab, 1);
        assert_eq!(q.answer_of(0), Some("профилирование"));
        // Still incomplete -> confirm blocked!
        assert!(q.confirm().is_err());

        // Accepting Q1 advances to Summary tab
        assert!(q.choose_row(1, 0));
        assert!(q.is_summary());
        assert!(q.is_complete());

        // Editing Q0 from Summary modifies ONLY Q0; Q1 stays "Windows"
        q.edit_from_summary(0);
        assert_eq!(q.tab, 0);
        assert!(q.choose_row(0, 0));
        assert!(q.is_summary());
        assert_eq!(
            q.confirm()?,
            json!({"answers":[
                {"index":0,"answer":"Релиз"},
                {"index":1,"answer":"Windows"}
            ]})
        );

        // Mixing legacy fields with grouped questions is rejected
        assert!(
            Questions::parse(&json!({
                "text": "legacy",
                "questions": [{"title": "A", "text": "B", "options": []}]
            }))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn custom_answer_supports_mid_string_cursor_editing() -> anyhow::Result<()> {
        let mut q = Questions::parse(&json!({"questions":[
            {"title":"Note","text":"Enter note","options":[]}
        ]}))?;
        for ch in "hello world".chars() {
            q.push_custom_char(0, ch);
        }
        q.custom_home(0);
        q.custom_right(0);
        q.push_custom_char(0, '!');
        assert_eq!(q.custom_draft(0), "h!ello world");
        q.custom_left(0);
        q.custom_delete(0);
        assert_eq!(q.custom_draft(0), "hello world");
        q.custom_end(0);
        q.custom_kill_word(0);
        assert_eq!(q.custom_draft(0), "hello ");
        Ok(())
    }
}
