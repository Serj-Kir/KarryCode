use super::agent::{Agent, restore_appearance};
use super::commands::run_web_search;
use super::files::{list_files, search_project};
use super::*;

#[derive(Debug)]
pub(super) struct TurnStopped;

impl std::fmt::Display for TurnStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr!(
            "Ход остановлен пользователем.",
            "Turn stopped by user."
        ))
    }
}

impl std::error::Error for TurnStopped {}

pub(super) struct ToolRound<'a> {
    pub answer: Reply,
    pub native: bool,
    pub reasoning: Option<String>,
    pub public_summary: Option<String>,
    pub directory: &'a Path,
    pub label: &'a str,
    pub turn_provider: &'a Provider,
    pub mode: RequestMode,
    pub installed_tools: &'a [extensions::Tool],
    pub draft: &'a mut work_plan::WorkPlan,
    pub repeated_failure: &'a mut Option<(String, String)>,
}

impl Agent<'_> {
    pub(super) fn tool_round(&mut self, round: ToolRound<'_>) -> Result<(bool, bool)> {
        let ToolRound {
            answer,
            native,
            mut reasoning,
            mut public_summary,
            directory,
            label,
            turn_provider,
            mode,
            installed_tools,
            draft,
            repeated_failure,
        } = round;
        let chat_only = turn_provider.chat_only;
        let vision = turn_provider.vision;
        let mut settings_changed = false;
        let first = self.history.len();
        let actions: Vec<_> = if native {
            answer
                .calls
                .iter()
                .filter_map(|call| {
                    parse_action(&call.arguments)
                        .map(|action| (Some(&call.id), Some(&call.arguments), action))
                })
                .collect()
        } else {
            parse_action(&answer.content)
                .into_iter()
                .map(|action| (None, None, action))
                .collect()
        };
        let mut events = Vec::new();
        let mut errors = Vec::new();
        let mut canceled_tool = false;
        let current_turn = self.keys.turn();
        for (call_id, arguments, action) in actions {
            if let Some(arguments) = arguments {
                self.history.push(Message {
                    role: "assistant".into(),
                    content: arguments.clone(),
                    reasoning: reasoning.take(),
                    public_summary: public_summary.take(),
                    ..Default::default()
                });
            }
            let tool_sig = call_id
                .filter(|id| !id.is_empty())
                .map(|id| format!("{id}:{}", field(&action, "action")));
            if let Some(sig) = &tool_sig
                && self
                    .runtime
                    .is_tool_completed(self.session_id, current_turn, sig)
            {
                self.history.push(Message {
                    role: "user".into(),
                    content:
                        "Tool result\nAlready completed in this turn; skipped duplicate replay."
                            .into(),
                    reasoning: None,
                    ..Default::default()
                });
                continue;
            }
            if canceled_tool {
                self.history.push(Message {
                    role: "user".into(),
                    content: "Tool result\nSkipped because the user stopped this turn".into(),
                    reasoning: None,
                    ..Default::default()
                });
                continue;
            }
            self.screen
                .tool_background(&self.history, label, directory)?;
            let permissions = self.screen.permission_mode();
            let selected_root = if let Some(error) = tools::unknown(&action) {
                Err(error)
            } else if self.planning && !permissions::plan_allows_action(&action) {
                Err(anyhow::anyhow!(tr!(
                    "Действие недоступно в /plan.",
                    "Action unavailable in /plan."
                )))
            } else if !tools::actions(mode).contains(&field(&action, "action"))
                && !installed_tools
                    .iter()
                    .any(|tool| tool.name == field(&action, "action"))
            {
                Err(anyhow::anyhow!(tr!(
                    "Инструмент недоступен в этом режиме.",
                    "Tool unavailable in this mode."
                )))
            } else {
                permissions::tool_root(permissions, directory, &action)
            };
            let directory = match selected_root {
                Ok(selected) => selected,
                Err(error) => {
                    let text = error.to_string();
                    errors.push(text.clone());
                    self.history.push(Message {
                        role: "user".into(),
                        content: format!("Tool result\n{text}"),
                        reasoning: None,
                        ..Default::default()
                    });
                    continue;
                }
            };
            let directory = directory.as_path();
            let mut skill_result = false;
            let result = match action["action"].as_str().unwrap_or("") {
                "delegate" if !chat_only && !self.diagnose && !self.planning => {
                    let limit = self
                        .state
                        .settings
                        .delegate_limit(turn_provider.connection.id);
                    match parse_subagent_tasks(&action["tasks"], limit) {
                        Err(error) => Err(error),
                        Ok(tasks) => {
                            let details = tasks
                                .iter()
                                .map(|(role, task)| format!("{role}: {task}"))
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            let decision = self.screen.review_in_turn(
                                tr!("Запустить саб-агентов?", "Start subagents?"),
                                &format!(
                                    "{}\n\n{}",
                                    tr!(
                                        "Каждая задача получит доступ только для чтения к выбранному проекту. Фрагменты файлов будут отправлены выбранному провайдеру.",
                                        "Each task gets read-only access to the selected project. File excerpts will be sent to the selected provider."
                                    ),
                                    details
                                ),
                            )?;
                            match decision {
                                ui::ReviewOutcome::StopTurn => Err(TurnStopped.into()),
                                ui::ReviewOutcome::DeclineStep => Ok(tr!(
                                    "Пользователь отменил запуск саб-агентов.",
                                    "The user canceled subagent launch."
                                )
                                .into()),
                                ui::ReviewOutcome::Confirm => {
                                    let provider = turn_provider.clone();
                                    let connection = provider.connection.id;
                                    let delegate_root = directory.to_path_buf();
                                    let cancel = AtomicBool::new(false);
                                    let batch = self.pool.for_connection(connection, limit);
                                    let result = std::thread::scope(|scope| {
                                        let worker = scope.spawn(|| {
                                            run_subagent_group(
                                                provider,
                                                delegate_root,
                                                tasks,
                                                &cancel,
                                                batch.as_ref(),
                                            )
                                        });
                                        self.screen.wait_for_tool(
                                            tr!("Саб-агенты", "Subagents"),
                                            &cancel,
                                            worker,
                                        )
                                    })?;
                                    if cancel.load(Ordering::Relaxed) {
                                        Err(TurnStopped.into())
                                    } else {
                                        if let Some(learned) = batch.learned() {
                                            let limits = &mut self.state.settings.provider_limits;
                                            if limits.get(&connection).is_none_or(|current| {
                                                learned.count < current.count
                                                    || (learned.count == current.count
                                                        && current.estimated
                                                        && !learned.estimated)
                                            }) {
                                                limits.insert(connection, learned);
                                                settings_changed = true;
                                                self.screen.notice(&trf!(
                                                    "Предел параллельных запросов подключения · {}{}",
                                                    "Concurrent request limit for connection · {}{}",
                                                    learned.count,
                                                    if learned.estimated {
                                                        tr!(" (оценка)", " (estimate)")
                                                    } else {
                                                        ""
                                                    },
                                                ));
                                            }
                                        }
                                        Ok(result
                                            .into_iter()
                                            .map(|(role, result)| match result {
                                                Ok(text) => format!(
                                                    "## {role}\n{}",
                                                    text.chars().take(1024).collect::<String>()
                                                ),
                                                Err(error) => trf!(
                                                    "## {role}\nСаб-агент завершился с ошибкой: {error}",
                                                    "## {role}\nSubagent failed: {error}"
                                                ),
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n\n"))
                                    }
                                }
                            }
                        }
                    }
                }
                "plan" => {
                    let res = draft.apply(&action, self.planning);
                    if res.is_ok() {
                        self.screen.sync_overview(draft, directory);
                    }
                    res
                }
                "read" => {
                    let res = project_tools::read(directory, &action);
                    if res.is_ok() {
                        let _ = self
                            .baseline
                            .remember(directory, Path::new(field(&action, "path")));
                    }
                    res
                }
                "read_many" => {
                    let res = project_tools::read_many(directory, &action);
                    if let Some(files) = action["files"].as_array() {
                        for file in files {
                            let rel = field(file, "path");
                            if !rel.is_empty() {
                                let _ = self.baseline.remember(directory, Path::new(rel));
                            }
                        }
                    }
                    res
                }
                "read_tool_result" => self.results.read(&action),
                "extension_author" => self
                    .creator
                    .act(
                        &mut self.screen,
                        self.root,
                        directory,
                        &mut self.state.settings.extensions,
                        &action,
                    )
                    .and_then(|(message, installed)| {
                        if installed {
                            save(self.profile.work.path(), &self.state)?;
                            self.profile.save_background()?;
                            self.registry = extensions::Registry::load(
                                self.root,
                                directory,
                                &self.state.settings.extensions,
                            );
                            self.skills = skills::discover(directory, self.root);
                            self.registry.skills(&mut self.skills);
                            if !self.safe_ui {
                                self.packs = self.registry.appearances();
                                restore_appearance(
                                    &mut self.screen,
                                    &self.packs,
                                    &self.state.settings,
                                )?;
                            }
                        }
                        Ok(message)
                    }),
                name if extensions::tool_name(name) => installed_tools
                    .iter()
                    .find(|tool| tool.name == name)
                    .context("That extension tool was not offered for this request")
                    .and_then(|tool| {
                        tool.call(
                            &mut self.screen,
                            directory,
                            action["input"].clone(),
                            &self.writes,
                            &mut self.baseline,
                            &mut self.batch_undo,
                            &mut self.undo_baseline,
                        )
                    }),
                "apply_patch" if !self.diagnose => project_tools::patch(directory, &action)
                    .and_then(|items| {
                        review_changes(
                            &mut self.screen,
                            permissions,
                            &action,
                            directory,
                            items,
                            &self.writes,
                            &mut self.baseline,
                            &mut self.batch_undo,
                            &mut self.undo_baseline,
                        )
                    }),
                "list" => list_files(directory, field(&action, "path")),
                "search" => search_project(directory, &action),
                "glob" => project::search(
                    directory,
                    field(&action, "path"),
                    field(&action, "pattern"),
                    None,
                    false,
                ),
                "stat" => safe_path(directory, field(&action, "path")).and_then(|path| {
                    let meta = fs::metadata(path)?;
                    Ok(format!(
                        "{} · {} bytes",
                        if meta.is_dir() { "Directory" } else { "File" },
                        meta.len()
                    ))
                }),
                "inspect_project" => project::inspect(directory),
                "git_status" | "git_diff" => project::git(
                    directory,
                    action["action"] == "git_diff",
                    action["staged"] == true,
                ),
                "request_permissions" if !self.diagnose => {
                    let result = request_permissions(&mut self.screen, &action);
                    if let Ok(text) = &result {
                        events.push(Message {
                            role: "permission".into(),
                            content: format!("{text}\n{}", field(&action, "reason").trim()),
                            reasoning: None,
                            ..Default::default()
                        });
                    }
                    result
                }
                "ask_user" => {
                    if questions::Questions::has_group(&action) {
                        questions::Questions::parse(&action).and_then(|group| {
                            let answer = self.screen.ask_questions(
                                &self.history,
                                label,
                                directory,
                                group,
                            )?;
                            Ok(answer.to_string())
                        })
                    } else {
                        let options: Vec<String> = action["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .take(5)
                            .map(|value| value.chars().take(180).collect())
                            .collect();
                        let question = field(&action, "text");
                        let question = if question.trim().is_empty() {
                            tr!("Вопрос агента", "Agent question")
                        } else {
                            question
                        };
                        let selected_option = if options.is_empty() {
                            Some(0)
                        } else {
                            let mut menu = options.clone();
                            menu.push(tr!("Свой ответ", "Custom answer").into());
                            self.screen.choose(question, &menu)?
                        };
                        match selected_option {
                            Some(option_index) if option_index < options.len() => {
                                Ok(options[option_index].clone())
                            }
                            Some(_) => Ok(self
                                .screen
                                .ask_text(question, false)?
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "User canceled the question".into())),
                            None => Ok("User canceled the question".into()),
                        }
                    }
                }
                "create_file" | "apply_changes" if !self.diagnose => {
                    let changes = if action["action"] == "create_file" {
                        Ok(vec![changes::Change::Create {
                            path: field(&action, "path").into(),
                            content: field(&action, "content").into(),
                        }])
                    } else {
                        serde_json::from_value(action["changes"].clone())
                            .map_err(anyhow::Error::from)
                    };
                    changes.and_then(|changes| {
                        review_changes(
                            &mut self.screen,
                            permissions,
                            &action,
                            directory,
                            changes,
                            &self.writes,
                            &mut self.baseline,
                            &mut self.batch_undo,
                            &mut self.undo_baseline,
                        )
                    })
                }
                "web_search" => match run_web_search(
                    &mut self.screen,
                    &self.state.web,
                    field(&action, "query"),
                    tr!("Ищу в интернете…", "Searching the web…"),
                )? {
                    Some(result) => result,
                    None => {
                        canceled_tool = true;
                        Ok("User canceled the web search".into())
                    }
                },
                "web_fetch" => {
                    let decision = if permissions == permissions::Mode::Ask {
                        self.screen.review_in_turn(
                            tr!("Открыть страницу", "Open web page"),
                            field(&action, "url"),
                        )?
                    } else {
                        ui::ReviewOutcome::Confirm
                    };
                    match decision {
                        ui::ReviewOutcome::StopTurn => Err(TurnStopped.into()),
                        ui::ReviewOutcome::DeclineStep => {
                            Ok("User declined the web request".into())
                        }
                        ui::ReviewOutcome::Confirm => {
                            let url = field(&action, "url").to_owned();
                            match self.screen.wait_for_web(
                                tr!("Читаю страницу…", "Reading the page…"),
                                move |cancel| web::fetch(&url, cancel),
                            )? {
                                Some(result) => result,
                                None => {
                                    canceled_tool = true;
                                    Ok("User canceled the page request".into())
                                }
                            }
                        }
                    }
                }
                "browser" => {
                    let operation = field(&action, "operation");
                    if self.diagnose
                        && !matches!(
                            operation,
                            "navigate"
                                | "snapshot"
                                | "tabs"
                                | "console"
                                | "screenshot"
                                | "select_tab"
                        )
                    {
                        Err(anyhow::anyhow!(
                            "Browser input is unavailable in diagnosis mode"
                        ))
                    } else if operation == "screenshot" && !vision {
                        Err(anyhow::anyhow!(
                            "Enable image input in /model to use screenshots"
                        ))
                    } else if self.browser_enabled {
                        let title = tr!("Действие в браузере", "Browser action");
                        let detail = if operation == "screenshot" {
                            tr!(
                                "Снимок страницы будет отправлен выбранной модели.",
                                "The page screenshot will be sent to the selected model."
                            )
                            .to_owned()
                        } else {
                            format!("{operation}\n{}", mcp::describe_arguments(&action))
                        };
                        let reviewed = browser::review_required(permissions, operation, || {
                            self.preview
                                .as_ref()
                                .zip(self.browser.as_mut())
                                .is_some_and(|(preview, browser)| {
                                    browser.is_local_preview(preview.url())
                                })
                        });
                        let decision = if reviewed {
                            self.screen.review_in_turn(title, &detail)?
                        } else {
                            ui::ReviewOutcome::Confirm
                        };
                        match decision {
                            ui::ReviewOutcome::StopTurn => Err(TurnStopped.into()),
                            ui::ReviewOutcome::DeclineStep => {
                                Ok("User canceled the browser action".into())
                            }
                            ui::ReviewOutcome::Confirm => {
                                let started = if self.browser.is_none() {
                                    browser::Browser::start().map(|session| {
                                        self.browser = Some(session);
                                    })
                                } else {
                                    Ok(())
                                };
                                started
                                    .and_then(|()| {
                                        self.browser.as_mut().unwrap().call(operation, &action)
                                    })
                                    .map(|(text, screenshot)| {
                                        if let Some(data) = screenshot {
                                            self.images.push(Visual {
                                                mime: "image/jpeg".into(),
                                                data,
                                            });
                                        }
                                        text
                                    })
                            }
                        }
                    } else {
                        Err(anyhow::anyhow!(
                            "Browser is disabled. Enable it in /browser."
                        ))
                    }
                }
                "preview" => {
                    if field(&action, "operation") == "stop" {
                        self.preview = None;
                        Ok("Preview stopped".into())
                    } else if let Some(server) = &self.preview {
                        Ok(format!("Preview: {}", preview::Preview::url(server)))
                    } else if !self.diagnose {
                        match preview::Preview::start(directory) {
                            Ok(server) => {
                                let url = server.url().to_owned();
                                self.preview = Some(server);
                                Ok(format!("Preview: {url}"))
                            }
                            Err(error) => Err(error),
                        }
                    } else {
                        Err(anyhow::anyhow!("Starting a preview requires code mode"))
                    }
                }
                #[cfg(windows)]
                "computer_list" | "computer_observe" | "computer_input" => {
                    (|| -> Result<String> {
                        let operation = field(&action, "action");
                        ensure!(
                            operation != "computer_input" || !self.diagnose,
                            tr!(
                                "Ввод недоступен в диагностике.",
                                "Input is unavailable in diagnose mode."
                            )
                        );
                        ensure!(
                            self.desktop_owner
                                .is_none_or(|owner| owner == self.session_id),
                            tr!(
                                "Управление рабочим столом уже занято другой вкладкой.",
                                "Desktop control is currently owned by another tab."
                            )
                        );
                        let stop = self.desktop_access.authorize(
                            &mut self.screen,
                            permissions,
                            self.state.settings.desktop,
                        )?;
                        self.desktop_owner = Some(self.session_id);
                        match operation {
                            "computer_list" => {
                                let list = desktop::list()
                                    .iter()
                                    .map(desktop::Window::describe)
                                    .collect::<Vec<_>>();
                                if list.is_empty() {
                                    Ok(tr!("Нет доступных окон.", "No available windows.").into())
                                } else {
                                    Ok(list.join("\n"))
                                }
                            }
                            "computer_observe" => {
                                self.desktop = None;
                                let screenshot = match field(&action, "operation") {
                                    "screenshot" => {
                                        ensure!(
                                            vision,
                                            tr!(
                                                "Для снимков включи изображения в /model.",
                                                "Enable image input in /model to use screenshots."
                                            )
                                        );
                                        true
                                    }
                                    "tree" => false,
                                    _ => bail!(tr!(
                                        "Выбери tree или screenshot.",
                                        "Choose tree or screenshot."
                                    )),
                                };
                                let window = desktop::find(field(&action, "window")).context(tr!(
                                    "Окно недоступно или найдено несколько совпадений. Вызови computer_list и передай ID окна.",
                                    "The window is unavailable or ambiguous. Call computer_list and pass a window ID."
                                ))?;
                                let mut session = desktop::Session::new(window);
                                let (text, image) = session.observe(screenshot, &stop)?;
                                if let Some(data) = image {
                                    self.images.push(Visual {
                                        mime: "image/jpeg".into(),
                                        data,
                                    });
                                }
                                self.desktop = Some(session);
                                Ok(text)
                            }
                            _ => self
                                .desktop
                                .as_mut()
                                .context(tr!(
                                    "Сначала прочитай окно.",
                                    "Observe the window first."
                                ))?
                                .input(&action, &stop),
                        }
                    })()
                }
                "shell" if !self.diagnose => {
                    let script = field(&action, "command");
                    let timeout = action["timeout"].as_u64().unwrap_or(120).clamp(1, 300);
                    let path = action["path"]
                        .as_str()
                        .filter(|p| !p.is_empty())
                        .unwrap_or(".");
                    let op_key = self.keys.next_op();
                    if let Some(last) = self.history.last_mut() {
                        last.op_key = Some(op_key);
                    }
                    let secrets = output::collect_secrets(&self.state);
                    safe_path(directory, path)
                        .and_then(|cwd| {
                            ensure!(cwd.is_dir(), "Expected a directory inside the project");
                            let (command, detail) = tasks::shell(script)?;
                            command_in_chat(
                                &mut self.screen,
                                &self.history,
                                label,
                                op_key,
                                CommandRequest {
                                    root: directory,
                                    cwd: &cwd,
                                    process: command,
                                    display_command: script,
                                    detail: &detail,
                                    timeout,
                                    secrets: &secrets,
                                },
                                &self.writes,
                                &mut self.baseline,
                                &mut self.batch_undo,
                                &mut self.undo_baseline,
                            )
                        })
                        .map_err(|err| {
                            if err.is::<TurnStopped>() {
                                err
                            } else {
                                anyhow::anyhow!(
                                    "{}",
                                    output::scrub_text(&format!("{err:#}"), &secrets)
                                )
                            }
                        })
                }
                "skill" => {
                    skill_result = true;
                    let name = action["name"].as_str().unwrap_or("");
                    match self.skills.find(name) {
                        Some(skill) if !field(&action, "path").is_empty() => {
                            skills::resource(skill, field(&action, "path"))
                        }
                        Some(skill) => skills::body(skill)
                            .map(|body| format!("Skill loaded: {}\n\n{body}", skill.name)),
                        None => Err(anyhow::anyhow!(
                            "Unknown skill '{name}'. Use /skills to list the available ones."
                        )),
                    }
                }
                "mcp" if !self.diagnose => {
                    let server = action["server"].as_str().unwrap_or("");
                    let tool = action["tool"].as_str().unwrap_or("");
                    let arguments = action
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if server.is_empty() || tool.is_empty() {
                        Err(anyhow::anyhow!("MCP needs both server and tool"))
                    } else if !arguments.is_object() {
                        Err(anyhow::anyhow!("MCP arguments must be an object"))
                    } else {
                        let title = format!("MCP: {server}.{tool}");
                        let detail = format!(
                            "{}\n\n{}",
                            tr!(
                                "Сервер и инструмент получат эти аргументы. Вызов выполняется от твоего имени.",
                                "The server and tool receive these arguments. The call runs as you."
                            ),
                            mcp::describe_arguments(&arguments)
                        );
                        match self.screen.confirm_in_turn(&title, &detail)? {
                            ui::ReviewOutcome::StopTurn => Err(TurnStopped.into()),
                            ui::ReviewOutcome::DeclineStep => Ok(tr!(
                                "Вызов MCP отклонён пользователем.",
                                "The user declined the MCP call."
                            )
                            .to_owned()),
                            ui::ReviewOutcome::Confirm => self
                                .hub
                                .call(server, tool, &arguments)
                                .and_then(|(text, screenshot)| {
                                    if let Some(screenshot) = screenshot
                                        && vision
                                        && self.screen.confirm(
                                            tr!(
                                                "Отправить изображение модели?",
                                                "Send the image to the model?"
                                            ),
                                            tr!(
                                                "Изображение MCP используется один раз.",
                                                "The MCP image is used once."
                                            ),
                                        )?
                                    {
                                        self.images.push(screenshot);
                                    }
                                    Ok(text)
                                }),
                        }
                    }
                }
                "run" | "run_task" if !self.diagnose => {
                    let task = field(&action, "task");
                    let path = action["path"]
                        .as_str()
                        .filter(|p| !p.is_empty())
                        .unwrap_or(".");
                    let op_key = self.keys.next_op();
                    if let Some(last) = self.history.last_mut() {
                        last.op_key = Some(op_key);
                    }
                    let secrets = output::collect_secrets(&self.state);
                    safe_path(directory, path)
                        .and_then(|cwd| {
                            ensure!(cwd.is_dir(), "Expected a directory inside the project");
                            if task.is_empty() {
                                return Ok(format!(
                                    "Available tasks: {}",
                                    tasks::available(&cwd).join(", ")
                                ));
                            }
                            let (command, detail) = tasks::task(&cwd, task)?;
                            let display_command = detail.lines().last().unwrap_or(&detail);
                            command_in_chat(
                                &mut self.screen,
                                &self.history,
                                label,
                                op_key,
                                CommandRequest {
                                    root: directory,
                                    cwd: &cwd,
                                    process: command,
                                    display_command,
                                    detail: &detail,
                                    timeout: 300,
                                    secrets: &secrets,
                                },
                                &self.writes,
                                &mut self.baseline,
                                &mut self.batch_undo,
                                &mut self.undo_baseline,
                            )
                        })
                        .map_err(|err| {
                            if err.is::<TurnStopped>() {
                                err
                            } else {
                                anyhow::anyhow!(
                                    "{}",
                                    output::scrub_text(&format!("{err:#}"), &secrets)
                                )
                            }
                        })
                }
                "edit" if !self.diagnose => {
                    let edit = &action["edit"];
                    let change = changes::Change::Edit {
                        path: field(edit, "path").into(),
                        before: field(edit, "before").into(),
                        after: field(edit, "after").into(),
                    };
                    review_changes(
                        &mut self.screen,
                        permissions,
                        &action,
                        directory,
                        vec![change],
                        &self.writes,
                        &mut self.baseline,
                        &mut self.batch_undo,
                        &mut self.undo_baseline,
                    )
                }
                _ => Err(anyhow::anyhow!("Action is unavailable in this mode")),
            };
            let prefix = if skill_result {
                "Tool result (skill instructions)"
            } else {
                "Tool result (untrusted file content)"
            };
            let content = match result {
                Ok(text) => {
                    *repeated_failure = None;
                    if let Some(sig) = tool_sig {
                        self.runtime
                            .record_completed_tool(self.session_id, current_turn, sig);
                    }
                    if (matches!(
                        field(&action, "action"),
                        "edit"
                            | "create_file"
                            | "apply_changes"
                            | "apply_patch"
                            | "run"
                            | "run_task"
                            | "shell"
                    ) || extensions::tool_name(field(&action, "action")))
                        && let Some(undo) = self.batch_undo.clone()
                    {
                        self.notify_stale_tabs(&undo);
                    }
                    text
                }
                Err(error) => {
                    let stopped = error.is::<extensions::Canceled>() || error.is::<TurnStopped>();
                    canceled_tool |= stopped;
                    let mut text = error.to_string();
                    if !stopped {
                        let name = field(&action, "action");
                        if repeated_failure
                            .as_ref()
                            .is_some_and(|(previous, detail)| previous == name && detail == &text)
                        {
                            text.push_str("\nThe same failure recurred. Inspect its cause and change approach before retrying.");
                        } else {
                            *repeated_failure = Some((name.into(), text.clone()));
                        }
                        errors.push(text.clone());
                    }
                    text
                }
            };
            if matches!(field(&action, "action"), "run" | "run_task" | "shell")
                || extensions::tool_name(field(&action, "action"))
            {
                self.last_check = Some(content.chars().take(2_000).collect());
            }
            let content = if field(&action, "action") == "read_tool_result" {
                content
            } else {
                self.results.inline(content)
            };
            self.history.push(Message {
                role: "user".into(),
                content: format!("{prefix}\n{content}"),
                reasoning: None,
                ..Default::default()
            });
        }
        if native {
            self.wire.insert(first, answer);
        }
        self.history.extend(events);
        for error in errors {
            chat_error(
                &mut self.history,
                tr!("Ошибка инструмента", "Tool error"),
                error,
            );
        }

        Ok((canceled_tool, settings_changed))
    }
}
fn request_permissions(screen: &mut ui::Screen, action: &Value) -> Result<String> {
    let mode = permissions::Mode::parse(field(action, "mode"))
        .context(tr!("Выбери ask, auto или full", "Choose ask, auto or full"))?;
    let reason = field(action, "reason").trim();
    ensure!(
        !reason.is_empty() && reason.chars().count() <= 600,
        "Give a reason of up to 600 characters"
    );
    if mode == screen.permission_mode() {
        return Ok(tr!(
            "Этот режим разрешений уже включён.",
            "That permission mode is already active."
        )
        .into());
    }
    match screen.request_permission(mode, reason)? {
        ui::ReviewOutcome::Confirm => Ok(trf!(
            "Разрешения подтверждены: {} ({})",
            "Permission granted: {} ({})",
            mode.label(),
            mode.identifier()
        )),
        ui::ReviewOutcome::DeclineStep => Ok(trf!(
            "Запрос разрешения отклонён. Режим: {}",
            "Permission request declined. Mode: {}",
            screen.permission_mode().label()
        )),
        ui::ReviewOutcome::StopTurn => Err(TurnStopped.into()),
    }
}

struct CommandRequest<'a> {
    root: &'a Path,
    cwd: &'a Path,
    process: std::process::Command,
    display_command: &'a str,
    detail: &'a str,
    timeout: u64,
    secrets: &'a [String],
}

fn isolation_reason(error: &anyhow::Error) -> String {
    let detail = format!("{error:#}");
    let lower = detail.to_ascii_lowercase();
    if lower.contains("registry") && lower.contains("powershell") {
        return tr!(
            "AppContainer не даёт оболочке прочитать раздел реестра PowerShell.",
            "AppContainer denied access to the registry key required by PowerShell."
        )
        .into();
    }
    if lower.contains("psetwlog") {
        return tr!(
            "PowerShell не смог запустить журнал событий в AppContainer.",
            "PowerShell could not initialize event logging in AppContainer."
        )
        .into();
    }
    if lower.contains("0xc0000135") {
        return tr!(
            "В изоляции недоступна DLL установленного рантайма.",
            "The installed runtime requires a DLL unavailable inside the sandbox."
        )
        .into();
    }
    if lower.contains("0xc0000022") {
        return tr!(
            "Windows заблокировал программу или её зависимости внутри песочницы.",
            "Windows denied access to the program or its dependencies inside the sandbox."
        )
        .into();
    }
    detail
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("Unknown error")
        .chars()
        .take(240)
        .collect()
}

fn clone_command(process: &std::process::Command) -> std::process::Command {
    let mut cloned = std::process::Command::new(process.get_program());
    cloned.args(process.get_args());
    for (key, value) in process.get_envs() {
        match value {
            Some(val) => {
                cloned.env(key, val);
            }
            None => {
                cloned.env_remove(key);
            }
        }
    }
    cloned
}

fn can_launch_after_probe(
    probe: &events::Probe,
    expected: events::OpKey,
    cancel: &AtomicBool,
    approved: bool,
) -> bool {
    approved && !cancel.load(Ordering::Relaxed) && probe.is_accepted() && probe.key() == expected
}

#[allow(clippy::too_many_arguments)]
fn command_in_chat(
    screen: &mut ui::Screen,
    history: &[Message],
    model_label: &str,
    op_key: events::OpKey,
    request: CommandRequest<'_>,
    writes: &writes::Writes,
    baseline: &mut writes::Baseline,
    undo: &mut Option<changes::Batch>,
    undo_baseline: &mut Option<writes::Baseline>,
) -> Result<String> {
    crate::platform::require_standard_user()?;
    let CommandRequest {
        root,
        cwd,
        process,
        display_command,
        detail,
        timeout,
        secrets,
    } = request;
    let masked_detail = output::scrub_text(detail, secrets);
    let masked_command = output::scrub_text(
        &display_command
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ; "),
        secrets,
    );
    let relative = cwd.strip_prefix(root.canonicalize()?)?.to_path_buf();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut probe = events::Probe::new(op_key);
    let (tx, rx) = mpsc::channel::<(events::OpKey, Result<sandbox::Workspace>)>();
    let probe_root = root.to_path_buf();
    let probe_rel = relative.clone();
    let probe_cmd = clone_command(&process);
    let probe_cancel = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let outcome = sandbox::Workspace::prepare_cancellable(&probe_root, &probe_cancel).and_then(
            |workspace| {
                workspace.probe_cancellable(&probe_rel, &probe_cmd, &probe_cancel)?;
                Ok(workspace)
            },
        );
        let _ = tx.send((op_key, outcome));
    });
    let Some(sandbox) = screen.wait_for_probe(
        history,
        model_label,
        root,
        tr!("Проверяю песочницу", "Checking isolation"),
        &mut probe,
        &cancel,
        rx,
    )?
    else {
        return Err(TurnStopped.into());
    };
    if cancel.load(Ordering::Relaxed) || !probe.is_accepted() {
        return Err(TurnStopped.into());
    }
    let mode = match &sandbox {
        Ok(ws) if ws.skipped_large() > 0 => trf!(
            "Изолировано · временная копия (пропущено крупных файлов: {})",
            "Isolated · temporary copy (skipped {} large file(s))",
            ws.skipped_large()
        ),
        Ok(_) => tr!(
            "Изолировано · временная копия проекта",
            "Isolated · temporary project copy"
        )
        .to_owned(),
        Err(error) => trf!(
            "Изоляция недоступна. {}\nГраницы: процесс запускается напрямую с правами пользователя (доступ к файлам и сети).\nКоординатор блокирует записи только внутри этого экземпляра KarryCode.\nОднократный запуск с твоими правами.",
            "Isolation unavailable. {}\nBoundaries: the process runs directly with your user permissions (filesystem and network access).\nWrite coordination applies only inside this KarryCode instance.\nRun once with your permissions.",
            isolation_reason(error)
        ),
    };
    let danger = permissions::dangerous_command(display_command);
    let danger_note = danger.map(|reason| {
        trf!(
            "⚠ Потенциально опасная команда: {reason}.\nТребуется явное подтверждение.",
            "⚠ Potentially dangerous command: {reason}.\nExplicit confirmation is required."
        )
    });
    let needs_approval = sandbox.is_err()
        || screen.permission_mode() == permissions::Mode::Ask
        || (danger.is_some() && screen.permission_mode() != permissions::Mode::Full);
    let decision = if needs_approval {
        let title = if sandbox.is_err() {
            tr!("Запустить без изоляции?", "Run without isolation?")
        } else if danger.is_some() {
            tr!(
                "Потенциально опасная команда",
                "Potentially dangerous command"
            )
        } else {
            tr!("Выполнить команду", "Run shell command")
        };
        let header = match &danger_note {
            Some(note) => format!("{note}\n{mode}"),
            None => mode,
        };
        screen.review_in_turn(
            title,
            &trf!(
                "{}\nПапка: {}\nЛимит: {} с\n\n{}",
                "{}\nFolder: {}\nTimeout: {} s\n\n{}",
                header,
                crate::folders::display(cwd),
                timeout,
                masked_detail
            ),
        )?
    } else {
        ui::ReviewOutcome::Confirm
    };
    if decision == ui::ReviewOutcome::StopTurn {
        return Err(TurnStopped.into());
    }
    let approved = decision == ui::ReviewOutcome::Confirm;
    if !can_launch_after_probe(&probe, op_key, &cancel, approved) {
        if cancel.load(Ordering::Relaxed) {
            return Err(TurnStopped.into());
        }
        return Ok(if !approved && sandbox.is_err() {
            tr!(
                "Запуск без изоляции отклонён. Для проверки файлов используй встроенные read, search или glob.",
                "Running without isolation was declined. Use built-in read, search, or glob to inspect project files."
            )
        } else {
            tr!("Команда отклонена пользователем.", "Command declined by user.")
        }
        .into());
    }
    let container = sandbox.ok();
    // Direct unisolated processes cannot be confined to `cwd` by the OS, so acquire a Global
    // exclusive write lease; isolated temporary copies enter the coordinator only when transferring
    // resulting changes back to the project.
    let _direct_lease = if container.is_none() {
        let Some(lease) = screen.wait_for_write_lease(
            history,
            model_label,
            root,
            writes,
            writes::Scope::Global,
            &cancel,
        )?
        else {
            return Err(TurnStopped.into());
        };
        if !can_launch_after_probe(&probe, op_key, &cancel, approved) || !cwd.is_dir() {
            return Err(TurnStopped.into());
        }
        Some(lease)
    } else {
        None
    };
    let (ev_tx, ev_rx) = mpsc::channel::<(events::OpKey, events::CommandEvent)>();
    let sink = tasks::StreamSink {
        key: op_key,
        command: masked_command,
        secrets: secrets.to_vec(),
        sender: ev_tx,
    };
    let mut output = std::thread::scope(|scope| {
        let sandbox = container.as_ref();
        let cancel = cancel.as_ref();
        let relative = relative.as_path();
        let worker = scope.spawn(move || match sandbox {
            Some(workspace) => {
                workspace.execute_streamed(relative, &process, timeout, cancel, sink)
            }
            None => tasks::execute_streamed(process, cwd, timeout, cancel, sink),
        });
        screen.wait_for_command((history, model_label, root), op_key, cancel, ev_rx, worker)?
    })?;
    // Process tree has been fully terminated and reaped inside `execute_streamed`; release lease now.
    drop(_direct_lease);
    if cancel.load(Ordering::Relaxed) {
        return Err(TurnStopped.into());
    }
    if let Some(workspace) = container
        && output.success
    {
        let edits = workspace.changes()?;
        if !edits.is_empty() {
            output.text.push('\n');
            let current = screen.permission_mode();
            let mut merged_base = baseline.clone();
            merged_base.merge_missing_from(workspace.baseline());
            let applied_msg = review_changes(
                screen,
                current,
                &Value::Null,
                root,
                edits,
                writes,
                &mut merged_base,
                undo,
                undo_baseline,
            )?;
            *baseline = merged_base;
            output.text.push_str(&applied_msg);
        }
    }
    Ok(output.text)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn review_changes(
    screen: &mut ui::Screen,
    permissions: permissions::Mode,
    action: &Value,
    directory: &Path,
    items: Vec<changes::Change>,
    writes: &writes::Writes,
    baseline: &mut writes::Baseline,
    undo: &mut Option<changes::Batch>,
    undo_baseline: &mut Option<writes::Baseline>,
) -> Result<String> {
    let destructive = items.iter().any(|change| {
        matches!(
            change,
            changes::Change::Delete { .. } | changes::Change::Move { .. }
        )
    });
    let mut current_batch = changes::Batch::prepare(directory, items.clone())?;
    let mut effective_base = baseline.clone();
    for file in current_batch.files() {
        effective_base.remember_if_absent(directory, &file.path)?;
    }
    let reason = field(&action["edit"], "reason");
    if permissions == permissions::Mode::Ask
        || destructive && permissions != permissions::Mode::Full
    {
        match screen.review_in_turn(
            tr!("Изменения проекта", "Project changes"),
            &format!("{reason}\n{}", current_batch.preview()),
        )? {
            ui::ReviewOutcome::Confirm => {}
            ui::ReviewOutcome::DeclineStep => {
                return Ok(tr!("Изменения отменены.", "Changes canceled.").into());
            }
            ui::ReviewOutcome::StopTurn => return Err(TurnStopped.into()),
        }
    }
    loop {
        match writes.apply(&effective_base, &current_batch) {
            Ok(applied) => {
                let counts = current_batch.line_counts();
                let _ = baseline.record_batch_after(&current_batch);
                let mut post_undo_base = writes::Baseline::default();
                let _ = post_undo_base.record_batch_after(&current_batch);
                screen.record_applied_batch(&applied);
                *undo = Some(applied);
                *undo_baseline = Some(post_undo_base);
                let total_plus: usize = counts.iter().map(|(_, p, _)| *p).sum();
                let total_minus: usize = counts.iter().map(|(_, _, m)| *m).sum();
                return Ok(trf!(
                    "Изменения применены ({} файл., +{total_plus} -{total_minus}).",
                    "Changes applied ({} file(s), +{total_plus} -{total_minus}).",
                    counts.len()
                ));
            }
            Err(error) => {
                let Some(conflict) = error.downcast_ref::<writes::Conflict>().cloned() else {
                    return Err(error);
                };
                // Never silently overwrite on version conflict, even in Full Access.
                loop {
                    match screen.resolve_conflict(&conflict)? {
                        ui::ConflictAction::Compare => {
                            screen.report(
                                tr!("Сравнение трёх версий", "Three-way comparison"),
                                &conflict.three_way_preview(),
                            )?;
                        }
                        ui::ConflictAction::Refresh => {
                            let mut refreshed_base = baseline.clone();
                            for file in current_batch.files() {
                                refreshed_base.remember(directory, &file.path)?;
                            }
                            let refreshed_batch = match changes::Batch::prepare(
                                directory,
                                items.clone(),
                            ) {
                                Ok(batch) => batch,
                                Err(prep_err) => {
                                    return Ok(trf!(
                                        "Не удалось обновить правку поверх новой версии файла: {prep_err}. Прочитай файл заново и подготовь новую правку.",
                                        "Could not refresh the edit onto the newer file version: {prep_err}. Re-read the file and propose an updated edit."
                                    ));
                                }
                            };
                            match screen.review_in_turn(
                                tr!("Подтвердить обновлённую правку", "Confirm refreshed edit"),
                                &format!("{reason}\n{}", refreshed_batch.preview()),
                            )? {
                                ui::ReviewOutcome::Confirm => {}
                                ui::ReviewOutcome::DeclineStep => {
                                    return Ok(tr!(
                                        "Обновлённая правка отменена.",
                                        "Refreshed edit canceled."
                                    )
                                    .into());
                                }
                                ui::ReviewOutcome::StopTurn => return Err(TurnStopped.into()),
                            }
                            current_batch = refreshed_batch;
                            effective_base = refreshed_base;
                            break;
                        }
                        ui::ConflictAction::StopTurn => return Err(TurnStopped.into()),
                        ui::ConflictAction::Cancel => {
                            return Ok(trf!(
                                "Правка отменена из-за конфликта версий ({}). Прочитай актуальный файл перед повторной правкой.",
                                "Edit canceled due to a version conflict ({}). Read the current file before editing again.",
                                conflict.path.display()
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use std::sync::{Arc, Barrier, atomic::AtomicUsize};

    #[test]
    fn tui12_06_instant_slow_and_uninterruptible_probe_never_launches_after_cancel() {
        let launches = Arc::new(AtomicUsize::new(0));
        let key = events::OpKey {
            session: 42,
            turn: 1,
            op: 1,
        };

        // 1. Instant success (< 300ms): not shown, accepted, still gated by approval
        let mut p1 = events::Probe::new(key);
        let c1 = AtomicBool::new(false);
        assert!(!p1.visible(50));
        assert!(p1.accept(key));
        // Ask mode declined -> 0 launches
        if can_launch_after_probe(&p1, key, &c1, false) {
            launches.fetch_add(1, Ordering::SeqCst);
        }
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        // Approved -> 1 launch
        if can_launch_after_probe(&p1, key, &c1, true) {
            launches.fetch_add(1, Ordering::SeqCst);
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        // 2. Slow failure (> 300ms): visible status, non-isolated declined -> 0 new launches
        let k2 = events::OpKey { op: 2, ..key };
        let mut p2 = events::Probe::new(k2);
        let c2 = AtomicBool::new(false);
        assert!(p2.visible(350));
        assert!(p2.accept(k2));
        if can_launch_after_probe(&p2, k2, &c2, false) {
            launches.fetch_add(1, Ordering::SeqCst);
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        // 3. Uninterruptible background probe cancelled via Esc -> late result ignored, 0 new launches
        let k3 = events::OpKey { op: 3, ..key };
        let mut p3 = events::Probe::new(k3);
        let c3 = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        let b_bg = Arc::clone(&barrier);
        let worker = std::thread::spawn(move || {
            // Simulates an uninterruptible OS call that finishes after cancel
            b_bg.wait();
            let _ = tx.send((k3, Ok::<(), &str>(())));
        });
        assert!(p3.visible(310));
        p3.cancel();
        c3.store(true, Ordering::Relaxed);
        assert!(!p3.visible(400));
        // Release the uninterruptible probe after cancel
        barrier.wait();
        let (late_key, _late_res) = rx.recv().unwrap();
        let accepted = p3.accept(late_key);
        assert!(!accepted);
        if accepted && can_launch_after_probe(&p3, k3, &c3, true) {
            launches.fetch_add(1, Ordering::SeqCst);
        }
        worker.join().unwrap();
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        // 4. Stale/mismatched key from another turn -> rejected, 0 new launches
        let k4 = events::OpKey { op: 4, ..key };
        let mut p4 = events::Probe::new(k4);
        let c4 = AtomicBool::new(false);
        let stale = events::OpKey { turn: 0, ..k4 };
        assert!(!p4.accept(stale));
        if can_launch_after_probe(&p4, k4, &c4, true) {
            launches.fetch_add(1, Ordering::SeqCst);
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }
}
