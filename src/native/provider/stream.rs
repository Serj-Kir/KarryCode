use super::super::{field, subagents, tools};
use super::http::provider_stream_closed;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::BufRead,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum Delta {
    Content(String),
    Reasoning(String),
}

#[derive(Debug)]
pub(in crate::native) struct Reply {
    pub(in crate::native) content: String,
    pub(in crate::native) reasoning: Option<String>,
    pub(in crate::native) public_summary: Option<String>,
    pub(in crate::native) raw_reasoning: String,
    pub(in crate::native) calls: Vec<ToolCall>,
    pub(in crate::native) wire_blocks: Vec<Value>,
    pub(in crate::native) usage: Usage,
}

#[derive(Debug, Default)]
pub(in crate::native) struct Usage {
    pub(in crate::native) input: Option<u32>,
    pub(in crate::native) output: Option<u32>,
    pub(in crate::native) cached: Option<u32>,
    pub(in crate::native) reasoning: Option<u32>,
}

impl Usage {
    fn update(&mut self, value: &Value) {
        let number = |name| value[name].as_u64().and_then(|n| u32::try_from(n).ok());
        let nested = |group, name| {
            value[group][name]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
        };
        let cache_read = number("cache_read_input_tokens");
        self.input = number("input_tokens")
            .or_else(|| number("prompt_tokens"))
            .map(|tokens| {
                tokens
                    .saturating_add(number("cache_creation_input_tokens").unwrap_or_default())
                    .saturating_add(cache_read.unwrap_or_default())
            })
            .or(self.input);
        self.output = number("output_tokens")
            .or_else(|| number("completion_tokens"))
            .or(self.output);
        self.cached = nested("prompt_tokens_details", "cached_tokens")
            .or_else(|| nested("input_tokens_details", "cached_tokens"))
            .or(cache_read)
            .filter(|&n| n > 0)
            .or(self.cached);
        self.reasoning = nested("completion_tokens_details", "reasoning_tokens")
            .or_else(|| nested("output_tokens_details", "reasoning_tokens"))
            .filter(|&n| n > 0)
            .or(self.reasoning);
    }
}

#[derive(Debug)]
pub(in crate::native) struct InterruptedStream(pub Option<String>);

impl std::fmt::Display for InterruptedStream {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            // After the one retry the user sees this detail instead of a wrong "disconnected".
            Some(detail) if !detail.is_empty() => out.write_str(detail),
            _ => out.write_str(tr!(
                "Поток ответа провайдера оборвался.",
                "The provider's response stream disconnected."
            )),
        }
    }
}

impl std::error::Error for InterruptedStream {}

#[derive(Debug, Default)]
pub(in crate::native) struct ToolCall {
    pub(in crate::native) id: String,
    pub(in crate::native) name: String,
    pub(in crate::native) arguments: String,
}

fn push_reasoning(reasoning: &mut String, sender: &mpsc::Sender<Delta>, text: &str) {
    if text.is_empty() || reasoning.len() >= 32 * 1024 {
        return;
    }
    let mut part = String::new();
    for character in text.chars() {
        if reasoning.len() + part.len() + character.len_utf8() > 32 * 1024 {
            break;
        }
        part.push(character);
    }
    if part.is_empty() {
        return;
    }
    reasoning.push_str(&part);
    let _ = sender.send(Delta::Reasoning(part));
}

#[cfg(test)]
pub(in crate::native) fn decode_stream(
    reader: impl BufRead,
    anthropic: bool,
    canceled: &AtomicBool,
    sender: mpsc::Sender<Delta>,
) -> Result<Reply> {
    decode_stream_mode(reader, anthropic, false, canceled, sender)
}
pub(in crate::native) fn decode_stream_mode(
    mut reader: impl BufRead,
    anthropic: bool,
    responses: bool,
    canceled: &AtomicBool,
    sender: mpsc::Sender<Delta>,
) -> Result<Reply> {
    let mut output = String::new();
    let mut reasoning = String::new();
    let mut public_summary = String::new();
    let mut line = Vec::new();
    let started = std::time::Instant::now();
    let mut complete = false;
    let mut raw_reasoning = String::new();
    let mut tools = std::collections::BTreeMap::<u64, ToolCall>::new();
    let mut wire_blocks = std::collections::BTreeMap::<u64, Value>::new();
    let mut usage = Usage::default();
    // A provider that ignores `stream: true` answers with one plain body, which
    // has no `data:` lines; keep a capped copy so its error text can be shown.
    let mut plain = String::new();
    let mut saw_event = false;
    loop {
        if canceled.load(Ordering::Relaxed) {
            bail!("Canceled");
        }
        ensure!(
            started.elapsed() < Duration::from_secs(300),
            "Provider response exceeded five minutes"
        );
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(error) => return Err(error.into()),
        }
        let line = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(error) if error.error_len().is_none() => break,
            Err(error) => {
                return Err(anyhow::Error::new(error).context(tr!(
                    "Некорректная кодировка UTF-8 в потоке провайдера",
                    "Invalid UTF-8 in provider stream"
                )));
            }
        };
        let Some(data) = line.strip_prefix("data:") else {
            if plain.len() < 8192 {
                plain.push_str(line);
            }
            continue;
        };
        if data.trim() == "[DONE]" {
            complete = true;
            break;
        }
        let event: Value = match serde_json::from_str(data.trim()) {
            Ok(event) => event,
            Err(error) if error.is_eof() || !line.ends_with('\n') => break,
            Err(error) => {
                return Err(anyhow::Error::new(error).context(tr!(
                    "Некорректное событие в потоке провайдера",
                    "Invalid provider stream event"
                )));
            }
        };
        saw_event = true;
        usage.update(&event["usage"]);
        usage.update(&event["message"]["usage"]);
        usage.update(&event["response"]["usage"]);
        if let Some(error) = event.get("error").filter(|error| !error.is_null()) {
            let detail = error["message"]
                .as_str()
                .or(error.as_str())
                .unwrap_or("Provider returned a stream error");
            if provider_stream_closed(detail) {
                return Err(InterruptedStream(None).into());
            }
            let detail = detail.chars().take(1200).collect::<String>();
            if let Some(error) = subagents::ConcurrencyError::parse(data, detail.clone()) {
                return Err(error.into());
            }
            bail!("{detail}");
        }
        if event["type"] == "error" {
            // Responses-style error events carry the text in `message`, not `error`.
            let detail = event["message"].as_str().unwrap_or(tr!(
                "Провайдер вернул ошибку потока",
                "Provider returned a stream error"
            ));
            bail!("{}", detail.chars().take(1200).collect::<String>());
        }
        ensure!(
            event["delta"]["stop_reason"] != "max_tokens"
                && event["choices"][0]["finish_reason"] != "length",
            tr!(
                "Достигнут лимит выхода модели. Увеличь «Выход» в /model или сократи задачу.",
                "Model output limit reached. Increase Output in /model or shorten the task."
            )
        );
        if event["type"] == "message_stop" {
            complete = true;
        }
        if responses {
            match event["type"].as_str() {
                Some("response.output_text.delta") => {
                    if let Some(part) = event["delta"].as_str() {
                        output.push_str(part);
                        let _ = sender.send(Delta::Content(part.to_owned()));
                    }
                }
                Some("response.reasoning_summary_text.delta") => {
                    if let Some(part) = event["delta"].as_str() {
                        push_reasoning(&mut public_summary, &sender, part);
                        if reasoning.len() < 32 * 1024 {
                            reasoning.push_str(part);
                        }
                    }
                }
                Some("response.output_item.added" | "response.output_item.done")
                    if event["item"]["type"] == "function_call" =>
                {
                    let index = event["output_index"].as_u64().unwrap_or(0);
                    let call = tools.entry(index).or_default();
                    let item = &event["item"];
                    if let Some(id) = item["call_id"].as_str() {
                        call.id = id.to_owned();
                    }
                    if let Some(name) = item["name"].as_str() {
                        call.name = name.to_owned();
                    }
                    if let Some(arguments) =
                        item["arguments"].as_str().filter(|arg| !arg.is_empty())
                    {
                        call.arguments = arguments.to_owned();
                    }
                }
                Some(
                    "response.function_call_arguments.delta"
                    | "response.function_call_arguments.done",
                ) => {
                    let call = tools
                        .entry(event["output_index"].as_u64().unwrap_or(0))
                        .or_default();
                    if let Some(part) = event["delta"].as_str() {
                        call.arguments.push_str(part);
                    } else if let Some(arguments) = event["arguments"].as_str() {
                        call.arguments = arguments.to_owned();
                    }
                }
                Some("response.output_item.done") if event["item"]["type"] == "reasoning" => {
                    wire_blocks.insert(
                        event["output_index"].as_u64().unwrap_or(0),
                        event["item"].clone(),
                    );
                }
                Some("response.completed") => {
                    complete = true;
                    break;
                }
                Some("response.incomplete")
                    if event["response"]["incomplete_details"]["reason"] == "max_output_tokens" =>
                {
                    bail!(
                        "{}",
                        tr!(
                            "Достигнут лимит выхода модели. Увеличь «Выход» в /model или сократи задачу.",
                            "Model output limit reached. Increase Output in /model or shorten the task."
                        )
                    );
                }
                Some("response.failed" | "response.incomplete") => {
                    bail!(
                        "{}",
                        event["response"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Provider did not complete the response")
                            .chars()
                            .take(1200)
                            .collect::<String>()
                    );
                }
                _ => {}
            }
        } else if anthropic {
            let index = event["index"].as_u64().unwrap_or(0);
            if event["type"] == "content_block_start" {
                let block = &event["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let call = tools.entry(index).or_default();
                        call.id = field(block, "id").to_owned();
                        call.name = field(block, "name").to_owned();
                        if let Some(input) = block.get("input").filter(|input| {
                            input.as_object().is_some_and(|object| !object.is_empty())
                        }) {
                            call.arguments = input.to_string();
                        }
                    }
                    Some("thinking" | "redacted_thinking") => {
                        wire_blocks.insert(index, block.clone());
                    }
                    _ => {}
                }
            }
            let delta = &event["delta"];
            if let Some(part) = delta["partial_json"].as_str() {
                tools.entry(index).or_default().arguments.push_str(part);
            }
            match delta["type"].as_str() {
                Some("thinking_delta") => {
                    if let Some(part) = delta["thinking"].as_str() {
                        push_reasoning(&mut reasoning, &sender, part);
                        if let Some(block) = wire_blocks.get_mut(&index) {
                            block["thinking"] =
                                json!(format!("{}{part}", field(block, "thinking")));
                        }
                    }
                }
                Some("signature_delta") => {
                    if let Some(block) = wire_blocks.get_mut(&index) {
                        let previous = field(block, "signature");
                        block["signature"] =
                            json!(format!("{previous}{}", field(delta, "signature")));
                    }
                }
                Some("text_delta") => {
                    if let Some(part) = delta["text"].as_str() {
                        output.push_str(part);
                        let _ = sender.send(Delta::Content(part.to_owned()));
                    }
                }

                _ => {}
            }
        } else {
            if matches!(
                event["choices"][0]["finish_reason"].as_str(),
                Some("stop" | "tool_calls" | "function_call")
            ) {
                complete = true;
            }
            if let Some(calls) = event["choices"][0]["delta"]["tool_calls"].as_array() {
                for delta in calls {
                    let index = delta["index"].as_u64().unwrap_or(0);
                    let call = tools.entry(index).or_default();
                    if let Some(id) = delta["id"].as_str() {
                        call.id = id.to_owned();
                    }
                    if let Some(name) = delta["function"]["name"].as_str() {
                        call.name.push_str(name);
                    }
                    if let Some(part) = delta["function"]["arguments"].as_str() {
                        call.arguments.push_str(part);
                    }
                }
            }
            let delta = &event["choices"][0]["delta"];
            if let Some(part) = ["reasoning_content", "reasoning", "thinking"]
                .into_iter()
                .find_map(|field| delta[field].as_str())
            {
                raw_reasoning.push_str(part);
                push_reasoning(&mut reasoning, &sender, part);
            }
            if let Some(text) = delta["content"].as_str() {
                output.push_str(text);
                let _ = sender.send(Delta::Content(text.to_owned()));
            }
        }
    }
    if !complete || (output.is_empty() && reasoning.is_empty() && tools.is_empty()) {
        let body = plain.trim();
        if !saw_event && (body.starts_with('{') || body.starts_with('<')) {
            bail!("{}", super::http::http_error_text(200, body, ""));
        }
        // A finished but empty reply is retried once like a break, but after the
        // retry the user is told it finished empty instead of disconnected.
        let detail = complete.then(|| {
            tr!(
                "Провайдер завершил ответ без содержимого.",
                "The provider finished without any content."
            )
            .to_owned()
        });
        return Err(InterruptedStream(detail).into());
    }
    ensure!(
        tools.len() <= 32,
        "Provider returned more than 32 tool calls"
    );
    let mut ids = std::collections::BTreeSet::new();
    for call in tools.values_mut() {
        ensure!(
            !call.id.is_empty() && ids.insert(call.id.clone()),
            "Provider returned invalid tool call identifiers"
        );
        let Some(action) = tools::decode(&call.name, &call.arguments) else {
            if serde_json::from_str::<Value>(&call.arguments).is_err_and(|error| error.is_eof()) {
                return Err(InterruptedStream(None).into());
            }
            bail!(tr!(
                "Провайдер вернул некорректные аргументы инструмента",
                "Provider returned invalid tool arguments"
            ));
        };
        call.arguments = action.to_string();
    }
    Ok(Reply {
        content: output,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        public_summary: (!public_summary.is_empty()).then_some(public_summary),
        raw_reasoning,
        calls: tools.into_values().collect(),
        wire_blocks: wire_blocks.into_values().collect(),
        usage,
    })
}

#[cfg(test)]
mod summary_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn tui12_12_public_summary_isolated_from_raw_reasoning() -> Result<()> {
        let cancel = AtomicBool::new(false);

        // 1. OpenAI Responses explicit reasoning_summary_text -> populates public_summary
        let responses_sse = concat!(
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Short summary.\"}\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done.\"}\n",
            "data: {\"type\":\"response.completed\"}\n"
        );
        let (tx, _rx) = mpsc::channel();
        let reply = decode_stream_mode(Cursor::new(responses_sse), false, true, &cancel, tx)?;
        assert_eq!(reply.public_summary.as_deref(), Some("Short summary."));
        assert_eq!(reply.content, "Done.");

        // 2. ChatCompletions raw reasoning_content -> stays in raw_reasoning, NEVER public_summary
        let chat_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hidden cot\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Answer\"},\"finish_reason\":\"stop\"}]}\n",
            "data: [DONE]\n"
        );
        let (tx, _rx) = mpsc::channel();
        let reply = decode_stream_mode(Cursor::new(chat_sse), false, false, &cancel, tx)?;
        assert_eq!(reply.raw_reasoning, "hidden cot");
        assert_eq!(reply.public_summary, None);

        // 3. Anthropic thinking_delta -> preserved in wire_blocks, NEVER public_summary
        let anthropic_sse = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"internal\"}}\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n",
            "data: {\"type\":\"message_stop\"}\n"
        );
        let (tx, _rx) = mpsc::channel();
        let reply = decode_stream_mode(Cursor::new(anthropic_sse), true, false, &cancel, tx)?;
        assert_eq!(reply.wire_blocks.len(), 1);
        assert_eq!(reply.public_summary, None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_error_event_keeps_the_provider_message() {
        let body =
            b"data: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}\n\n";
        let (sender, _receiver) = mpsc::channel();
        let error = decode_stream_mode(&body[..], false, true, &AtomicBool::new(false), sender)
            .unwrap_err();
        assert!(error.to_string().contains("slow down"));
    }

    #[test]
    fn a_plain_error_body_is_shown_instead_of_a_disconnect() {
        let body = b"{\"error\":{\"message\":\"model is overloaded\"}}\n";
        let (sender, _receiver) = mpsc::channel();
        let error = decode_stream_mode(&body[..], false, false, &AtomicBool::new(false), sender)
            .unwrap_err();
        assert!(!error.is::<InterruptedStream>());
        assert!(error.to_string().contains("model is overloaded"));
    }

    #[test]
    fn a_finished_empty_reply_is_interrupted_with_its_reason() {
        let body =
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (sender, _receiver) = mpsc::channel();
        let error = decode_stream_mode(&body[..], false, false, &AtomicBool::new(false), sender)
            .unwrap_err();
        assert!(error.is::<InterruptedStream>());
        let interrupted = error.downcast_ref::<InterruptedStream>().unwrap();
        assert!(
            interrupted
                .0
                .as_deref()
                .is_some_and(|detail| !detail.is_empty())
        );
    }

    #[test]
    fn usage_parses_cached_and_reasoning_tokens_across_protocols() {
        let mut chat = Usage::default();
        chat.update(&json!({
            "prompt_tokens": 1200,
            "completion_tokens": 420,
            "prompt_tokens_details": { "cached_tokens": 800 },
            "completion_tokens_details": { "reasoning_tokens": 150 }
        }));
        assert_eq!(chat.input, Some(1200));
        assert_eq!(chat.output, Some(420));
        assert_eq!(chat.cached, Some(800));
        assert_eq!(chat.reasoning, Some(150));

        let mut responses = Usage::default();
        responses.update(&json!({
            "input_tokens": 900,
            "output_tokens": 300,
            "input_tokens_details": { "cached_tokens": 250 },
            "output_tokens_details": { "reasoning_tokens": 90 }
        }));
        assert_eq!(responses.input, Some(900));
        assert_eq!(responses.output, Some(300));
        assert_eq!(responses.cached, Some(250));
        assert_eq!(responses.reasoning, Some(90));

        let mut anthropic = Usage::default();
        anthropic.update(&json!({
            "input_tokens": 500,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 400,
            "output_tokens": 120
        }));
        assert_eq!(anthropic.input, Some(1000));
        assert_eq!(anthropic.output, Some(120));
        assert_eq!(anthropic.cached, Some(400));
        assert_eq!(anthropic.reasoning, None);
    }
}
