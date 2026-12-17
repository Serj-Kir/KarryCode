use super::super::{
    Message, Provider, Reasoning, ReasoningApi, State, compact, extensions, models::Protocol,
    prompts, tools,
};
use super::stream::Reply;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

#[derive(Debug)]
pub(in crate::native) struct RequestPlan {
    pub(in crate::native) suffix: &'static str,
    pub(in crate::native) body: Value,
    pub(in crate::native) input_tokens: u32,
}

#[derive(Clone, Copy)]
pub(in crate::native) struct RequestMode {
    pub(in crate::native) diagnose: bool,
    pub(in crate::native) planning: bool,
    pub(in crate::native) worker: bool,
    pub(in crate::native) delegate_limit: u8,
    pub(in crate::native) desktop: bool,
    pub(in crate::native) headless: bool,
    pub(in crate::native) creator: bool,
    pub(in crate::native) browser: bool,
    pub(in crate::native) search: bool,
    pub(in crate::native) mcp: bool,
}

impl Default for RequestMode {
    fn default() -> Self {
        Self {
            diagnose: false,
            planning: false,
            worker: false,
            delegate_limit: 2,
            desktop: cfg!(windows),
            headless: false,
            creator: false,
            browser: true,
            search: true,
            mcp: true,
        }
    }
}

impl State {
    pub(in crate::native) fn request_mode(
        &self,
        provider: &Provider,
        diagnose: bool,
        planning: bool,
    ) -> RequestMode {
        RequestMode {
            diagnose,
            planning,
            worker: false,
            delegate_limit: self.settings.delegate_limit(provider.connection.id),
            desktop: cfg!(windows) && self.settings.desktop,
            search: self.web.enabled(),
            ..Default::default()
        }
    }
}

pub(in crate::native) type WireCalls = std::collections::BTreeMap<usize, Reply>;

fn replay_tools(
    provider: &Provider,
    body: &mut Value,
    history: &[Message],
    wire: &WireCalls,
) -> Result<()> {
    if provider.chat_only {
        return Ok(());
    }
    let keep_reasoning =
        !provider.responses() && !provider.anthropic() && provider.uses_deepseek_reasoning();
    if wire.is_empty() && !keep_reasoning {
        return Ok(());
    }
    let field = if provider.responses() {
        "input"
    } else {
        "messages"
    };
    let mut out = Vec::new();
    if !provider.responses()
        && !provider.anthropic()
        && let Some(system) = body[field].get(0)
    {
        out.push(system.clone());
    }
    let mut index = 0;
    while let Some(message) = history.get(index) {
        let turn = wire.get(&index);
        if let Some(turn) = turn.filter(|turn| !turn.calls.is_empty()) {
            // Per call the turn recorded two history messages: the call, then its result.
            let results = (0..turn.calls.len())
                .map(|call| history.get(index + call * 2 + 1))
                .collect::<Option<Vec<_>>>()
                .context("Recorded tool turn does not match the chat history")?;
            if provider.responses() {
                out.extend(turn.wire_blocks.iter().cloned());
                if !turn.content.is_empty() {
                    out.push(json!({"role":"assistant","content":turn.content}));
                }
                out.extend(turn.calls.iter().map(|call| {
                    let (name, input) = tools::replay(&call.name, &call.arguments);
                    json!({
                        "type":"function_call","call_id":call.id,"name":name,"arguments":input.to_string()
                    })
                }));
                out.extend(turn.calls.iter().zip(results).map(|(call, result)| {
                    json!({
                        "type":"function_call_output","call_id":call.id,"output":result.content
                    })
                }));
            } else if provider.anthropic() {
                let mut content = turn.wire_blocks.clone();
                if !turn.content.is_empty() {
                    content.push(json!({"type":"text","text":turn.content}));
                }
                content.extend(turn.calls.iter().map(|call| {
                    let (name, input) = tools::replay(&call.name, &call.arguments);
                    json!({"type":"tool_use","id":call.id,"name":name,"input":input})
                }));
                let results: Vec<_> = turn
                    .calls
                    .iter()
                    .zip(results)
                    .map(|(call, result)| {
                        json!({
                            "type":"tool_result","tool_use_id":call.id,"content":result.content
                        })
                    })
                    .collect();
                out.push(json!({"role":"assistant","content":content}));
                out.push(json!({"role":"user","content":results}));
            } else {
                let calls: Vec<_> = turn.calls.iter().map(|call| {
                    let (name, input) = tools::replay(&call.name, &call.arguments);
                    json!({
                        "id":call.id,"type":"function","function":{"name":name,"arguments":input.to_string()}
                    })
                }).collect();
                let mut assistant =
                    json!({"role":"assistant","content":turn.content,"tool_calls":calls});
                if keep_reasoning {
                    assistant["reasoning_content"] = json!(turn.raw_reasoning);
                }
                out.push(assistant);
                out.extend(turn.calls.iter().zip(results).map(|(call, result)| {
                    json!({
                        "role":"tool","tool_call_id":call.id,"content":result.content
                    })
                }));
            }
            index += turn.calls.len() * 2;
        } else {
            if message.for_provider() {
                let mut entry = user_message_json(provider, message);
                if keep_reasoning && message.role == "assistant" {
                    entry["reasoning_content"] = json!(
                        turn.map(|turn| turn.raw_reasoning.as_str())
                            .or(message.reasoning.as_deref())
                            .unwrap_or("")
                    );
                }
                out.push(entry);
            }
            index += 1;
        }
    }
    body[field] = json!(out);
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) struct Visual {
    pub(in crate::native) mime: String,
    pub(in crate::native) data: String,
}

fn user_message_json(provider: &Provider, message: &Message) -> Value {
    let has_images = message
        .user_parts
        .iter()
        .any(|p| matches!(p, super::super::draft::PreparedPart::Image { .. }));
    if message.role == "user" && has_images && provider.vision {
        let protocol = provider.connection.protocol;
        let blocks: Vec<Value> = message
            .user_parts
            .iter()
            .filter_map(|part| match part {
                super::super::draft::PreparedPart::Text(text) if !text.is_empty() => {
                    let kind = if provider.responses() {
                        "input_text"
                    } else {
                        "text"
                    };
                    Some(json!({"type": kind, "text": text}))
                }
                super::super::draft::PreparedPart::Image { visual, .. } => {
                    Some(super::super::media::block(protocol, visual))
                }
                _ => None,
            })
            .collect();
        return json!({"role": "user", "content": blocks});
    }
    json!({"role": message.role, "content": message.content})
}

pub(in crate::native) fn attach_image(provider: &Provider, body: &mut Value, image: &Visual) {
    if !provider.vision {
        return;
    }
    let data_url = format!("data:{};base64,{}", image.mime, image.data);
    if provider.responses() {
        if let Some(input) = body["input"].as_array_mut() {
            input.push(json!({"role":"user","content":[{"type":"input_text","text":"Screenshot from the last tool call"},{"type":"input_image","image_url":data_url}]}));
        }
    } else if let Some(messages) = body["messages"].as_array_mut() {
        if provider.anthropic() {
            messages.push(json!({"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":image.mime,"data":image.data}}]}));
        } else {
            messages.push(json!({"role":"user","content":[{"type":"image_url","image_url":{"url":data_url}}]}));
        }
    }
}

pub(in crate::native) fn apply_reasoning(provider: &Provider, body: &mut Value) -> Result<()> {
    let selected = provider.reasoning;
    if provider.reasoning_api == ReasoningApi::None || selected == Reasoning::ProviderDefault {
        return Ok(());
    }
    if !provider.allowed_reasoning.is_empty() {
        ensure!(
            provider.allowed_reasoning.contains(&selected),
            trf!(
                "Уровень рассуждений {} отключён для этой модели. Настрой список через /model → F3.",
                "Reasoning level {} is disabled for this model. Configure it in /model → F3.",
                selected.label()
            )
        );
    }
    let declared = provider
        .reasoning_levels
        .as_ref()
        .and_then(|levels| levels.iter().find(|option| option.level == selected));
    ensure!(
        provider.reasoning_levels.is_none() || declared.is_some() || selected == Reasoning::Off,
        trf!(
            "Уровень reasoning {} не указан для этой модели. Настрой его в /model.",
            "Reasoning level {} is not configured for this model. Edit it in /model.",
            selected.label()
        )
    );
    let wire = declared.and_then(|option| option.wire.as_deref());
    if provider.uses_deepseek_reasoning() {
        let enabled = selected != Reasoning::Off;
        let level = if !enabled {
            "none"
        } else {
            wire.unwrap_or(match selected {
                Reasoning::Low => "low",
                Reasoning::Medium | Reasoning::High | Reasoning::Xhigh => "high",
                Reasoning::Max | Reasoning::Ultra => "max",
                Reasoning::ProviderDefault | Reasoning::Off => "none",
            })
        };
        if provider.responses() {
            body["reasoning"] = json!({"effort":level});
        } else {
            body["thinking"] = json!({"type": if enabled { "enabled" } else { "disabled" }});
            if enabled {
                if provider.anthropic() {
                    body["output_config"] = json!({"effort":level});
                } else {
                    body["reasoning_effort"] = json!(level);
                }
            }
        }
        return Ok(());
    }
    if selected == Reasoning::Off && wire.is_none() {
        return Ok(());
    }
    let level = wire.or_else(|| selected.level()).context(tr!(
        "Не указан уровень рассуждения",
        "Reasoning level is missing"
    ))?;
    ensure!(
        selected != Reasoning::Ultra
            || wire.is_some()
            || (provider.reasoning_api == ReasoningApi::Custom
                && !provider.anthropic()
                && !provider.responses()),
        tr!(
            "Для ultra выбери кастомный API reasoning.",
            "Select the custom reasoning API for ultra."
        )
    );
    if provider.anthropic() && selected == Reasoning::Off {
        body["thinking"] = json!({"type":"disabled"});
    } else if provider.anthropic() && provider.reasoning_api == ReasoningApi::Adaptive {
        body["thinking"] = json!({"type":"adaptive"});
        body["output_config"] = json!({"effort":level});
    } else if provider.anthropic() {
        let budget = selected.budget().context(tr!(
            "Для xhigh или max выбери адаптивный режим Anthropic",
            "Select Anthropic adaptive mode for xhigh or max"
        ))?;
        ensure!(
            provider.output_limit() > budget,
            trf!(
                "Лимит выхода {} должен быть больше бюджета reasoning {}",
                "Output limit {} must be greater than the reasoning budget {}",
                provider.output_limit(),
                budget
            )
        );
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
    } else if provider.responses() {
        body["reasoning"] = json!({"effort":level,"summary":"auto"});
    } else {
        let object = match provider.reasoning_api {
            ReasoningApi::Object => true,
            ReasoningApi::Auto => provider.connection.host_is("openrouter.ai"),
            ReasoningApi::Effort
            | ReasoningApi::Adaptive
            | ReasoningApi::DeepSeek
            | ReasoningApi::Custom
            | ReasoningApi::None => false,
        };
        if object {
            body["reasoning"] = json!({"effort": level});
        } else {
            body["reasoning_effort"] = json!(level);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::native) fn prepare_request(
    provider: &Provider,
    history: &[Message],
    diagnose: bool,
    extra: &str,
    wire: &WireCalls,
) -> Result<RequestPlan> {
    prepare_work_request(
        provider,
        history,
        RequestMode {
            diagnose,
            ..Default::default()
        },
        extra,
        wire,
    )
}

pub(in crate::native) fn prepare_work_request(
    provider: &Provider,
    history: &[Message],
    mode: RequestMode,
    extra: &str,
    wire: &WireCalls,
) -> Result<RequestPlan> {
    prepare_work_request_with_extensions(provider, history, mode, extra, wire, &[])
}

pub(in crate::native) fn prepare_work_request_with_extensions(
    provider: &Provider,
    history: &[Message],
    mode: RequestMode,
    extra: &str,
    wire: &WireCalls,
    extensions: &[extensions::Tool],
) -> Result<RequestPlan> {
    let system = prompts::system(provider, mode, extra);
    let total: usize = history
        .iter()
        .filter(|message| message.for_provider())
        .map(|message| message.content.len())
        .sum();
    if total > compact::HISTORY_BYTES {
        return Err(compact::HistoryTooLarge.into());
    }
    if let Some(last_user) = history
        .iter()
        .rev()
        .find(|message| message.role == "user" && !message.content.starts_with("Tool result"))
    {
        ensure!(
            super::super::draft::serialized_text_bytes(&last_user.content)
                <= super::super::draft::MESSAGE_LIMIT,
            tr!(
                "Сообщение пользователя после JSON-упаковки превышает 512 КиБ.",
                "The JSON-serialized user message exceeds 512 KiB."
            )
        );
    }
    let mut messages: Vec<Value> = history
        .iter()
        .filter(|message| message.for_provider())
        .map(|message| user_message_json(provider, message))
        .collect();
    let (suffix, mut body) = if provider.responses() {
        (
            "responses",
            json!({"model":provider.model,"instructions":system,"input":messages,"stream":true,"store":false,"include":["reasoning.encrypted_content"]}),
        )
    } else if provider.anthropic() {
        (
            "messages",
            json!({"model":provider.model,"system":system,"messages":messages,"stream":true}),
        )
    } else {
        messages.insert(0, json!({"role":"system","content":system}));
        let mut body = json!({"model":provider.model,"messages":messages,"stream":true});
        if super::http::stream_options_supported(&provider.connection.url) {
            body["stream_options"] = json!({"include_usage": true});
        }
        ("chat/completions", body)
    };
    apply_reasoning(provider, &mut body)?;
    if !provider.chat_only {
        if provider.responses() {
            body["parallel_tool_calls"] = json!(false);
        }
        body["tools"] = tools::request_tools(provider, mode, extensions);
    }
    replay_tools(provider, &mut body, history, wire)?;
    let input_tokens = constrain_request(provider, &mut body)?;
    Ok(RequestPlan {
        suffix,
        body,
        input_tokens,
    })
}

#[cfg(test)]
pub(in crate::native) fn build_request(
    provider: &Provider,
    history: &[Message],
    diagnose: bool,
    extra: &str,
) -> Result<RequestPlan> {
    prepare_request(provider, history, diagnose, extra, &WireCalls::new())
}

#[derive(Debug)]
pub(in crate::native) struct InputLimitExceeded {
    estimated: u32,
    limit: u32,
}

impl std::fmt::Display for InputLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&trf!(
            "Вход модели ~{} токенов, а лимит {}. Введи /compact, начни /new или уменьши вложения. Лимит входа меняется в /model.",
            "Model input is ~{} tokens but the limit is {}. Use /compact, start /new or attach less. The input limit is edited in /model.",
            self.estimated,
            self.limit
        ))
    }
}

impl std::error::Error for InputLimitExceeded {}

pub(in crate::native) fn input_estimate(request: &Result<RequestPlan>) -> Option<u32> {
    match request {
        Ok(plan) => Some(plan.input_tokens),
        Err(error) => error
            .downcast_ref::<InputLimitExceeded>()
            .map(|exceeded| exceeded.estimated)
            .or_else(|| {
                error
                    .downcast_ref::<OutputSpaceExceeded>()
                    .map(|exceeded| exceeded.estimated)
            }),
    }
}

#[derive(Debug)]
pub(in crate::native) struct OutputSpaceExceeded {
    estimated: u32,
    pub(in crate::native) available: u32,
    pub(in crate::native) reasoning_budget: u32,
}

impl std::fmt::Display for OutputSpaceExceeded {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reasoning_budget == 0 {
            out.write_str(tr!(
                "В окне контекста не осталось места для ответа. Начни /new или уменьши вложения.",
                "The context window has no room for a reply. Start /new or attach less."
            ))
        } else {
            out.write_str(&trf!(
                "Для выхода доступно ~{} токенов, а бюджет reasoning — {}. Уменьши вход или уровень в /reasoning.",
                "Around {} output tokens are available, and the reasoning budget is {}. Shorten the input or lower /reasoning.",
                self.available,
                self.reasoning_budget
            ))
        }
    }
}

impl std::error::Error for OutputSpaceExceeded {}

pub(in crate::native) fn available_output(
    context: u32,
    input_limit: u32,
    output_limit: u32,
    used: u32,
) -> u32 {
    if used > input_limit {
        0
    } else {
        output_limit.min(context.saturating_sub(used))
    }
}

pub(super) fn output_field(provider: &Provider) -> &'static str {
    match provider.connection.protocol {
        Protocol::Responses => "max_output_tokens",
        Protocol::ChatCompletions if provider.connection.host_is("api.openai.com") => {
            "max_completion_tokens"
        }
        Protocol::ChatCompletions | Protocol::AnthropicMessages => "max_tokens",
    }
}

pub(in crate::native) fn constrain_request(provider: &Provider, body: &mut Value) -> Result<u32> {
    let input_tokens = u32::try_from(body.to_string().len().div_ceil(4))
        .unwrap_or(u32::MAX)
        .saturating_add(128);
    let limit = provider.input_limit();
    if input_tokens > limit {
        return Err(InputLimitExceeded {
            estimated: input_tokens,
            limit,
        }
        .into());
    }
    let field = output_field(provider);
    let requested = body[field]
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .unwrap_or(provider.output_limit());
    let output = available_output(provider.context_limit(), limit, requested, input_tokens);
    let reasoning_budget = body["thinking"]["budget_tokens"]
        .as_u64()
        .unwrap_or_default() as u32;
    if output <= reasoning_budget {
        return Err(OutputSpaceExceeded {
            estimated: input_tokens,
            available: output,
            reasoning_budget,
        }
        .into());
    }
    body[field] = json!(output);
    Ok(input_tokens)
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::native::{
        Connection, Session,
        draft::{self, Draft, ImagePart, Part},
    };
    use std::io::Cursor;

    fn mini_png() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn tui12_11_multimodal_three_protocols_no_dup_no_disk_base64() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let png = mini_png();
        std::fs::write(dir.path().join("shot.png"), &png)?;
        let mut d = Draft::default();
        d.insert("before ");
        d.insert_part(Part::Image(ImagePart {
            label: "shot.png".into(),
            path: Some("shot.png".into()),
            decoded: None,
        }));
        d.insert(" after");
        let prepared = draft::prepare(dir.path(), &d, true)?;
        assert!(prepared.has_images());
        assert_eq!(prepared.parts.len(), 3);
        let b64_snippet = match &prepared.parts[1] {
            draft::PreparedPart::Image { visual, .. } => visual.data.clone(),
            _ => unreachable!(),
        };

        let msg = Message {
            role: "user".into(),
            content: prepared.content.clone(),
            display: prepared.display.clone(),
            user_parts: prepared.parts.clone(),
            ..Default::default()
        };

        // Verify Session JSON never serializes base64 image data!
        let session = Session {
            messages: vec![msg.clone()],
            ..Default::default()
        };
        let disk_json = serde_json::to_string(&session)?;
        assert!(!disk_json.contains(&b64_snippet));
        assert!(disk_json.contains("[shot.png]"));

        // Verify all 3 protocols preserve ordered [text, image, text] AND don't duplicate on tool replay
        let mut wire = WireCalls::new();
        wire.insert(
            1,
            super::super::Reply {
                content: String::new(),
                reasoning: None,
                public_summary: None,
                raw_reasoning: String::new(),
                calls: vec![super::super::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                }],
                wire_blocks: Vec::new(),
                usage: super::super::Usage::default(),
            },
        );
        let history = vec![
            msg,
            Message {
                role: "assistant".into(),
                content: String::new(),
                ..Default::default()
            },
            Message {
                role: "user".into(),
                content: "Tool result\nok".into(),
                ..Default::default()
            },
        ];

        for protocol in [
            Protocol::ChatCompletions,
            Protocol::Responses,
            Protocol::AnthropicMessages,
        ] {
            let provider = Provider {
                connection: Connection {
                    id: 1,
                    name: "test".into(),
                    url: "http://127.0.0.1:1/v1".into(),
                    protocol,
                    key: String::new(),
                },
                model: "vision-m".into(),
                context: 32_000,
                input: Some(28_000),
                output: Some(4_000),
                reasoning: Reasoning::Off,
                reasoning_api: ReasoningApi::None,
                reasoning_levels: None,
                allowed_reasoning: Vec::new(),
                vision: true,
                chat_only: false,
            };
            let plan =
                prepare_work_request(&provider, &history, RequestMode::default(), "", &wire)?;
            let serialized = plan.body.to_string();
            // Exactly ONE occurrence of the base64 payload (never duplicated as a second image!)
            assert_eq!(
                serialized.matches(&b64_snippet).count(),
                1,
                "protocol {protocol:?} duplicated or dropped image"
            );
            let field = if protocol == Protocol::Responses {
                "input"
            } else {
                "messages"
            };
            let user_entry = plan.body[field]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "user")
                .unwrap();
            let blocks = user_entry["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 3);
            match protocol {
                Protocol::ChatCompletions => {
                    assert_eq!(blocks[0]["type"], "text");
                    assert_eq!(blocks[1]["type"], "image_url");
                    assert_eq!(blocks[2]["type"], "text");
                }
                Protocol::Responses => {
                    assert_eq!(blocks[0]["type"], "input_text");
                    assert_eq!(blocks[1]["type"], "input_image");
                    assert_eq!(blocks[2]["type"], "input_text");
                }
                Protocol::AnthropicMessages => {
                    assert_eq!(blocks[0]["type"], "text");
                    assert_eq!(blocks[1]["source"]["type"], "base64");
                    assert_eq!(blocks[2]["type"], "text");
                }
            }
        }
        Ok(())
    }
}
