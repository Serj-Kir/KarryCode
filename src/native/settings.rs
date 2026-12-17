use super::{
    State,
    subagents::MAX_SUBAGENTS,
    ui::{Screen, theme::Theme},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(in crate::native) enum ReplyMetricsMode {
    #[default]
    Compact,
    Detailed,
    Full,
    Off,
}

impl ReplyMetricsMode {
    pub const ALL: [Self; 4] = [Self::Compact, Self::Detailed, Self::Full, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => tr!("Компактно", "Compact"),
            Self::Detailed => tr!("Подробно", "Detailed"),
            Self::Full => tr!("Полностью", "Full"),
            Self::Off => tr!("Скрыть", "Off"),
        }
    }

    pub fn menu_item(self) -> String {
        match self {
            Self::Compact => tr!(
                "Компактно · 1.4с · 68 т/с · 1.6k ток",
                "Compact · 1.4s · 68 tok/s · 1.6k tok"
            )
            .into(),
            Self::Detailed => tr!(
                "Подробно · 1.4с · 68 т/с · вх 1.2k · вых 420 · ttft 0.3с",
                "Detailed · 1.4s · 68 tok/s · in 1.2k · out 420 · ttft 0.3s"
            )
            .into(),
            Self::Full => tr!(
                "Полностью · модель · 1.4с · 68 т/с · 1.2k→420 · 3 шага",
                "Full · model · 1.4s · 68 tok/s · 1.2k→420 · 3 steps"
            )
            .into(),
            Self::Off => tr!(
                "Скрыть · не показывать строку под ответом",
                "Off · hide reply metrics"
            )
            .into(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    pub desktop: bool,
    subagents: u8,
    pub provider_limits: BTreeMap<u32, super::subagents::Limit>,
    connection_limits: BTreeMap<u32, u8>,
    pub(super) model_aliases: BTreeMap<String, u32>,
    pub(super) needs_model_key: BTreeSet<u32>,
    pub(super) approved_model_projects: BTreeMap<String, super::model_config::ProjectApproval>,
    pub(super) extensions: Vec<super::extensions::Grant>,
    pub(super) appearance: Option<String>,
    pub(super) custom_locale: bool,
    pub(super) default_permission_mode: super::permissions::Mode,
    pub(super) reply_metrics: ReplyMetricsMode,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            desktop: true,
            subagents: 2,
            provider_limits: BTreeMap::new(),
            connection_limits: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
            needs_model_key: BTreeSet::new(),
            approved_model_projects: BTreeMap::new(),
            extensions: Vec::new(),
            appearance: None,
            custom_locale: true,
            default_permission_mode: super::permissions::Mode::default(),
            reply_metrics: ReplyMetricsMode::default(),
        }
    }
}

impl Settings {
    pub fn delegate_limit(&self, connection: u32) -> u8 {
        let manual = self.manual_limit(connection).unwrap_or(MAX_SUBAGENTS);
        let observed = self
            .provider_limits
            .get(&connection)
            .map_or(MAX_SUBAGENTS, |limit| limit.count.clamp(1, MAX_SUBAGENTS));
        self.subagents.min(manual).min(observed)
    }

    fn manual_limit(&self, connection: u32) -> Option<u8> {
        self.connection_limits
            .get(&connection)
            .map(|count| (*count).clamp(1, MAX_SUBAGENTS))
    }

    pub(super) fn remove_connection(&mut self, connection: u32) {
        self.connection_limits.remove(&connection);
        self.provider_limits.remove(&connection);
        self.needs_model_key.remove(&connection);
        self.model_aliases.retain(|_, id| *id != connection);
    }

    fn policy_label(&self, connection: u32) -> String {
        self.manual_limit(connection)
            .map_or_else(|| tr!("Авто", "Auto").into(), |count| count.to_string())
    }

    fn observed_label(&self, connection: u32) -> String {
        match self.provider_limits.get(&connection) {
            Some(limit) if limit.estimated => trf!("{} (оценка)", "{} (estimate)", limit.count),
            Some(limit) => limit.count.to_string(),
            None => tr!("предел не выявлен", "no cap observed").into(),
        }
    }

    fn edit_connection_limit(&mut self, screen: &mut Screen, connection: u32) -> Result<bool> {
        let policy = self.policy_label(connection);
        let effective = self.delegate_limit(connection);
        let observed = self.observed_label(connection);
        let title = trf!(
            "Параллельные запросы · {policy} · фактически {effective} · {observed}",
            "Parallel requests · {policy} · effective {effective} · {observed}"
        );
        let choices = [
            tr!("Авто", "Auto").into(),
            tr!("Задать лимит", "Set a limit").into(),
            tr!(
                "Сбросить оценку провайдера",
                "Reset the observed provider cap"
            )
            .into(),
        ];
        match screen.choose(&title, &choices)? {
            Some(0) => Ok(self.connection_limits.remove(&connection).is_some()),
            Some(1) => {
                let Some(value) = screen.ask_text(
                    tr!("Параллельные запросы (1–30)", "Parallel requests (1–30)"),
                    false,
                )?
                else {
                    return Ok(false);
                };
                if let Ok(count @ 1..=MAX_SUBAGENTS) = value.trim().parse::<u8>() {
                    return Ok(self.connection_limits.insert(connection, count) != Some(count));
                }
                screen.report(
                    tr!("Неверный лимит", "Invalid limit"),
                    tr!(
                        "Введи целое число от 1 до 30.",
                        "Enter a whole number from 1 to 30."
                    ),
                )?;
                Ok(false)
            }
            Some(2) => Ok(self.provider_limits.remove(&connection).is_some()),
            _ => Ok(false),
        }
    }
}

pub(super) struct MenuContext<'a> {
    pub work: &'a Path,
    pub root: &'a Path,
    pub packs: Option<&'a [(String, super::appearance::Appearance)]>,
    pub connection: Option<u32>,
}

pub(super) fn appearance_menu(
    screen: &mut Screen,
    settings: &mut Settings,
    theme: &mut Theme,
    work: &Path,
    packs: Option<&[(String, super::appearance::Appearance)]>,
) -> Result<bool> {
    let choice = match packs {
        Some(packs) if !packs.is_empty() => {
            super::appearance::choose(screen, packs, settings.appearance.as_deref())?
        }
        _ => Some(None),
    };
    match choice {
        None => Ok(false),
        Some(Some(id)) => {
            let pack = packs
                .unwrap()
                .iter()
                .find(|(name, _)| name == &id)
                .map(|(_, pack)| pack.clone());
            screen.set_appearance(pack, true)?;
            settings.appearance = Some(id);
            settings.custom_locale = true;
            Ok(true)
        }
        Some(None) => {
            let Some(selected) = screen.choose_theme(*theme)? else {
                return Ok(false);
            };
            selected.save(work)?;
            *theme = selected;
            settings.appearance = None;
            screen.set_appearance(None, false)?;
            screen.set_theme(selected);
            Ok(true)
        }
    }
}

pub(super) fn subagents_menu(
    screen: &mut Screen,
    state: &mut State,
    connection: Option<u32>,
) -> Result<bool> {
    let mut changed = false;
    loop {
        let limit_label = trf!(
            "Лимит саб-агентов · {} одновременно",
            "Subagent limit · {} concurrent",
            state.settings.subagents.min(MAX_SUBAGENTS)
        );
        let parallel_label = match connection {
            Some(id) => {
                let policy = state.settings.policy_label(id);
                let effective = state.settings.delegate_limit(id);
                trf!(
                    "Параллельные запросы · {policy} · фактически {effective}",
                    "Parallel requests · {policy} · effective {effective}"
                )
            }
            None => tr!(
                "Параллельные запросы · выбери подключение",
                "Parallel requests · choose a connection"
            )
            .into(),
        };
        let options = [
            limit_label,
            parallel_label,
            tr!(
                "Исследователь · чтение проекта и ссылки на строки",
                "Researcher · read-only codebase research & citations"
            )
            .into(),
            tr!(
                "Ревьюер · независимый поиск дефектов",
                "Reviewer · independent defect review"
            )
            .into(),
        ];
        match screen.choose(tr!("Встроенные саб-агенты", "Built-in subagents"), &options)?
        {
            Some(0) => {
                if let Some(value) = screen.ask_text(
                    tr!(
                        "Саб-агенты одновременно (0–30)",
                        "Concurrent subagents (0–30)"
                    ),
                    false,
                )? {
                    match value.trim().parse::<u8>() {
                        Ok(count) if count <= MAX_SUBAGENTS => {
                            state.settings.subagents = count;
                            changed = true;
                        }
                        _ => screen.report(
                            tr!("Неверный лимит", "Invalid limit"),
                            tr!(
                                "Введи целое число от 0 до 30.",
                                "Enter a whole number from 0 to 30."
                            ),
                        )?,
                    }
                }
            }
            Some(1) => {
                let selected = match connection {
                    Some(id) => Some(id),
                    None if state.connections.is_empty() => {
                        screen.report(
                            tr!("Параллельные запросы", "Parallel requests"),
                            tr!(
                                "Сначала добавь подключение через /provider.",
                                "Add a connection through /provider first."
                            ),
                        )?;
                        None
                    }
                    None => super::models::choose_connection(screen, state)?,
                };
                if let Some(id) = selected {
                    changed |= state.settings.edit_connection_limit(screen, id)?;
                }
            }
            Some(2 | 3) => {
                screen.report(
                    tr!("Встроенные саб-агенты", "Built-in subagents"),
                    tr!(
                        "Исследователь — изучает назначенную тему и указывает файлы и строки.\nРевьюер — независимо ищет дефекты в выбранной области.\n\nПо команде delegate запускается группа задач параллельно в пределах лимита после подтверждения. Доступ только на чтение; без shell, MCP, записи и вложенных агентов.",
                        "Researcher — investigates the assigned question and cites files and lines.\nReviewer — independently looks for defects in the assigned scope.\n\nThe delegate tool runs a group of tasks in parallel up to the configured limit after confirmation. Workers get read-only access; no shell, MCP, writes, or nested agents."
                    ),
                )?;
            }
            _ => return Ok(changed),
        }
    }
}

pub(super) fn menu(
    screen: &mut Screen,
    state: &mut State,
    theme: &mut Theme,
    context: MenuContext<'_>,
    desktop_paused: bool,
    mut redraw_language: impl FnMut(&mut Screen, &State) -> Result<()>,
) -> Result<bool> {
    let mut changed = false;
    let mut resume_desktop = false;
    loop {
        let connection = context.connection;
        let parallel = match connection {
            Some(id) => {
                let policy = state.settings.policy_label(id);
                let effective = state.settings.delegate_limit(id);
                trf!(
                    "Параллельные запросы · {policy} · фактически {effective}",
                    "Parallel requests · {policy} · effective {effective}"
                )
            }
            None => tr!(
                "Параллельные запросы · выбери подключение",
                "Parallel requests · choose a connection"
            )
            .into(),
        };
        let desktop = if !cfg!(windows) {
            tr!("только Windows", "Windows only")
        } else if !state.settings.desktop {
            tr!("выкл.", "off")
        } else if desktop_paused && !resume_desktop {
            tr!("остановлено · возобновить", "paused · resume")
        } else {
            tr!("вкл.", "on")
        };
        let theme_option = if context.packs.is_some_and(|p| !p.is_empty()) {
            tr!("Оформление и темы", "Theme & appearance").into()
        } else {
            tr!("Тема оформления", "Theme").into()
        };
        let metrics_option = trf!(
            "Метрики под ответом · {}",
            "Reply metrics · {}",
            state.settings.reply_metrics.label()
        );
        let options = [
            trf!("Язык · {}", "Language · {}", tr!("Русский", "English")),
            theme_option,
            metrics_option,
            trf!("Рабочий стол · {desktop}", "Desktop control · {desktop}"),
            trf!(
                "Саб-агенты · {} одновременно",
                "Subagents · {} concurrent",
                state.settings.subagents.min(MAX_SUBAGENTS)
            ),
            parallel,
        ];
        match screen.choose(tr!("Настройки агента", "Agent settings"), &options)? {
            Some(0) => {
                let mut choices = vec!["Русский".into(), "English".into()];
                let selected = context
                    .packs
                    .and_then(|packs| {
                        packs
                            .iter()
                            .find(|(id, _)| Some(id) == state.settings.appearance.as_ref())
                    })
                    .map(|(_, pack)| pack);
                if selected.is_some_and(super::appearance::Appearance::has_locale) {
                    choices.push(tr!("Язык пакета", "Pack language").into());
                }
                if let Some(choice) =
                    screen.choose(tr!("Язык интерфейса", "Interface language"), &choices)?
                {
                    if choice < 2 {
                        crate::language::save(
                            context.root,
                            [crate::language::Language::Ru, crate::language::Language::En][choice],
                        )?;
                    }
                    state.settings.custom_locale = choice == 2;
                    screen.set_appearance(selected.cloned(), state.settings.custom_locale)?;
                    changed = true;
                    redraw_language(screen, state)?;
                }
            }
            Some(1) => {
                if appearance_menu(
                    screen,
                    &mut state.settings,
                    theme,
                    context.work,
                    context.packs,
                )? {
                    changed = true;
                    redraw_language(screen, state)?;
                }
            }
            Some(2) => {
                let choices: Vec<String> = ReplyMetricsMode::ALL
                    .iter()
                    .map(|&mode| {
                        let mark = if mode == state.settings.reply_metrics {
                            "● "
                        } else {
                            "○ "
                        };
                        format!("{mark}{}", mode.menu_item())
                    })
                    .collect();
                if let Some(idx) = screen.choose(
                    tr!("Метрики под ответом ИИ", "Reply metrics footer"),
                    &choices,
                )? {
                    let chosen = ReplyMetricsMode::ALL[idx];
                    if chosen != state.settings.reply_metrics {
                        state.settings.reply_metrics = chosen;
                        screen.set_reply_metrics(chosen);
                        changed = true;
                    }
                }
            }
            Some(3) if cfg!(windows) => {
                if state.settings.desktop && desktop_paused && !resume_desktop {
                    resume_desktop = true;
                } else {
                    state.settings.desktop = !state.settings.desktop;
                    resume_desktop = state.settings.desktop;
                    changed = true;
                }
            }
            Some(4) => {
                if let Some(value) = screen.ask_text(
                    tr!(
                        "Саб-агенты одновременно (0–30)",
                        "Concurrent subagents (0–30)"
                    ),
                    false,
                )? {
                    match value.trim().parse::<u8>() {
                        Ok(count) if count <= MAX_SUBAGENTS => {
                            state.settings.subagents = count;
                            changed = true;
                        }
                        _ => screen.report(
                            tr!("Неверный лимит", "Invalid limit"),
                            tr!(
                                "Введи целое число от 0 до 30.",
                                "Enter a whole number from 0 to 30."
                            ),
                        )?,
                    }
                }
            }
            Some(5) => {
                let selected = match connection {
                    Some(id) => Some(id),
                    None if state.connections.is_empty() => {
                        screen.report(
                            tr!("Параллельные запросы", "Parallel requests"),
                            tr!(
                                "Сначала добавь подключение через /provider.",
                                "Add a connection through /provider first."
                            ),
                        )?;
                        None
                    }
                    None => super::models::choose_connection(screen, state)?,
                };
                if let Some(id) = selected {
                    changed |= state.settings.edit_connection_limit(screen, id)?;
                }
            }
            Some(_) => {}
            None => {
                if changed {
                    super::save(context.work, state)?;
                }
                return Ok(resume_desktop);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::subagents::Limit;

    #[test]
    fn old_settings_use_the_global_limit_and_keep_observations() -> Result<()> {
        let settings: Settings = serde_json::from_str(
            r#"{"subagents":24,"provider_limits":{"8":{"count":3,"estimated":true}}}"#,
        )?;
        assert_eq!(settings.manual_limit(8), None);
        assert_eq!(settings.delegate_limit(8), 3);
        assert_eq!(settings.delegate_limit(9), 24);
        Ok(())
    }

    #[test]
    fn manual_limits_are_persisted_for_each_connection_and_capped_by_observations() -> Result<()> {
        let mut settings = Settings {
            subagents: 24,
            connection_limits: BTreeMap::from([(8, 8), (9, 6)]),
            provider_limits: BTreeMap::from([(
                8,
                Limit {
                    count: 3,
                    estimated: true,
                },
            )]),
            ..Settings::default()
        };
        settings = serde_json::from_slice(&serde_json::to_vec(&settings)?)?;
        assert_eq!(settings.delegate_limit(8), 3);
        assert_eq!(settings.delegate_limit(9), 6);
        settings.provider_limits.remove(&8);
        assert_eq!(settings.delegate_limit(8), 8);
        settings.remove_connection(8);
        assert_eq!(settings.delegate_limit(8), 24);
        assert_eq!(settings.delegate_limit(9), 6);
        settings.subagents = 0;
        assert_eq!(settings.delegate_limit(9), 0);
        Ok(())
    }

    #[test]
    fn reply_metrics_setting_and_legacy_receipt_deserialize_cleanly() -> Result<()> {
        let old_settings: Settings = serde_json::from_str(r#"{"desktop":true}"#)?;
        assert_eq!(old_settings.reply_metrics, ReplyMetricsMode::Compact);

        let updated = Settings {
            reply_metrics: ReplyMetricsMode::Full,
            ..Settings::default()
        };
        let rt: Settings = serde_json::from_slice(&serde_json::to_vec(&updated)?)?;
        assert_eq!(rt.reply_metrics, ReplyMetricsMode::Full);

        // Legacy Receipt JSON without cached/reasoning/rounds/model fields must deserialize cleanly.
        let legacy_receipt: crate::native::ui::Receipt = serde_json::from_str(
            r#"{"input":120,"output":45,"estimated":false,"duration":1.2,"speed":37.5,"ttft":0.25}"#,
        )?;
        assert_eq!(legacy_receipt.input, 120);
        assert_eq!(legacy_receipt.output, 45);
        assert_eq!(legacy_receipt.cached, None);
        assert_eq!(legacy_receipt.reasoning, None);
        assert_eq!(legacy_receipt.rounds, 0);
        assert_eq!(legacy_receipt.model, None);
        Ok(())
    }
}
