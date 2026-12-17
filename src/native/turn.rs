use super::actions::ToolRound;
use super::agent::{Agent, recovery_allows, turn_context};
use super::commands::{
    choose_reasoning, edit_agent_settings, edit_available_reasoning, live_reasoning, search_menu,
    show_web_search,
};
use super::*;

const MAX_TOOL_ROUNDS: usize = 96;

impl Agent<'_> {
    pub(super) fn run_turn(
        &mut self,
        turn_resolved: &effort::Resolved,
        label: &str,
    ) -> Result<bool> {
        let turn_provider = &turn_resolved.provider;
        let directory_copy = self.directory.clone();
        let directory = directory_copy.as_path();
        let preferences = self.preferences();
        let mut draft = self.plan.clone();
        let mut settings_changed = false;
        let mut repeated_failure: Option<(String, String)> = None;
        let mut mode = self
            .state
            .request_mode(turn_provider, self.diagnose, self.planning);
        mode.headless = self.screen.is_headless();
        mode.creator = self.authoring && !self.diagnose && !self.planning;
        mode.browser = self.browser_enabled;
        mode.mcp = !self.hub.tools().is_empty();
        let mut step = 0;
        let mut stream_retries = 0;
        let mut compacted_step = None;
        while step < MAX_TOOL_ROUNDS {
            let provider = turn_provider.clone();
            let installed_tools = if provider.chat_only || self.state.settings.extensions.is_empty()
            {
                Vec::new()
            } else {
                extensions::Registry::load(self.root, directory, &self.state.settings.extensions)
                    .tools(mode)
            };
            let messages = self.history.clone();
            let extra = turn_context(
                &self.skills,
                &self.hub,
                directory,
                self.screen.permission_mode(),
                &draft,
                mode,
                &preferences,
            );
            let mut prepared = prepare_work_request_with_extensions(
                &provider,
                &messages,
                mode,
                &extra,
                &self.wire,
                &installed_tools,
            );
            if compacted_step != Some(step) && compact::needed(&provider, &prepared) {
                compacted_step = Some(step);
                match compact::run(
                    &mut self.screen,
                    &provider,
                    &mut self.history,
                    &mut self.wire,
                    compact::Trigger::Auto,
                    |messages, wire| {
                        input_estimate(&prepare_work_request_with_extensions(
                            &provider,
                            messages,
                            mode,
                            &extra,
                            wire,
                            &installed_tools,
                        ))
                    },
                )? {
                    compact::Outcome::Compacted => {
                        prepared = prepare_work_request_with_extensions(
                            &provider,
                            &self.history,
                            mode,
                            &extra,
                            &self.wire,
                            &installed_tools,
                        );
                    }
                    compact::Outcome::Canceled => break,
                    compact::Outcome::Skipped => {}
                }
            }
            self.screen.set_input_estimate(input_estimate(&prepared));
            let mut request_plan = match prepared {
                Ok(plan) => plan,
                Err(error) => {
                    chat_error(
                        &mut self.history,
                        tr!("Параметры запроса", "Request setup"),
                        error,
                    );
                    break;
                }
            };
            #[cfg(windows)]
            if self.desktop_access.paused() {
                self.images.clear();
                self.screen.desktop_active(false);
            }
            for screenshot in &self.images {
                attach_image(&provider, &mut request_plan.body, screenshot);
            }
            let input_tokens = request_plan.input_tokens;
            let op_key = self.keys.next_op();
            let chat_only = provider.chat_only;
            let reply_started = std::time::Instant::now();
            let (env_tx, env_rx) = mpsc::channel::<runtime::Envelope>();
            let canceled =
                self.runtime
                    .spawn_provider_request(op_key, provider, request_plan, env_tx);
            self.screen.reset_stream_escape();
            self.screen.track("", "");
            let mut last_draw = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(100))
                .unwrap_or_else(std::time::Instant::now);
            let mut needs_draw = true;
            loop {
                let report = self
                    .runtime
                    .drain_batch(&env_rx, runtime::EVENT_BATCH_LIMIT);
                if report.dirty {
                    needs_draw = true;
                }
                let done = !self.runtime.accepts(op_key);
                if done {
                    break;
                }
                let frame_due = needs_draw
                    && (!report.hit_limit
                        || last_draw.elapsed() >= std::time::Duration::from_millis(33));
                let poll_timeout = if report.hit_limit {
                    std::time::Duration::ZERO
                } else {
                    std::time::Duration::from_millis(16)
                };
                let (output_snapshot, reasoning_snapshot) = self
                    .runtime
                    .state(self.session_id)
                    .map(|st| (st.output.as_str(), st.reasoning.as_str()))
                    .unwrap_or(("", ""));
                let control = self.screen.streaming_step(
                    &self.history,
                    output_snapshot,
                    reasoning_snapshot,
                    &turn_provider.model,
                    directory,
                    poll_timeout,
                    frame_due,
                )?;
                if frame_due {
                    last_draw = std::time::Instant::now();
                    needs_draw = false;
                }
                match control {
                    ui::StreamControl::Continue => {}
                    ui::StreamControl::Stop => {
                        self.runtime.retire(op_key);
                        break;
                    }
                    ui::StreamControl::Command(command)
                        if tabs::parse_control(&command) == Some(tabs::TabCommand::CloseActive) =>
                    {
                        self.close_after_turn = true;
                        self.runtime.retire(op_key);
                        break;
                    }
                    #[cfg(windows)]
                    ui::StreamControl::Command(command) if command == desktop::STOP_COMMAND => {
                        self.desktop = None;
                        self.desktop_access.stop();
                        self.screen.desktop_active(false);
                        self.images.clear();
                        self.screen
                            .notice(tr!("Управление остановлено.", "Window control stopped."));
                        needs_draw = true;
                    }
                    ui::StreamControl::Command(command)
                        if self.recovery && !recovery_allows(&command) =>
                    {
                        self.screen.notice(tr!(
                            "Команда выключена в безопасном запуске.",
                            "Command disabled in recovery mode."
                        ));
                        needs_draw = true;
                    }
                    ui::StreamControl::Command(command)
                        if self.planning && !permissions::plan_allows_command(&command) =>
                    {
                        self.screen.notice(tr!(
                            "Команда недоступна в /plan.",
                            "Command unavailable in /plan."
                        ));
                        needs_draw = true;
                    }
                    ui::StreamControl::Command(command) => {
                        needs_draw = true;
                        match catalog::route(
                            &command,
                            catalog::Scope::for_screen(
                                self.recovery,
                                self.planning,
                                catalog::Source::Streaming,
                            ),
                        ) {
                            Some(("/permissions", "")) => self.screen.permissions_menu()?,
                            Some(("/help", "")) => self.screen.help()?,
                            Some((key @ ("/model" | "/provider"), "")) => {
                                let old_choice = self.choice.clone();
                                if edit_agent_settings(
                                    &mut self.screen,
                                    &mut self.state,
                                    &mut self.history,
                                    key,
                                    &mut self.model_files,
                                    &mut self.choice,
                                )? || old_choice != self.choice
                                {
                                    settings_changed = true;
                                    self.screen.notice(tr!(
                                        "Настройки подключения и модели применятся со следующего сообщения.",
                                        "Connection and model settings apply to the next message."
                                    ));
                                }
                            }
                            Some(("/reasoning", "")) => {
                                if let Ok(Some(resolved)) =
                                    self.resolve_effective(directory, self.screen.dialog_mode())
                                    && let Some(pick) = choose_reasoning(
                                        &mut self.screen,
                                        &resolved,
                                        !self.recovery,
                                    )?
                                {
                                    match pick {
                                        ui::ReasoningPick::Level(level) => {
                                            settings_changed |= live_reasoning(
                                                &mut self.screen,
                                                &resolved,
                                                &mut self.efforts,
                                                level,
                                            );
                                        }
                                        ui::ReasoningPick::EditLevels => {
                                            if edit_available_reasoning(
                                                &mut self.screen,
                                                &mut self.state,
                                                &mut self.model_files,
                                                &mut self.history,
                                                &resolved,
                                            )? {
                                                settings_changed = true;
                                                self.screen.notice(tr!(
                                                    "Доступные уровни сохранены и применятся со следующего сообщения.",
                                                    "Available levels saved and apply to the next message."
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            Some(("/reasoning", value)) => {
                                if let Some(level) = Reasoning::parse(value) {
                                    if let Ok(Some(resolved)) =
                                        self.resolve_effective(directory, self.screen.dialog_mode())
                                    {
                                        settings_changed |= live_reasoning(
                                            &mut self.screen,
                                            &resolved,
                                            &mut self.efforts,
                                            level,
                                        );
                                    }
                                } else {
                                    self.screen.notice(tr!(
                                        "Неизвестный уровень рассуждения.",
                                        "Unknown reasoning level."
                                    ));
                                }
                            }
                            Some(("/search", "")) => {
                                if search_menu(
                                    &mut self.screen,
                                    &mut self.state.web,
                                    &mut self.history,
                                )? {
                                    save(self.profile.work.path(), &self.state)?;
                                    self.profile.save_background()?;
                                }
                            }
                            Some(("/search", query)) => {
                                show_web_search(
                                    &mut self.screen,
                                    &self.state.web,
                                    &mut self.history,
                                    query,
                                )?;
                            }
                            _ if catalog::parse(&command).is_some_and(|(k, _)| k == "/cd") => {
                                let target_arg =
                                    catalog::parse(&command).map_or("", |(_, arg)| arg);
                                let resolved_dir = if target_arg.is_empty() {
                                    self.screen.pick_directory(
                                        directory,
                                        self.root,
                                        &self.profile.recent,
                                    )
                                } else {
                                    crate::folders::resolve_directory(directory, target_arg)
                                        .map(Some)
                                };
                                match resolved_dir {
                                    Ok(Some(next)) if next.starts_with(&self.bundle) => {
                                        self.screen.notice(tr!(
                                            "Выбери папку вне профиля KarryCode.",
                                            "Choose a folder outside the KarryCode profile."
                                        ));
                                    }
                                    Ok(Some(next)) if next != self.directory => {
                                        match self.screen.busy_cd_menu(&next)? {
                                            ui::BusyCdAction::Stop => {
                                                self.pending_cd = Some(next);
                                                self.runtime.retire(op_key);
                                                break;
                                            }
                                            ui::BusyCdAction::Wait => {
                                                self.pending_cd = Some(next);
                                                self.screen.notice(tr!(
                                                    "Папка сменится после завершения текущего хода.",
                                                    "Folder will change after the current turn finishes."
                                                ));
                                            }
                                            ui::BusyCdAction::NewTab => {
                                                self.pending_new_tab_cd = Some(next);
                                                self.screen.notice(tr!(
                                                    "Новая вкладка с выбранной папкой откроется после ответа.",
                                                    "A new tab in the selected folder will open after this reply."
                                                ));
                                            }
                                            ui::BusyCdAction::Cancel => {}
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error) => self.screen.notice(&format!("{error:#}")),
                                }
                            }
                            _ => {
                                self.screen.stage_input(command);
                                self.screen.notice(tr!(
                                    "Команда откроется после ответа.",
                                    "The command will open after the reply."
                                ));
                            }
                        }
                    }
                }
            }
            self.runtime.retire(op_key);
            let (output, reasoning, finished_reply, interrupted, err_msg) =
                if let Some(st) = self.runtime.state_mut(self.session_id) {
                    (
                        std::mem::take(&mut st.output),
                        std::mem::take(&mut st.reasoning),
                        st.finished_reply.take(),
                        st.interrupted,
                        st.error.take().map(|(m, _, _)| m),
                    )
                } else {
                    (String::new(), String::new(), None, false, None)
                };
            self.screen.reset_stream_escape();
            self.screen.track(&output, &reasoning);
            if canceled.load(Ordering::Relaxed) {
                self.images.clear();
                let partial = output.trim_start();
                let tool_text = (partial.starts_with('{') || partial.starts_with("```json"))
                    && partial.contains("\"action\"");
                if !partial.is_empty() && !tool_text {
                    self.history.push(Message {
                        role: "interrupted".into(),
                        content: output,
                        reasoning: None,
                        ..Default::default()
                    });
                }
                self.resume_turn = true;
                self.screen.notice(tr!(
                    "Запрос остановлен. /continue — продолжить.",
                    "Request stopped. Use /continue to resume."
                ));
                break;
            }
            let answer = match finished_reply {
                Some(value) => value,
                None => {
                    let estimated = (output.len() + reasoning.len()).div_ceil(4) as u32;
                    self.screen.record_reply(
                        input_tokens,
                        estimated,
                        true,
                        reply_started.elapsed().as_secs_f32(),
                    );
                    if interrupted && stream_retries == 0 {
                        stream_retries += 1;
                        self.screen.notice(tr!(
                            "Поток оборвался. Повторяю текущий запрос…",
                            "The stream disconnected. Retrying the current request…"
                        ));
                        continue;
                    }
                    self.images.clear();
                    let detail = if interrupted {
                        InterruptedStream.to_string()
                    } else {
                        err_msg.unwrap_or_else(|| "Provider worker stopped".into())
                    };
                    chat_error(
                        &mut self.history,
                        tr!("Ошибка провайдера", "Provider error"),
                        detail,
                    );
                    self.resume_turn = true;
                    self.screen.notice(tr!(
                        "Введи /continue, чтобы продолжить с текущего шага.",
                        "Enter /continue to resume from the current step."
                    ));
                    break;
                }
            };
            if stream_retries > 0 {
                self.screen.notice("");
                stream_retries = 0;
            }
            self.images.clear();
            let output_tokens = (answer.content.len()
                + reasoning.len().max(answer.raw_reasoning.len())
                + answer
                    .calls
                    .iter()
                    .map(|call| call.arguments.len())
                    .sum::<usize>())
            .div_ceil(4) as u32;
            self.screen.record_reply(
                answer.usage.input.unwrap_or(input_tokens),
                answer.usage.output.unwrap_or(output_tokens),
                answer.usage.input.is_none() || answer.usage.output.is_none(),
                reply_started.elapsed().as_secs_f32(),
            );
            let native = !answer.calls.is_empty() && !chat_only;
            let mut reasoning = answer.reasoning.clone();
            let mut public_summary = answer.public_summary.clone();
            if !native || !answer.content.is_empty() {
                let entry = self.history.len();
                let fallback = !chat_only && !native && parse_action(&answer.content).is_some();
                self.history.push(Message {
                    role: if native { "narration" } else { "assistant" }.into(),
                    content: answer.content.clone(),
                    reasoning: reasoning.take(),
                    public_summary: public_summary.take(),
                    ..Default::default()
                });
                if !native && !fallback {
                    if self.planning && (!answer.content.trim().is_empty() || !draft.is_empty()) {
                        self.proposed_plan = Some(if draft.is_empty() {
                            answer.content.clone()
                        } else {
                            format!("{}\n\n{}", draft.render(), answer.content.trim())
                        });
                        self.screen
                            .notice(tr!("/code — проверить план.", "/code to review the plan."));
                    }
                    self.history[entry].receipt = self.screen.finish_turn();
                    if !answer.raw_reasoning.is_empty() {
                        self.wire.insert(entry, answer);
                    }
                    break;
                }
            }

            let (canceled_tool, changed) = self.tool_round(ToolRound {
                answer,
                native,
                reasoning,
                public_summary,
                directory,
                label,
                turn_provider,
                mode,
                installed_tools: &installed_tools,
                draft: &mut draft,
                repeated_failure: &mut repeated_failure,
            })?;
            settings_changed |= changed;
            if canceled_tool {
                self.resume_turn = true;
                self.screen.notice(tr!(
                    "Шаг остановлен. /tasks — прогресс, /continue — продолжить.",
                    "Step stopped. Use /tasks for progress or /continue to resume."
                ));
                break;
            }
            step += 1;
            if step == MAX_TOOL_ROUNDS {
                self.resume_turn = true;
                self.screen.notice(tr!(
                    "Достигнут лимит шагов с инструментами. /continue — продолжить.",
                    "Tool-step limit reached. Use /continue to resume."
                ));
            }
        }

        self.plan = draft;
        Ok(settings_changed)
    }
}
