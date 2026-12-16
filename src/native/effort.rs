use super::{
    DialogMode, Provider, Reasoning, Session, State, apply_reasoning, model_config,
    models::{Connection, ModelSettings},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(in crate::native) struct Efforts {
    #[serde(default, flatten)]
    entries: BTreeMap<String, Reasoning>,
}

impl Efforts {
    fn key(id: u32, model: &str) -> String {
        format!("{id}:{model}")
    }

    pub(in crate::native) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::native) fn set(&mut self, id: u32, model: &str, level: Reasoning) {
        self.entries.insert(Self::key(id, model), level);
    }

    pub(in crate::native) fn get(&self, id: u32, model: &str) -> Option<Reasoning> {
        self.entries.get(&Self::key(id, model)).copied()
    }

    pub(in crate::native) fn freeze(
        &self,
        id: u32,
        model: &str,
        allowed: &[Reasoning],
        fallback: Reasoning,
    ) -> Result<Reasoning> {
        if let Some(explicit) = self.get(id, model) {
            ensure!(
                allowed.contains(&explicit),
                trf!(
                    "Уровень рассуждений {} недоступен для модели {}.",
                    "Reasoning level {} is not available for model {}.",
                    explicit.label(),
                    model
                )
            );
            return Ok(explicit);
        }
        if allowed.contains(&fallback) {
            Ok(fallback)
        } else {
            Ok(Reasoning::ProviderDefault)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::native) enum Source {
    Chat,
    Project,
    Profile,
}

#[allow(dead_code)]
#[derive(Clone)]
pub(in crate::native) struct Resolved {
    pub provider: Provider,
    pub allowed: Vec<Reasoning>,
    pub source: Source,
    pub warning: Option<String>,
    pub saved_index: usize,
}

pub(in crate::native) fn allowed_levels(
    settings: &ModelSettings,
    connection: &Connection,
) -> Vec<Reasoning> {
    let mut allowed = settings.available_reasoning(connection);
    let mut probe_settings = settings.clone();
    allowed.retain(|&level| {
        if level == Reasoning::ProviderDefault {
            return true;
        }
        probe_settings.reasoning = level;
        let mut provider = probe_settings.resolve(connection, DialogMode::Chat);
        // Check wire/API compatibility without re-triggering allowed_reasoning check.
        provider.allowed_reasoning.clear();
        apply_reasoning(&provider, &mut json!({})).is_ok()
    });
    if !allowed.contains(&Reasoning::ProviderDefault) {
        allowed.insert(0, Reasoning::ProviderDefault);
    }
    allowed
}

fn push_warning(target: &mut Option<String>, message: String) {
    match target {
        Some(existing) => {
            existing.push('\n');
            existing.push_str(&message);
        }
        None => *target = Some(message),
    }
}

#[allow(dead_code)]
pub(in crate::native) fn resolve(
    state: &State,
    root: &Path,
    session: &Session,
) -> Result<Option<Resolved>> {
    resolve_in(state, root, session, session.mode, false)
}

pub(in crate::native) fn resolve_in(
    state: &State,
    root: &Path,
    session: &Session,
    mode: DialogMode,
    recovery: bool,
) -> Result<Option<Resolved>> {
    if recovery {
        let Some(saved_index) = state.active_model else {
            return Ok(None);
        };
        let Some(saved) = state.models.get(saved_index) else {
            return Ok(None);
        };
        let Some(connection) = state.connection(saved.connection) else {
            return Ok(None);
        };
        let mut settings = saved.settings.clone();
        let allowed = allowed_levels(&settings, connection);
        let mut warning = None;
        if !allowed.contains(&settings.reasoning) {
            let old = settings.reasoning;
            settings.reasoning = Reasoning::ProviderDefault;
            push_warning(
                &mut warning,
                trf!(
                    "Уровень рассуждений {} недоступен для модели {} и сброшен в «по умолчанию».",
                    "Reasoning level {} is unavailable for {} and was reset to provider default.",
                    old.label(),
                    settings.model
                ),
            );
        }
        let mut provider = settings.resolve(connection, DialogMode::Chat);
        provider.allowed_reasoning = allowed.clone();
        model_config::check_ready(state, &provider)?;
        apply_reasoning(&provider, &mut json!({}))?;
        return Ok(Some(Resolved {
            provider,
            allowed,
            source: Source::Profile,
            warning,
            saved_index,
        }));
    }

    let (approved_project, mut warning) = model_config::inspect_project(state, root);
    let project_resolved = approved_project
        .as_ref()
        .map(|approval| {
            model_config::project_settings(state, approval)
                .with_context(|| model_config::project_path(root).display().to_string())
        })
        .transpose();

    let (saved_index, mut settings, source, project_reasoning) =
        if let Some(choice) = &session.model {
            let saved_index = model_config::index_of(state, choice)?;
            let saved = &state.models[saved_index];
            let proj_level = project_resolved.as_ref().ok().and_then(|opt| {
                opt.as_ref().and_then(|proj| {
                    let proj_saved = &state.models[proj.saved_index];
                    (proj_saved.connection == saved.connection
                        && proj_saved.settings.model == saved.settings.model)
                        .then_some(proj.reasoning)
                        .flatten()
                })
            });
            (
                saved_index,
                saved.settings.clone(),
                Source::Chat,
                proj_level,
            )
        } else if let Some(proj) = project_resolved? {
            (
                proj.saved_index,
                proj.settings,
                Source::Project,
                proj.reasoning,
            )
        } else if let Some(saved_index) = state.active_model {
            let Some(saved) = state.models.get(saved_index) else {
                return Ok(None);
            };
            (saved_index, saved.settings.clone(), Source::Profile, None)
        } else {
            return Ok(None);
        };

    let saved = &state.models[saved_index];
    let connection = state
        .connection(saved.connection)
        .context(tr!("Провайдер модели не найден", "Unknown model provider"))?;
    let allowed = allowed_levels(&settings, connection);

    // Priority: chat session override -> matching approved project reasoning -> profile reasoning
    let fallback = project_reasoning.unwrap_or(settings.reasoning);
    let desired = session
        .efforts
        .get(connection.id, &settings.model)
        .unwrap_or(fallback);
    match session
        .efforts
        .freeze(connection.id, &settings.model, &allowed, fallback)
    {
        Ok(frozen) if frozen == desired => {
            settings.reasoning = frozen;
        }
        Ok(frozen) => {
            settings.reasoning = frozen;
            push_warning(
                &mut warning,
                trf!(
                    "Уровень рассуждений {} недоступен для модели {} и сброшен в «по умолчанию».",
                    "Reasoning level {} is unavailable for {} and was reset to provider default.",
                    desired.label(),
                    settings.model
                ),
            );
        }
        Err(_) => {
            settings.reasoning = Reasoning::ProviderDefault;
            push_warning(
                &mut warning,
                trf!(
                    "Уровень рассуждений {} недоступен для модели {} и сброшен в «по умолчанию».",
                    "Reasoning level {} is unavailable for {} and was reset to provider default.",
                    desired.label(),
                    settings.model
                ),
            );
        }
    }

    let mut provider = settings.resolve(connection, mode);
    provider.allowed_reasoning = allowed.clone();
    model_config::check_ready(state, &provider)?;
    apply_reasoning(&provider, &mut json!({}))?;
    Ok(Some(Resolved {
        provider,
        allowed,
        source,
        warning,
        saved_index,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{
        Message, ReasoningApi, WireCalls,
        models::{Protocol, ReasoningLevel, SavedModel},
        provider::{RequestMode, prepare_work_request, request},
    };
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    #[test]
    fn tui12_05_frozen() {
        use Reasoning::{High, Low, ProviderDefault as D};
        let mut e = Efforts::default();
        e.set(7, "m", High);
        let turn = e.freeze(7, "m", &[D, High], D).unwrap();
        e.set(7, "m", Low);
        assert_eq!(turn, High);
        assert_eq!(e.freeze(8, "m", &[D, High], D).unwrap(), D);
        assert!(e.freeze(7, "m", &[D], D).is_err());
    }

    fn base_state(protocol: Protocol, url: &str) -> State {
        let mut state = State::default();
        state.connections.push(Connection {
            id: 1,
            name: "One".into(),
            url: url.into(),
            key: "k1".into(),
            protocol,
        });
        state.connections.push(Connection {
            id: 2,
            name: "Two".into(),
            url: url.into(),
            key: "k2".into(),
            protocol,
        });
        state.models.push(SavedModel {
            connection: 1,
            settings: ModelSettings {
                name: "shared".into(),
                model: "shared-id".into(),
                context: 64_000,
                input: 64_000,
                output: 8_192,
                vision: Some(false),
                reasoning: Reasoning::ProviderDefault,
                reasoning_api: ReasoningApi::Auto,
                reasoning_levels: None,
                enabled_reasoning: None,
            },
        });
        state.models.push(SavedModel {
            connection: 2,
            settings: ModelSettings {
                name: "shared-two".into(),
                model: "shared-id".into(),
                context: 64_000,
                input: 64_000,
                output: 8_192,
                vision: Some(false),
                reasoning: Reasoning::ProviderDefault,
                reasoning_api: ReasoningApi::Auto,
                reasoning_levels: None,
                enabled_reasoning: Some(vec![Reasoning::High]),
            },
        });
        state.active_model = Some(0);
        state
    }

    #[test]
    fn tui12_05_enabled_none_empty_single_and_two_connections() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut state = base_state(Protocol::ChatCompletions, "http://127.0.0.1:9/v1");
        let mut session = Session::default();

        // enabled_reasoning = None -> full API preset list
        let r_none = resolve(&state, tmp.path(), &session)?.unwrap();
        assert!(r_none.allowed.contains(&Reasoning::ProviderDefault));
        assert!(r_none.allowed.contains(&Reasoning::Low));
        assert!(r_none.allowed.contains(&Reasoning::High));

        // enabled_reasoning = Some([]) -> only ProviderDefault
        state.models[0].settings.enabled_reasoning = Some(vec![]);
        state.models[0].settings.reasoning = Reasoning::High;
        let r_empty = resolve(&state, tmp.path(), &session)?.unwrap();
        assert_eq!(r_empty.allowed, vec![Reasoning::ProviderDefault]);
        assert_eq!(r_empty.provider.reasoning, Reasoning::ProviderDefault);
        assert!(r_empty.warning.is_some());

        // Same model ID on connection 2 has independent enabled_reasoning = Some([High]) and independent Efforts
        session.efforts.set(1, "shared-id", Reasoning::Low);
        session.efforts.set(2, "shared-id", Reasoning::High);
        let choice2 = model_config::choice_at(&state, 1);
        session.model = choice2;
        let r_two = resolve(&state, tmp.path(), &session)?.unwrap();
        assert_eq!(r_two.source, Source::Chat);
        assert_eq!(
            r_two.allowed,
            vec![Reasoning::ProviderDefault, Reasoning::High]
        );
        assert_eq!(r_two.provider.reasoning, Reasoning::High);
        assert!(r_two.warning.is_none());

        // Recovery (--safe) ignores session model and session efforts and uses profile default
        let r_safe = resolve_in(&state, tmp.path(), &session, DialogMode::Agent, true)?.unwrap();
        assert_eq!(r_safe.source, Source::Profile);
        assert_eq!(r_safe.provider.connection.id, 1);
        assert!(r_safe.provider.chat_only);
        assert_eq!(r_safe.provider.reasoning, Reasoning::ProviderDefault);

        // Session restart round-trip preserves Efforts
        let serialized = serde_json::to_string(&session)?;
        let reloaded: Session = serde_json::from_str(&serialized)?;
        assert_eq!(reloaded.efforts, session.efforts);
        Ok(())
    }

    fn spawn_mock_receiver(
        protocol: Protocol,
    ) -> Result<(
        String,
        Arc<AtomicUsize>,
        thread::JoinHandle<Vec<serde_json::Value>>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handle = thread::spawn(move || {
            let mut bodies = Vec::new();
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => return bodies,
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            if let Some(end) = header_end {
                let body = &raw[end..(end + content_len).min(raw.len())];
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) {
                    bodies.push(val);
                }
            }
            let sse = match protocol {
                Protocol::ChatCompletions => {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
                }
                Protocol::Responses => {
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\"}\n\n"
                }
                Protocol::AnthropicMessages => {
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n"
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
            bodies
        });
        Ok((format!("http://{addr}/v1"), hits, handle))
    }

    #[test]
    fn tui12_05_local_receiver_all_three_protocols_and_zero_disallowed_requests() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let history = vec![Message {
            role: "user".into(),
            content: "hi".into(),
            ..Default::default()
        }];

        // 1. Disallowed explicit level -> 0 HTTP requests sent
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let hits = Arc::new(AtomicUsize::new(0));
        let mut state = base_state(Protocol::ChatCompletions, &url);
        state.models[0].settings.enabled_reasoning = Some(vec![Reasoning::Low]);
        let session = Session::default();
        let resolved = resolve(&state, tmp.path(), &session)?.unwrap();
        let mut provider = resolved.provider.clone();
        provider.reasoning = Reasoning::High; // disallowed!
        assert!(
            prepare_work_request(
                &provider,
                &history,
                RequestMode::default(),
                "",
                &WireCalls::new()
            )
            .is_err()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        drop(listener);

        // 2. ChatCompletions with custom wire mapping & max
        let (url, hits, handle) = spawn_mock_receiver(Protocol::ChatCompletions)?;
        let mut state = base_state(Protocol::ChatCompletions, &url);
        state.models[0].settings.reasoning_api = ReasoningApi::Custom;
        state.models[0].settings.reasoning_levels = Some(vec![
            ReasoningLevel {
                level: Reasoning::Off,
                wire: Some("none".into()),
            },
            ReasoningLevel {
                level: Reasoning::Max,
                wire: Some("extreme".into()),
            },
        ]);
        let mut session = Session::default();
        session.efforts.set(1, "shared-id", Reasoning::Max);
        let resolved = resolve(&state, tmp.path(), &session)?.unwrap();
        // Mutating session efforts after resolving does NOT change frozen resolved.provider!
        session.efforts.set(1, "shared-id", Reasoning::Off);
        let plan = prepare_work_request(
            &resolved.provider,
            &history,
            RequestMode::default(),
            "",
            &WireCalls::new(),
        )?;
        let (tx, _rx) = mpsc::channel();
        let _ = request(&resolved.provider, &plan, &AtomicBool::new(false), tx)?;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let bodies = handle.join().unwrap();
        assert_eq!(bodies[0]["reasoning_effort"], "extreme");

        // 3. Responses protocol with High
        let (url, hits, handle) = spawn_mock_receiver(Protocol::Responses)?;
        let state = base_state(Protocol::Responses, &url);
        let mut session = Session::default();
        session.efforts.set(1, "shared-id", Reasoning::High);
        let resolved = resolve(&state, tmp.path(), &session)?.unwrap();
        let plan = prepare_work_request(
            &resolved.provider,
            &history,
            RequestMode::default(),
            "",
            &WireCalls::new(),
        )?;
        let (tx, _rx) = mpsc::channel();
        let _ = request(&resolved.provider, &plan, &AtomicBool::new(false), tx)?;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let bodies = handle.join().unwrap();
        assert_eq!(bodies[0]["reasoning"]["effort"], "high");

        // 4. AnthropicMessages adaptive with off & max
        let (url, hits, handle) = spawn_mock_receiver(Protocol::AnthropicMessages)?;
        let mut state = base_state(Protocol::AnthropicMessages, &url);
        state.models[0].settings.reasoning_api = ReasoningApi::Adaptive;
        let mut session = Session::default();
        session.efforts.set(1, "shared-id", Reasoning::Max);
        let resolved = resolve(&state, tmp.path(), &session)?.unwrap();
        let plan = prepare_work_request(
            &resolved.provider,
            &history,
            RequestMode::default(),
            "",
            &WireCalls::new(),
        )?;
        let (tx, _rx) = mpsc::channel();
        let _ = request(&resolved.provider, &plan, &AtomicBool::new(false), tx)?;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let bodies = handle.join().unwrap();
        assert_eq!(bodies[0]["thinking"]["type"], "adaptive");
        assert_eq!(bodies[0]["output_config"]["effort"], "max");

        // Verify Off with explicit wire mapping on Anthropic sends thinking disabled
        state.models[0].settings.reasoning_levels = Some(vec![ReasoningLevel {
            level: Reasoning::Off,
            wire: Some("off".into()),
        }]);
        session.efforts.set(1, "shared-id", Reasoning::Off);
        let resolved_off = resolve(&state, tmp.path(), &session)?.unwrap();
        let plan_off = prepare_work_request(
            &resolved_off.provider,
            &history,
            RequestMode::default(),
            "",
            &WireCalls::new(),
        )?;
        assert_eq!(plan_off.body["thinking"]["type"], "disabled");
        Ok(())
    }
}
