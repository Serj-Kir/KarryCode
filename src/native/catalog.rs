#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum ModeScope {
    Normal,
    Plan,
    Recovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum Source {
    Input,
    Streaming,
    Help,
    Panel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) struct Scope {
    pub mode: ModeScope,
    pub source: Source,
    pub allowed: Option<&'static [&'static str]>,
}

impl Scope {
    #[allow(dead_code)]
    pub(in crate::native) const fn normal() -> Self {
        Self {
            mode: ModeScope::Normal,
            source: Source::Input,
            allowed: None,
        }
    }

    pub(in crate::native) const fn recovery() -> Self {
        Self {
            mode: ModeScope::Recovery,
            source: Source::Input,
            allowed: None,
        }
    }

    pub(in crate::native) const fn plan() -> Self {
        Self {
            mode: ModeScope::Plan,
            source: Source::Input,
            allowed: None,
        }
    }

    pub(in crate::native) const fn for_screen(
        recovery: bool,
        planning: bool,
        source: Source,
    ) -> Self {
        let mode = if recovery {
            ModeScope::Recovery
        } else if planning {
            ModeScope::Plan
        } else {
            ModeScope::Normal
        };
        Self {
            mode,
            source,
            allowed: None,
        }
    }

    pub(in crate::native) const fn panel(allowed: &'static [&'static str]) -> Self {
        Self {
            mode: ModeScope::Normal,
            source: Source::Panel,
            allowed: Some(allowed),
        }
    }

    fn allows(self, def: &Def) -> bool {
        if let Some(allowed) = self.allowed
            && !allowed.contains(&def.key)
        {
            return false;
        }
        match self.mode {
            ModeScope::Normal => true,
            ModeScope::Plan => def.plan_allowed,
            ModeScope::Recovery => def.recovery_allowed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) struct Entry {
    pub key: &'static str,
    pub aliases: &'static [&'static str],
    pub category: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub shortcut: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum ArgRule {
    None,
    Free,
    OptionalExact(&'static str),
}

struct Def {
    key: &'static str,
    aliases: &'static [&'static str],
    category_ru: &'static str,
    category_en: &'static str,
    label_ru: &'static str,
    label_en: &'static str,
    hint_ru: &'static str,
    hint_en: &'static str,
    shortcut: Option<&'static str>,
    arg_rule: ArgRule,
    plan_allowed: bool,
    recovery_allowed: bool,
    hidden_in_picker: bool,
}

impl Def {
    fn entry(&self) -> Entry {
        Entry {
            key: self.key,
            aliases: self.aliases,
            category: crate::language::translate(self.category_ru, self.category_en),
            label: crate::language::translate(self.label_ru, self.label_en),
            hint: crate::language::translate(self.hint_ru, self.hint_en),
            shortcut: self.shortcut,
        }
    }

    fn accepts_arg(&self, arg: &str) -> bool {
        match self.arg_rule {
            ArgRule::None => arg.is_empty(),
            ArgRule::Free => true,
            ArgRule::OptionalExact(expected) => {
                arg.is_empty() || arg.eq_ignore_ascii_case(expected)
            }
        }
    }

    fn matches_text(&self, needle: &str) -> bool {
        [
            self.category_ru,
            self.category_en,
            self.label_ru,
            self.label_en,
            self.hint_ru,
            self.hint_en,
        ]
        .iter()
        .any(|field| field.to_lowercase().contains(needle))
    }
}

const DEFS: &[Def] = &[
    Def {
        key: "/model",
        aliases: &["/models"],
        category_ru: "Модель",
        category_en: "Model",
        label_ru: "Модель",
        label_en: "Model",
        hint_ru: "Модели: выбрать, добавить, настроить",
        hint_en: "Models: select, add, configure",
        shortcut: Some("Alt+M"),
        arg_rule: ArgRule::OptionalExact("default"),
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/reasoning",
        aliases: &[],
        category_ru: "Модель",
        category_en: "Model",
        label_ru: "Уровень рассуждений",
        label_en: "Reasoning level",
        hint_ru: "Уровень рассуждений модели",
        hint_en: "Model reasoning level",
        shortcut: Some("Alt+L"),
        arg_rule: ArgRule::Free,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/permissions",
        aliases: &[],
        category_ru: "Доступ",
        category_en: "Access",
        label_ru: "Режим и доступ",
        label_en: "Access mode",
        hint_ru: "Режим диалога и права доступа",
        hint_en: "Conversation mode and access rights",
        shortcut: Some("Alt+A"),
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/sessions",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Сессии",
        label_en: "Sessions",
        hint_ru: "Сохранённые диалоги этого проекта",
        hint_en: "Saved conversations for this project",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/new",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Новая сессия",
        label_en: "New session",
        hint_ru: "Начать новый сохраняемый диалог",
        hint_en: "Start a new saved conversation",
        shortcut: Some("Alt+N"),
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/compact",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Сжать контекст",
        label_en: "Compact context",
        hint_ru: "Сжать старую часть диалога в сводку",
        hint_en: "Summarize older messages to free context",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/status",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Статус",
        label_en: "Status",
        hint_ru: "Модель, токены, скорость, время сеанса",
        hint_en: "Model, tokens, speed, session time",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/plan",
        aliases: &[],
        category_ru: "Работа",
        category_en: "Workflow",
        label_ru: "Подготовить план",
        label_en: "Prepare plan",
        hint_ru: "Подготовить план без правок",
        hint_en: "Prepare a plan without editing",
        shortcut: None,
        arg_rule: ArgRule::OptionalExact("cancel"),
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/code",
        aliases: &[],
        category_ru: "Работа",
        category_en: "Workflow",
        label_ru: "К изменениям",
        label_en: "Code mode",
        hint_ru: "Правки и команды после подтверждения",
        hint_en: "Reviewed edits and approved commands",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/diagnose",
        aliases: &[],
        category_ru: "Работа",
        category_en: "Workflow",
        label_ru: "Найти причину",
        label_en: "Diagnose",
        hint_ru: "Чтение проекта и поиск причины",
        hint_en: "Read the project and investigate",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/tasks",
        aliases: &[],
        category_ru: "Работа",
        category_en: "Workflow",
        label_ru: "Задачи",
        label_en: "Tasks",
        hint_ru: "План и ход работы",
        hint_en: "Plan and task progress",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/undo",
        aliases: &[],
        category_ru: "Работа",
        category_en: "Workflow",
        label_ru: "Отменить правку",
        label_en: "Undo edit",
        hint_ru: "Отменить последнюю правку",
        hint_en: "Revert the last applied edit",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/cd",
        aliases: &[],
        category_ru: "Проект",
        category_en: "Project",
        label_ru: "Папка проекта",
        label_en: "Project folder",
        hint_ru: "Сменить папку проекта",
        hint_en: "Change project folder",
        shortcut: None,
        arg_rule: ArgRule::Free,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/skills",
        aliases: &[],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Скиллы",
        label_en: "Skills",
        hint_ru: "Скиллы: список и инструкции",
        hint_en: "Skills: list and instructions",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/mcp",
        aliases: &[],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Серверы MCP",
        label_en: "MCP servers",
        hint_ru: "MCP-серверы: статус, инструменты, импорт",
        hint_en: "MCP servers: status, tools, import",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/search",
        aliases: &["/web"],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Поиск в интернете",
        label_en: "Web search",
        hint_ru: "Поиск в интернете",
        hint_en: "Search the web",
        shortcut: None,
        arg_rule: ArgRule::Free,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/browser",
        aliases: &[],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Браузер",
        label_en: "Browser",
        hint_ru: "Скрытый браузер для предпросмотра",
        hint_en: "Hidden browser for previews",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/agents",
        aliases: &[],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Субагенты",
        label_en: "Subagents",
        hint_ru: "Встроенные саб-агенты и лимиты",
        hint_en: "Built-in subagents and limits",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/tools",
        aliases: &[],
        category_ru: "Инструменты",
        category_en: "Tools",
        label_ru: "Доступные инструменты",
        label_en: "Available tools",
        hint_ru: "Список активных инструментов",
        hint_en: "Active tools overview",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/setting",
        aliases: &["/settings"],
        category_ru: "Настройки",
        category_en: "Settings",
        label_ru: "Настройки",
        label_en: "Settings",
        hint_ru: "Язык, оформление, рабочий стол, лимиты",
        hint_en: "Language, appearance, desktop, limits",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/theme",
        aliases: &[],
        category_ru: "Вид",
        category_en: "Appearance",
        label_ru: "Тема оформления",
        label_en: "Theme",
        hint_ru: "Тема и пакеты оформления",
        hint_en: "Theme and appearance packs",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/provider",
        aliases: &["/providers"],
        category_ru: "Модель",
        category_en: "Model",
        label_ru: "Подключения",
        label_en: "Connections",
        hint_ru: "Подключения к провайдерам",
        hint_en: "Provider connections",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/config",
        aliases: &[],
        category_ru: "Модель",
        category_en: "Model",
        label_ru: "Настройки моделей",
        label_en: "Model configuration",
        hint_ru: "Конфиги моделей профиля и проекта",
        hint_en: "Profile and project model configs",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/extensions",
        aliases: &[],
        category_ru: "Расширения",
        category_en: "Extensions",
        label_ru: "Расширения",
        label_en: "Extensions",
        hint_ru: "Управлять расширениями",
        hint_en: "Manage extensions",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/creator",
        aliases: &[],
        category_ru: "Расширения",
        category_en: "Extensions",
        label_ru: "Создать расширение",
        label_en: "Author extensions",
        hint_ru: "Создавать инструменты и темы",
        hint_en: "Author custom tools and themes",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/panels",
        aliases: &[],
        category_ru: "Расширения",
        category_en: "Extensions",
        label_ru: "Панели",
        label_en: "Panels",
        hint_ru: "Пользовательские панели расширений",
        hint_en: "Custom extension panels",
        shortcut: None,
        arg_rule: ArgRule::Free,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/project",
        aliases: &[],
        category_ru: "Проект",
        category_en: "Project",
        label_ru: "Создать проект",
        label_en: "Create project",
        hint_ru: "Создать стартовый шаблон проекта",
        hint_en: "Create a starter project",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/init",
        aliases: &[],
        category_ru: "Проект",
        category_en: "Project",
        label_ru: "Создать AGENTS.md",
        label_en: "Create AGENTS.md",
        hint_ru: "Создать AGENTS.md по структуре проекта",
        hint_en: "Create AGENTS.md from the project layout",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: false,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/overview",
        aliases: &[],
        category_ru: "Вид",
        category_en: "Appearance",
        label_ru: "Обзор",
        label_en: "Overview",
        hint_ru: "Показать или скрыть правый обзор",
        hint_en: "Show or hide the overview panel",
        shortcut: Some("Alt+S"),
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/continue",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Продолжить",
        label_en: "Continue",
        hint_ru: "Продолжить прерванный запрос",
        hint_en: "Resume an interrupted request",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/temporary",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Временная сессия",
        label_en: "Temporary chat",
        hint_ru: "Диалог без сохранения истории",
        hint_en: "Chat without saving history",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: false,
    },
    Def {
        key: "/clear",
        aliases: &[],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Очистить историю",
        label_en: "Clear history",
        hint_ru: "Удалить текущую историю",
        hint_en: "Delete the current history",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/help",
        aliases: &[],
        category_ru: "Справка",
        category_en: "Help",
        label_ru: "Справка",
        label_en: "Help",
        hint_ru: "Команды и клавиши",
        hint_en: "Commands and keys",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/exit",
        aliases: &["/quit"],
        category_ru: "Сессия",
        category_en: "Session",
        label_ru: "Выход",
        label_en: "Exit",
        hint_ru: "Выйти из KarryCode",
        hint_en: "Exit KarryCode",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: true,
        hidden_in_picker: false,
    },
    Def {
        key: "/header",
        aliases: &[],
        category_ru: "Вид",
        category_en: "Appearance",
        label_ru: "Шапка",
        label_en: "Header",
        hint_ru: "Скрыть или показать старую шапку",
        hint_en: "Toggle legacy banner header",
        shortcut: None,
        arg_rule: ArgRule::None,
        plan_allowed: true,
        recovery_allowed: false,
        hidden_in_picker: true,
    },
];

fn lookup(head: &str) -> Option<&'static Def> {
    if !head.starts_with('/') || head.starts_with("/__") {
        return None;
    }
    let normalized = head.to_ascii_lowercase();
    DEFS.iter()
        .find(|def| def.key == normalized || def.aliases.iter().any(|&alias| alias == normalized))
}

pub(in crate::native) fn parse(line: &str) -> Option<(&'static str, &str)> {
    if line.contains('\n') {
        return None;
    }
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (head, arg) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim_start()),
        None => (trimmed, ""),
    };
    let def = lookup(head)?;
    def.accepts_arg(arg).then_some((def.key, arg))
}

pub(in crate::native) fn route(line: &str, scope: Scope) -> Option<(&'static str, &str)> {
    let (key, arg) = parse(line)?;
    let def = DEFS.iter().find(|def| def.key == key)?;
    scope.allows(def).then_some((key, arg))
}

#[cfg(test)]
pub(in crate::native) fn route_for_test(line: &str, scope: Scope) -> Option<&'static str> {
    route(line, scope).map(|(key, _)| key)
}

pub(in crate::native) fn find(query: &str, scope: Scope) -> Vec<Entry> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return DEFS
            .iter()
            .filter(|def| scope.allows(def) && !def.hidden_in_picker)
            .map(Def::entry)
            .collect();
    }
    let slash = trimmed.starts_with('/');
    let lower = trimmed.to_lowercase();
    let bare = lower.strip_prefix('/').unwrap_or(&lower);
    let mut name_matches: Vec<(u8, usize, Entry)> = Vec::new();
    let mut text_matches: Vec<(usize, Entry)> = Vec::new();

    for (index, def) in DEFS.iter().enumerate() {
        if !scope.allows(def) {
            continue;
        }
        let exact = def.key == lower
            || def.aliases.iter().any(|&alias| alias == lower)
            || (!slash
                && (def.key.trim_start_matches('/') == bare
                    || def
                        .aliases
                        .iter()
                        .any(|alias| alias.trim_start_matches('/') == bare)));
        if exact {
            name_matches.push((0, index, def.entry()));
            continue;
        }
        let prefix = def.key.starts_with(&lower)
            || def.aliases.iter().any(|alias| alias.starts_with(&lower))
            || (!slash
                && (def.key.trim_start_matches('/').starts_with(bare)
                    || def
                        .aliases
                        .iter()
                        .any(|alias| alias.trim_start_matches('/').starts_with(bare))));
        if prefix {
            name_matches.push((1, index, def.entry()));
            continue;
        }
        if !bare.is_empty() && def.matches_text(bare) {
            text_matches.push((index, def.entry()));
        }
    }

    name_matches.sort_by_key(|(rank, index, _)| (*rank, *index));
    let mut results: Vec<Entry> = name_matches
        .into_iter()
        .map(|(_, _, entry)| entry)
        .collect();
    if !slash || results.is_empty() {
        results.extend(text_matches.into_iter().map(|(_, entry)| entry));
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_02_routes() {
        assert_eq!(parse("/quit"), Some(("/exit", "")));
        assert_eq!(parse("/cd Папка A"), Some(("/cd", "Папка A")));
        assert_eq!(parse("/settings"), Some(("/setting", "")));
        assert_eq!(find("/quit", Scope::normal()).len(), 1);
        assert!(find("/mcp", Scope::recovery()).is_empty());
        assert!(parse("/modelX").is_none());
    }

    #[test]
    fn tui12_02_search_ranking_and_scopes() {
        let status = find("status", Scope::normal());
        assert_eq!(status[0].key, "/status");
        let ru = find("выход", Scope::normal());
        assert!(ru.iter().any(|e| e.key == "/exit"));
        let en = find("permissions", Scope::normal());
        assert_eq!(en[0].key, "/permissions");
        assert_eq!(route_for_test("/quit", Scope::recovery()), Some("/exit"));
        assert_eq!(route_for_test("/exit", Scope::recovery()), Some("/exit"));
        assert_eq!(route_for_test("/help", Scope::recovery()), Some("/help"));
        assert_eq!(
            route_for_test("/status", Scope::recovery()),
            Some("/status")
        );
        assert_eq!(route_for_test("/clear", Scope::recovery()), Some("/clear"));
        assert_eq!(
            route_for_test("/continue", Scope::recovery()),
            Some("/continue")
        );
        assert_eq!(route_for_test("/model", Scope::recovery()), None);
        assert_eq!(route_for_test("/plan cancel", Scope::plan()), Some("/plan"));
        assert_eq!(
            route_for_test("/model default", Scope::plan()),
            Some("/model")
        );
        assert_eq!(route_for_test("/cd Папка A", Scope::plan()), Some("/cd"));
        assert_eq!(
            route_for_test("/reasoning high", Scope::plan()),
            Some("/reasoning")
        );
        assert_eq!(route_for_test("/mcp", Scope::plan()), None);
        assert_eq!(route_for_test("/permissions", Scope::plan()), None);
        assert_eq!(route_for_test("/help extra", Scope::normal()), None);
        assert_eq!(route_for_test("/__desktop_stop", Scope::normal()), None);
    }
}
