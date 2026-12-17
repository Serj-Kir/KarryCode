use super::super::{Provider, Reasoning, ReasoningApi, models::Protocol, subagents};
use super::request::{RequestPlan, apply_reasoning, constrain_request, output_field};
use super::stream::{Delta, InterruptedStream, Reply, decode_stream_mode};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{BufReader, Read},
    sync::{Mutex, OnceLock, atomic::AtomicBool, mpsc},
    time::Duration,
};

static NO_STREAM_OPTIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

pub(in crate::native) fn stream_options_supported(url: &str) -> bool {
    NO_STREAM_OPTIONS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|set| !set.contains(url))
        .unwrap_or(true)
}

fn mark_stream_options_unsupported(url: &str) {
    if let Ok(mut set) = NO_STREAM_OPTIONS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
    {
        set.insert(url.to_owned());
    }
}

fn should_retry_without_stream_options(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("stream_options")
        || lower.contains("include_usage")
        || lower.contains("extra_forbidden")
        || lower.contains("unrecognized")
        || lower.contains("unknown field")
        || lower.contains("unknown parameter")
        || lower.contains("additional properties")
}

fn map_request_error(error: ureq::Error, key: &str) -> anyhow::Error {
    let interrupted = matches!(error, ureq::Error::Status(502..=504, _));
    let error = provider_transport_error(error, key);
    if interrupted && !error.is::<subagents::ConcurrencyError>() {
        InterruptedStream(Some(error.to_string())).into()
    } else {
        error
    }
}

pub(in crate::native) fn http_error_text(status: u16, body: &str, key: &str) -> String {
    let mut detail = String::new();
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        for candidate in [
            value.get("error").and_then(|error| error.get("message")),
            value.get("message"),
            value.get("error"),
            value.get("detail"),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(text) = candidate.as_str() {
                detail = text.to_owned();
                break;
            }
        }
    }
    if detail.is_empty() {
        detail = body.to_owned();
    }
    let mut detail: String = detail
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .take(1200)
        .collect();
    detail = detail.trim().to_owned();
    if !key.is_empty() {
        detail = detail.replace(key, "<key>");
    }
    if detail.is_empty() {
        format!("Provider HTTP {status}")
    } else {
        format!("Provider HTTP {status}: {detail}")
    }
}

pub(in crate::native) fn provider_transport_error(error: ureq::Error, key: &str) -> anyhow::Error {
    match error {
        ureq::Error::Status(status, response) => {
            // `read_to_string` leaves the buffer empty when the 8 KiB cut lands
            // inside a character, which would hide the provider's message.
            let mut raw = Vec::new();
            let _ = response.into_reader().take(8 * 1024).read_to_end(&mut raw);
            let body = String::from_utf8_lossy(&raw).into_owned();
            let detail = http_error_text(status, &body, key);
            if let Some(error) = subagents::ConcurrencyError::parse(&body, detail.clone()) {
                return error.into();
            }
            anyhow::anyhow!("{detail}")
        }
        _ => anyhow::anyhow!(tr!(
            "Не удалось подключиться к провайдеру. Проверь интернет и адрес.",
            "Provider connection failed. Check network and endpoint."
        )),
    }
}

pub(super) fn provider_stream_closed(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "unexpected eof",
        "eof while parsing",
        "tls close_notify",
        "connection reset",
    ]
    .iter()
    .any(|reason| detail.contains(reason))
}

pub(in crate::native) fn request(
    provider: &Provider,
    plan: &RequestPlan,
    canceled: &AtomicBool,
    sender: mpsc::Sender<Delta>,
) -> Result<Reply> {
    request_with_timeout(provider, plan, canceled, sender, 120)
}

pub(in crate::native) fn request_with_timeout(
    provider: &Provider,
    plan: &RequestPlan,
    canceled: &AtomicBool,
    sender: mpsc::Sender<Delta>,
    read_timeout_seconds: u64,
) -> Result<Reply> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(read_timeout_seconds))
        .timeout_write(Duration::from_secs(15))
        .build();
    let send = |body: &Value| {
        provider
            .connection
            .authorize(
                agent
                    .post(&format!("{}/{}", provider.connection.url, plan.suffix))
                    .set("Content-Type", "application/json"),
            )
            .send_string(&body.to_string())
            .map_err(Box::new)
    };
    let response = match send(&plan.body) {
        Ok(response) => response,
        Err(error)
            if matches!(*error, ureq::Error::Status(400 | 422, _))
                && plan.body.get("stream_options").is_some() =>
        {
            let detail = provider_transport_error(*error, &provider.connection.key);
            if should_retry_without_stream_options(&detail.to_string()) {
                mark_stream_options_unsupported(&provider.connection.url);
                let mut fallback = plan.body.clone();
                if let Some(obj) = fallback.as_object_mut() {
                    obj.remove("stream_options");
                }
                send(&fallback).map_err(|err| map_request_error(*err, &provider.connection.key))?
            } else {
                return Err(detail);
            }
        }
        Err(error) => return Err(map_request_error(*error, &provider.connection.key)),
    };
    decode_stream_mode(
        BufReader::new(response.into_reader().take(16 * 1024 * 1024)),
        provider.anthropic(),
        provider.responses(),
        canceled,
        sender,
    )
    .map_err(|mut error| {
        let key = &provider.connection.key;
        if error.is::<InterruptedStream>() || key.is_empty() {
            error
        } else if let Some(concurrency) = error.downcast_mut::<subagents::ConcurrencyError>() {
            concurrency.redact(key);
            error
        } else {
            anyhow::anyhow!("{}", error.to_string().replace(key, "<key>"))
        }
    })
}

pub(in crate::native) fn probe_payload(provider: &Provider) -> Value {
    let field = output_field(provider);
    let mut body = if provider.responses() {
        json!({"model":provider.model,"input":"Reply OK.","store":false})
    } else {
        json!({"model":provider.model,"messages":[{"role":"user","content":"ping"}]})
    };
    let limit = if provider.responses() { 64 } else { 16 };
    body[field] = json!(limit.min(provider.output_limit()));
    body
}

pub(in crate::native) struct Probe {
    pub(in crate::native) seconds: f32,
    pub(in crate::native) reasoning: bool,
}

pub(in crate::native) fn probe_provider(provider: &Provider) -> Result<Probe> {
    let started = std::time::Instant::now();
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(20))
        .timeout_write(Duration::from_secs(8))
        .build();
    let suffix = if provider.responses() {
        "responses"
    } else if provider.anthropic() {
        "messages"
    } else {
        "chat/completions"
    };
    let request = provider.connection.authorize(
        agent
            .post(&format!("{}/{suffix}", provider.connection.url))
            .set("Content-Type", "application/json"),
    );
    let mut payload = probe_payload(provider);
    if !matches!(
        provider.reasoning,
        Reasoning::ProviderDefault | Reasoning::Off
    ) && provider.reasoning_api != ReasoningApi::None
    {
        let limit = if provider.anthropic()
            && !matches!(
                provider.reasoning_api,
                ReasoningApi::Adaptive | ReasoningApi::DeepSeek
            )
            && !provider.uses_deepseek_reasoning()
        {
            provider.reasoning.budget().unwrap_or(255) + 64
        } else {
            256
        };
        let limit_field = output_field(provider);
        let limit = limit.min(provider.output_limit());
        payload[limit_field] = json!(limit);
        if provider.responses() {
            payload["input"] = json!("Compute 21 times 17 and reply with just the number.");
        } else {
            payload["messages"][0]["content"] =
                json!("Compute 21 times 17 and reply with just the number.");
        }
    }
    apply_reasoning(provider, &mut payload)?;
    constrain_request(provider, &mut payload)?;
    let response = request
        .send_string(&payload.to_string())
        .map_err(|error| provider_transport_error(error, &provider.connection.key))?;
    let mut raw = Vec::new();
    response
        .into_reader()
        .take(256 * 1024)
        .read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let value: Value = serde_json::from_str(&text)?;
    if value["status"] == "failed" || !value["error"].is_null() {
        bail!("{}", http_error_text(200, &text, &provider.connection.key));
    }
    let result = match provider.connection.protocol {
        Protocol::ChatCompletions => "choices",
        Protocol::Responses => "output",
        Protocol::AnthropicMessages => "content",
    };
    ensure!(
        value[result].is_array(),
        tr!(
            "Неизвестный формат ответа на тест модели.",
            "Unrecognized model test response."
        )
    );
    let reasoning = [
        "/usage/completion_tokens_details/reasoning_tokens",
        "/usage/output_tokens_details/reasoning_tokens",
    ]
    .into_iter()
    .any(|path| {
        value
            .pointer(path)
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    }) || value["output"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["type"] == "reasoning"))
        || value["content"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["type"] == "thinking"))
        || ["reasoning_content", "reasoning", "thinking"]
            .into_iter()
            .any(|field| {
                value["choices"][0]["message"][field]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            });
    Ok(Probe {
        seconds: started.elapsed().as_secs_f32(),
        reasoning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_options_rejection_detector_recognizes_provider_errors_and_caches_url() {
        assert!(should_retry_without_stream_options(
            "Provider HTTP 400: Extra inputs are not permitted: stream_options"
        ));
        assert!(should_retry_without_stream_options(
            "Provider HTTP 422: unknown parameter 'include_usage'"
        ));
        assert!(!should_retry_without_stream_options(
            "Provider HTTP 400: context_length_exceeded"
        ));

        let url = "http://127.0.0.1:19999/no-stream-options-test";
        assert!(stream_options_supported(url));
        mark_stream_options_unsupported(url);
        assert!(!stream_options_supported(url));
    }
}
