use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, fmt::Write as _};

const MAX_STEPS: usize = 24;
const MAX_ID_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    #[default]
    Pending,
    InProgress,
    Completed,
    Blocked,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => tr!("Ожидает", "Pending"),
            Self::InProgress => tr!("В работе", "In progress"),
            Self::Completed => tr!("Готово", "Completed"),
            Self::Blocked => tr!("Заблокировано", "Blocked"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Step {
    id: String,
    title: String,
    acceptance: String,
    status: Status,
    evidence: String,
    recheck: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct StepSummary {
    pub title: String,
    pub done: bool,
    pub active: bool,
    pub recheck: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct WorkPlan {
    goal: String,
    constraints: Vec<String>,
    steps: Vec<Step>,
    approved: bool,
}

impl WorkPlan {
    pub fn is_empty(&self) -> bool {
        self.goal.is_empty()
    }

    pub fn goal(&self) -> &str {
        &self.goal
    }

    pub fn step_summaries(&self) -> Vec<StepSummary> {
        self.steps
            .iter()
            .map(|step| StepSummary {
                title: step.title.clone(),
                done: step.status == Status::Completed,
                active: step.status == Status::InProgress,
                recheck: step.recheck,
            })
            .collect()
    }

    pub fn approve(&mut self) {
        self.approved = !self.is_empty();
    }

    pub fn cancel_draft(&mut self) {
        if !self.approved {
            *self = Self::default();
        }
    }

    pub fn recheck(&mut self) {
        for step in &mut self.steps {
            step.recheck = true;
            if step.status == Status::Completed {
                step.status = Status::Pending;
                step.evidence.clear();
            }
        }
    }

    pub fn apply(&mut self, action: &Value, planning: bool) -> Result<String> {
        let op = action["operation"].as_str();
        // If there is no plan yet and the model sends `steps` with titles under `update` (or omits
        // `operation`), treat it as defining the plan instead of failing with missing top-level `id`.
        let define_fallback = matches!(op, Some("update") | None)
            && self.steps.is_empty()
            && !self.approved
            && action["steps"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|item| item["title"].as_str().is_some()));

        if op == Some("define") || define_fallback {
            ensure!(
                !self.approved || planning,
                "{}",
                tr!(
                    "Обнови статусы утверждённого плана или открой /plan для его пересмотра.",
                    "Update the approved plan's steps or use /plan to revise it."
                )
            );
            let raw_steps = action["steps"]
                .as_array()
                .context("Supply 1–24 plan steps in 'steps'")?;
            ensure!(
                (1..=MAX_STEPS).contains(&raw_steps.len()),
                "Supply 1–{MAX_STEPS} plan steps"
            );
            let constraints: Vec<String> = action
                .get("constraints")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()?
                .unwrap_or_default();
            ensure!(
                constraints.len() <= 12 && constraints.iter().all(|value| value.len() <= 500),
                "Plan constraints exceed their limit"
            );
            let mut ids = HashSet::new();
            let mut steps = Vec::with_capacity(raw_steps.len());
            for (idx, item) in raw_steps.iter().enumerate() {
                let title = item["title"]
                    .as_str()
                    .or_else(|| item["name"].as_str())
                    .or_else(|| item["text"].as_str())
                    .unwrap_or("")
                    .trim();
                ensure!(
                    !title.is_empty() && title.len() <= 500,
                    "Each step needs a non-empty title (1–500 bytes)"
                );
                let acceptance = item["acceptance"]
                    .as_str()
                    .or_else(|| item["check"].as_str())
                    .unwrap_or("")
                    .trim();
                ensure!(acceptance.len() <= 1_000, "Step acceptance is too long");
                let raw_id = extract_id(item);
                let id = normalize_step_id(raw_id.as_deref(), idx, &mut ids);
                let status = parse_status(&item["status"])?.unwrap_or(Status::Pending);
                let evidence = extract_evidence(item);
                ensure!(evidence.len() <= 1_000, "Step result is too long");
                if planning {
                    ensure!(
                        status == Status::Pending && evidence.is_empty(),
                        "New plan steps start pending during /plan"
                    );
                }
                steps.push(Step {
                    id,
                    title: title.to_owned(),
                    acceptance: acceptance.to_owned(),
                    status,
                    evidence,
                    recheck: false,
                });
            }
            let goal = match action["goal"].as_str().map(str::trim) {
                Some(g) if !g.is_empty() => {
                    ensure!(g.len() <= 2_000, "goal must contain 1–2000 bytes");
                    g.to_owned()
                }
                _ => steps[0].title.clone(),
            };
            *self = Self {
                goal,
                constraints,
                steps,
                approved: false,
            };
            return Ok(self.render());
        }

        match op {
            Some("update") => {
                ensure!(
                    !planning,
                    "Update execution status after entering coding mode"
                );
                // Batch update if the model passes `steps`/`updates`/`tasks`: [{id, status, evidence}, ...]
                if let Some(batch) = action["steps"]
                    .as_array()
                    .or_else(|| action["updates"].as_array())
                    .or_else(|| action["tasks"].as_array())
                    && extract_id(action).is_none()
                {
                    ensure!(
                        !batch.is_empty(),
                        "Provide step 'id' and 'status', or a non-empty 'steps' array to update"
                    );
                    for item in batch {
                        self.apply_single_update(item, None)?;
                    }
                } else {
                    self.apply_single_update(action, None)?;
                }
            }
            Some("complete" | "finish" | "done") => {
                ensure!(
                    !planning,
                    "Update execution status after entering coding mode"
                );
                if let Some(batch) = action["steps"]
                    .as_array()
                    .or_else(|| action["updates"].as_array())
                    .or_else(|| action["tasks"].as_array())
                    && extract_id(action).is_none()
                {
                    for item in batch {
                        self.apply_single_update(item, Some(Status::Completed))?;
                    }
                } else {
                    self.apply_single_update(action, Some(Status::Completed))?;
                }
            }
            None if action["text"].is_string() && !self.approved && self.steps.is_empty() => {
                let text = field(action, "text", 2_000)?;
                *self = Self {
                    goal: text,
                    ..Self::default()
                };
            }
            None if action["operation"].is_null() && action["text"].is_string() => {
                return Ok(self.render());
            }
            _ => anyhow::bail!("Use plan with operation=define or operation=update"),
        }
        Ok(self.render())
    }

    fn apply_single_update(&mut self, item: &Value, default_status: Option<Status>) -> Result<()> {
        let id = extract_id(item)
            .or_else(|| {
                item["title"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .context(
                "Provide step 'id' for operation=update, or use operation=define with 'goal' and 'steps' to create a task list",
            )?;
        ensure!(
            (1..=500).contains(&id.len()),
            "Step 'id' must contain 1–{MAX_ID_BYTES} bytes"
        );
        let status = parse_status(&item["status"])?
            .or(default_status)
            .context("Provide step 'status' (pending, in_progress, completed, blocked)")?;
        let evidence = extract_evidence(item);
        ensure!(evidence.len() <= 1_000, "Step result is too long");
        if self.approved && matches!(status, Status::Completed | Status::Blocked) {
            ensure!(
                !evidence.is_empty(),
                "Completed and blocked steps need an observed result or a blocker"
            );
        }
        let target_idx = self
            .steps
            .iter()
            .position(|step| step.id == id || step.id.eq_ignore_ascii_case(&id))
            .or_else(|| {
                id.parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1 && n <= self.steps.len())
                    .map(|n| n - 1)
            })
            .or_else(|| {
                let needle = id.to_lowercase();
                self.steps
                    .iter()
                    .position(|step| step.title.to_lowercase() == needle)
            })
            .context("Unknown plan step ID")?;
        let step = &mut self.steps[target_idx];
        step.status = status;
        if !evidence.is_empty() || !matches!(status, Status::Completed | Status::Blocked) {
            step.evidence = evidence;
        }
        step.recheck = false;
        Ok(())
    }

    pub fn render(&self) -> String {
        if self.is_empty() {
            return tr!("В этом чате пока нет плана.", "This chat has no plan yet.").into();
        }
        let mut text = trf!("Цель · {}", "Goal · {}", self.goal);
        for constraint in &self.constraints {
            let _ = write!(text, "\n  · {constraint}");
        }
        for step in &self.steps {
            let _ = write!(
                text,
                "\n\n{} · {} · {}",
                step.id,
                step.status.label(),
                step.title
            );
            if !step.acceptance.is_empty() {
                let _ = write!(text, "\n{} · {}", tr!("Проверка", "Check"), step.acceptance);
            }
            if !step.evidence.is_empty() {
                let _ = write!(text, "\n{}", step.evidence);
            }
            if step.recheck {
                text.push_str(tr!(
                    "\nПроверь после смены папки.",
                    "\nRecheck after the folder change."
                ));
            }
        }
        text
    }

    pub fn prompt(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        serde_json::to_string(self).unwrap_or_default()
    }
}

fn extract_evidence(value: &Value) -> String {
    for key in [
        "evidence", "result", "note", "notes", "summary", "reason", "message",
    ] {
        if let Some(s) = value[key].as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    String::new()
}

fn extract_id(value: &Value) -> Option<String> {
    for key in ["id", "step_id"] {
        match &value[key] {
            Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
            Value::Number(n) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

fn normalize_step_id(raw: Option<&str>, index: usize, used: &mut HashSet<String>) -> String {
    let mut candidate = String::new();
    if let Some(raw) = raw {
        for b in raw.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                candidate.push(b as char);
            } else if matches!(b, b' ' | b'/') && !candidate.ends_with('-') && !candidate.is_empty()
            {
                candidate.push('-');
            }
            if candidate.len() >= MAX_ID_BYTES {
                break;
            }
        }
        while candidate.ends_with('-') {
            candidate.pop();
        }
    }
    if candidate.is_empty() {
        candidate = format!("step-{}", index + 1);
    }
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let mut suffix = 2usize;
    loop {
        let tag = format!("-{suffix}");
        let mut next = candidate.clone();
        next.truncate(MAX_ID_BYTES.saturating_sub(tag.len()));
        next.push_str(&tag);
        if used.insert(next.clone()) {
            return next;
        }
        suffix += 1;
    }
}

fn parse_status(value: &Value) -> Result<Option<Status>> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(raw) = value.as_str() {
        let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        let norm = trimmed.to_lowercase().replace(['-', ' '], "_");
        let parsed = match norm.as_str() {
            "pending" | "todo" | "open" | "not_started" | "ожидает" => Status::Pending,
            "in_progress" | "active" | "working" | "wip" | "running" | "в_работе" => {
                Status::InProgress
            }
            "completed" | "complete" | "done" | "finished" | "готово" | "выполнено" => {
                Status::Completed
            }
            "blocked" | "stuck" | "failed" | "заблокировано" => Status::Blocked,
            _ => anyhow::bail!(
                "Unknown step status '{raw}' (use pending, in_progress, completed, blocked)"
            ),
        };
        return Ok(Some(parsed));
    }
    Ok(Some(serde_json::from_value(value.clone())?))
}

fn field(value: &Value, key: &str, limit: usize) -> Result<String> {
    let text = value[key].as_str().unwrap_or("").trim();
    ensure!(
        (1..=limit).contains(&text.len()),
        "{key} must contain 1–{limit} bytes"
    );
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approval_and_project_change_preserve_the_goal_and_require_fresh_evidence() -> Result<()> {
        let mut plan = WorkPlan::default();
        let draft = json!({"operation":"define","goal":"Ship a site","steps":[
            {"id":"verify","title":"Run the tests","acceptance":"Tests pass"}
        ]});
        plan.apply(&draft, true)?;
        plan.approve();
        assert!(plan.apply(&draft, false).is_err());
        assert!(
            plan.apply(
                &json!({"operation":"update","id":"verify","status":"completed"}),
                false
            )
            .is_err()
        );
        plan.apply(&json!({"operation":"update","id":"verify","status":"completed","evidence":"3 tests passed"}), false)?;
        let mut plan: WorkPlan = serde_json::from_str(&plan.prompt())?;
        assert_eq!(plan.steps[0].status, Status::Completed);
        plan.recheck();
        assert_eq!(plan.goal, "Ship a site");
        assert_eq!(plan.steps[0].status, Status::Pending);
        assert!(plan.steps[0].evidence.is_empty());
        Ok(())
    }

    #[test]
    fn a_text_only_call_keeps_the_steps_it_did_not_define() -> Result<()> {
        let mut plan = WorkPlan::default();
        plan.apply(
            &json!({"operation":"define","goal":"Ship a site","steps":[
                {"id":"verify","title":"Run the tests","acceptance":"Tests pass"}
            ]}),
            true,
        )?;
        plan.apply(&json!({"text":"Reword the goal"}), true)?;
        assert_eq!(plan.goal, "Ship a site");
        assert_eq!(plan.steps.len(), 1);
        Ok(())
    }

    #[test]
    fn flexible_ids_batch_updates_and_update_on_empty_plan_succeed() -> Result<()> {
        let mut plan = WorkPlan::default();
        // Model calls update with steps on an empty plan + long/underscored/numeric/missing IDs
        plan.apply(
            &json!({
                "operation": "update",
                "steps": [
                    {"id": "step_1_very_long_descriptive_identifier_over_24_bytes", "title": "First task", "status": "in_progress"},
                    {"id": 2, "title": "Second task"},
                    {"title": "Third task", "extra_field_ignored": true}
                ]
            }),
            false,
        )?;
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(
            plan.steps[0].id,
            "step_1_very_long_descriptive_identifier_over_24_bytes"
        );
        assert_eq!(plan.steps[0].status, Status::InProgress);
        assert_eq!(plan.steps[1].id, "2");
        assert_eq!(plan.steps[2].id, "step-3");

        // Update by numeric ID + batch update + status alias "done"
        plan.apply(
            &json!({"operation": "update", "id": 2, "status": "in-progress"}),
            false,
        )?;
        assert_eq!(plan.steps[1].status, Status::InProgress);

        plan.apply(
            &json!({
                "operation": "update",
                "steps": [
                    {"id": "step_1_very_long_descriptive_identifier_over_24_bytes", "status": "done", "evidence": "ok"},
                    {"step_id": 3, "status": "in_progress"}
                ]
            }),
            false,
        )?;
        assert_eq!(plan.steps[0].status, Status::Completed);
        assert_eq!(plan.steps[2].status, Status::InProgress);

        // Unapproved ad-hoc task list allows completing steps without evidence & by title
        plan.apply(
            &json!({"operation": "update", "id": "Second task", "status": "completed"}),
            false,
        )?;
        assert_eq!(plan.steps[1].status, Status::Completed);
        Ok(())
    }
}
