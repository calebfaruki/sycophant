use crate::merge::build_managed_body;
use crate::{LlmProvider, ProviderConfig, StreamEvent};
use async_trait::async_trait;
use base64::Engine;
use futures::stream::{self, Stream, StreamExt};
use proto_common::{content_block, content_text, Message, ToolDefinition};
use serde_json::{Map, Value};
use std::pin::Pin;
use std::time::Duration;

const MANAGED_ANTHROPIC: &[&str] = &["model", "messages", "system", "tools", "stream"];

fn build_anthropic_body(
    messages: &[Message],
    system: Option<&str>,
    tools: &[ToolDefinition],
    params: Option<&Map<String, Value>>,
    config: &ProviderConfig,
) -> (Map<String, Value>, Vec<String>) {
    let (mut body, clobbers) = build_managed_body(params, MANAGED_ANTHROPIC);

    body.entry("max_tokens".to_string())
        .or_insert_with(|| 8192.into());

    body.insert("model".into(), Value::String(config.model.clone()));
    body.insert("stream".into(), Value::Bool(true));
    body.insert(
        "messages".into(),
        Value::Array(build_api_messages(messages)),
    );
    if let Some(sys) = system {
        body.insert(
            "system".into(),
            serde_json::json!([
                {
                    "type": "text",
                    "text": sys,
                    "cache_control": { "type": "ephemeral" }
                }
            ]),
        );
    }
    let api_tools = build_api_tools(tools);
    if !api_tools.is_empty() {
        body.insert("tools".into(), Value::Array(api_tools));
    }

    (body, clobbers)
}

pub struct ClaudeProvider {
    client: reqwest::Client,
    base_url: String,
}

impl ClaudeProvider {
    pub fn new(base_url: String) -> Self {
        let client = reqwest::Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            .build()
            .expect("reqwest client build");
        Self { client, base_url }
    }
}

fn content_block_to_api(block: &content_block::Block) -> serde_json::Value {
    match block {
        content_block::Block::Text(t) => serde_json::json!({
            "type": "text",
            "text": t.text,
        }),
        content_block::Block::Image(img) => {
            let data = base64::engine::general_purpose::STANDARD.encode(&img.data);
            serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.media_type,
                    "data": data,
                }
            })
        }
        content_block::Block::Thinking(t) => serde_json::json!({
            "type": "thinking",
            "thinking": t.text,
        }),
        content_block::Block::File(_) => {
            unreachable!(
                "FileIncoming must be replaced by the controller before reaching the provider"
            )
        }
    }
}

fn build_api_messages(messages: &[Message]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];

        if m.role == "tool" {
            let mut content_blocks: Vec<serde_json::Value> = Vec::new();
            while i < messages.len() && messages[i].role == "tool" {
                let tm = &messages[i];
                if let Some(ref tool_call_id) = tm.tool_call_id {
                    let text = content_text(&tm.content);
                    let mut block = serde_json::Map::new();
                    block.insert("type".into(), "tool_result".into());
                    block.insert("tool_use_id".into(), tool_call_id.clone().into());
                    block.insert(
                        "content".into(),
                        serde_json::json!([{"type": "text", "text": text}]),
                    );
                    if tm.is_error == Some(true) {
                        block.insert("is_error".into(), serde_json::Value::Bool(true));
                    }
                    content_blocks.push(serde_json::Value::Object(block));
                }
                i += 1;
            }
            if content_blocks.is_empty() {
                content_blocks.push(serde_json::json!({
                    "type": "text",
                    "text": "(empty tool result)",
                }));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), "user".into());
            obj.insert("content".into(), serde_json::Value::Array(content_blocks));
            out.push(serde_json::Value::Object(obj));
            continue;
        }

        let mut obj = serde_json::Map::new();
        if !m.tool_calls.is_empty() {
            obj.insert("role".into(), m.role.clone().into());
            let mut content_blocks: Vec<serde_json::Value> = m
                .content
                .iter()
                .filter_map(|b| b.block.as_ref())
                .map(content_block_to_api)
                .collect();
            for tc in &m.tool_calls {
                let input: Value = serde_json::from_str(&tc.input_json).unwrap_or(Value::Null);
                content_blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": input,
                }));
            }
            obj.insert("content".into(), serde_json::Value::Array(content_blocks));
        } else {
            obj.insert("role".into(), m.role.clone().into());
            if !m.content.is_empty() {
                let api_blocks: Vec<serde_json::Value> = m
                    .content
                    .iter()
                    .filter_map(|b| b.block.as_ref())
                    .map(content_block_to_api)
                    .collect();
                obj.insert("content".into(), serde_json::Value::Array(api_blocks));
            }
        }
        out.push(serde_json::Value::Object(obj));
        i += 1;
    }
    out
}

fn build_api_tools(tools: &[ToolDefinition]) -> Vec<serde_json::Value> {
    let n = tools.len();
    tools
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let parameters: Value = serde_json::from_str(&t.parameters_json).unwrap_or(Value::Null);
            let mut obj = serde_json::json!({
                "name": t.name,
                "description": t.description,
                "input_schema": parameters,
            });
            if i + 1 == n {
                if let Some(map) = obj.as_object_mut() {
                    map.insert(
                        "cache_control".into(),
                        serde_json::json!({"type": "ephemeral"}),
                    );
                }
            }
            obj
        })
        .collect()
}

#[async_trait]
impl LlmProvider for ClaudeProvider {
    async fn call(
        &self,
        messages: &[Message],
        system: Option<&str>,
        tools: &[ToolDefinition],
        params: Option<&Map<String, Value>>,
        config: &ProviderConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, String>> + Send>>, String> {
        let (body, clobbers) = build_anthropic_body(messages, system, tools, params, config);

        let url = format!("{}/messages", self.base_url);
        let mut request = self.client.post(&url);
        if !config.api_key.is_empty() {
            request = request.header("x-api-key", &config.api_key);
        }
        let response = request
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(format!("API error {status}: {body}"));
        }

        let warnings_stream = crate::merge::warning_stream_for(clobbers);
        let sse = parse_sse_stream(response);
        Ok(Box::pin(warnings_stream.chain(sse)))
    }

    fn managed_fields(&self) -> &'static [&'static str] {
        MANAGED_ANTHROPIC
    }
}

fn parse_sse_stream(
    response: reqwest::Response,
) -> Pin<Box<dyn Stream<Item = Result<StreamEvent, String>> + Send>> {
    let byte_stream = response.bytes_stream();

    let event_stream = stream::unfold(
        (byte_stream, String::new()),
        |(mut byte_stream, mut buffer)| async move {
            use futures::TryStreamExt;

            loop {
                if let Some((event_text, rest)) = crate::split_first_sse_event(&buffer) {
                    buffer = rest;
                    if let Some(event) = parse_sse_event(&event_text) {
                        return Some((Ok(event), (byte_stream, buffer)));
                    }
                    continue;
                }

                match byte_stream.try_next().await {
                    Ok(Some(chunk)) => {
                        buffer.push_str(&String::from_utf8_lossy(&chunk));
                    }
                    Ok(None) => {
                        if !buffer.trim().is_empty() {
                            if let Some(event) = parse_sse_event(&buffer) {
                                buffer.clear();
                                return Some((Ok(event), (byte_stream, buffer)));
                            }
                        }
                        return None;
                    }
                    Err(e) => {
                        return Some((Err(format!("stream error: {e}")), (byte_stream, buffer)));
                    }
                }
            }
        },
    );

    Box::pin(event_stream)
}

fn parse_sse_event(text: &str) -> Option<StreamEvent> {
    let mut event_type = None;
    let mut data_lines = Vec::new();

    for line in text.lines() {
        if let Some(stripped) = line.strip_prefix("event: ") {
            event_type = Some(stripped.trim().to_string());
        } else if let Some(stripped) = line.strip_prefix("data: ") {
            data_lines.push(stripped.to_string());
        }
    }

    let event_type = event_type?;
    let data = data_lines.join("\n");

    match event_type.as_str() {
        "content_block_delta" => {
            let parsed: serde_json::Value = serde_json::from_str(&data).ok()?;
            let delta = parsed.get("delta")?;
            let delta_type = delta.get("type")?.as_str()?;

            match delta_type {
                "text_delta" => {
                    let text = delta.get("text")?.as_str()?.to_string();
                    Some(StreamEvent::ContentDelta { text })
                }
                "thinking_delta" => {
                    let text = delta.get("thinking")?.as_str()?.to_string();
                    Some(StreamEvent::ThinkingDelta { text })
                }
                "input_json_delta" => {
                    let json = delta.get("partial_json")?.as_str()?.to_string();
                    Some(StreamEvent::ToolUseInput { json })
                }
                _ => None,
            }
        }
        "content_block_start" => {
            let parsed: serde_json::Value = serde_json::from_str(&data).ok()?;
            let block = parsed.get("content_block")?;
            let block_type = block.get("type")?.as_str()?;

            match block_type {
                "tool_use" => {
                    let id = block.get("id")?.as_str()?.to_string();
                    let name = block.get("name")?.as_str()?.to_string();
                    Some(StreamEvent::ToolUseStart { id, name })
                }
                "thinking" => Some(StreamEvent::ThinkingDelta {
                    text: String::new(),
                }),
                "text" => {
                    let initial_text = block
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string();
                    Some(StreamEvent::ContentDelta { text: initial_text })
                }
                _ => None,
            }
        }
        "message_delta" => {
            let parsed: serde_json::Value = serde_json::from_str(&data).ok()?;
            let delta = parsed.get("delta")?;
            let stop_reason = delta.get("stop_reason")?.as_str()?.to_string();
            Some(StreamEvent::Done { stop_reason })
        }
        "message_start" => {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&data) {
                if let Some(usage) = parsed.get("message").and_then(|m| m.get("usage")) {
                    let cache_write = usage
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let cache_read = usage
                        .get("cache_read_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let input_uncached = usage
                        .get("input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    tracing::info!(cache_write, cache_read, input_uncached, "anthropic_usage");
                }
            }
            None
        }
        "message_stop" | "content_block_stop" | "ping" => None,
        _ => None,
    }
}

#[cfg(test)]
mod claude_body {
    use super::*;

    fn cfg() -> ProviderConfig {
        ProviderConfig {
            model: "claude-sonnet-4".into(),
            api_key: "sk-test".into(),
        }
    }

    #[test]
    fn body_defaults_max_tokens_only_when_unset() {
        let (body, _) = build_anthropic_body(&[], None, &[], None, &cfg());
        assert_eq!(
            body.get("max_tokens"),
            Some(&serde_json::Value::Number(8192.into()))
        );

        let mut params = serde_json::Map::new();
        params.insert("max_tokens".into(), serde_json::json!(100000));
        let (body, _) = build_anthropic_body(&[], None, &[], Some(&params), &cfg());
        assert_eq!(
            body.get("max_tokens"),
            Some(&serde_json::Value::Number(100000.into()))
        );
    }

    #[test]
    fn body_clobbers_principal_messages_and_reports() {
        let mut params = serde_json::Map::new();
        params.insert("messages".into(), serde_json::json!(["forged"]));
        let (body, clobbers) = build_anthropic_body(&[], None, &[], Some(&params), &cfg());
        assert_eq!(clobbers, vec!["messages".to_string()]);
        assert_eq!(body.get("messages"), Some(&serde_json::json!([])));
    }

    #[test]
    fn body_only_includes_tools_when_some_are_given() {
        let (body, _) = build_anthropic_body(&[], None, &[], None, &cfg());
        assert!(
            !body.contains_key("tools"),
            "tools field should not be set when no tools are provided"
        );

        let tools = vec![ToolDefinition {
            name: "bash".into(),
            description: "shell".into(),
            parameters_json: r#"{"type":"object"}"#.into(),
        }];
        let (body, _) = build_anthropic_body(&[], None, &tools, None, &cfg());
        assert!(body.contains_key("tools"));
    }

    #[test]
    fn system_is_only_emitted_when_given_as_a_cached_text_block() {
        let (body, _) = build_anthropic_body(&[], Some("you are helpful"), &[], None, &cfg());
        let system = body.get("system").expect("system field present");
        let arr = system.as_array().expect("system is an array");
        assert_eq!(arr.len(), 1, "single text block expected");
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[0]["text"], "you are helpful");
        assert_eq!(
            arr[0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );

        let (body, _) = build_anthropic_body(&[], None, &[], None, &cfg());
        assert!(
            !body.contains_key("system"),
            "system field omitted when caller passes None"
        );
    }
}

#[cfg(test)]
mod claude_api {
    use super::*;
    use proto_common::{file_block, image_block, text_block, text_content, ToolCall};

    #[test]
    fn assistant_with_tool_calls_converts() {
        let messages = vec![Message {
            role: "assistant".into(),
            content: vec![],
            tool_calls: vec![ToolCall {
                id: "tc-1".into(),
                name: "bash".into(),
                input_json: r#"{"command":"ls"}"#.into(),
            }],
            tool_call_id: None,
            is_error: None,
        }];
        let api = build_api_messages(&messages);
        let content = api[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "tool_use");
        assert_eq!(content[0]["id"], "tc-1");
        assert_eq!(content[0]["name"], "bash");
    }

    #[test]
    fn consecutive_tool_results_merge_with_is_error_until_the_next_role() {
        let messages = vec![
            Message {
                role: "tool".into(),
                content: text_content("result A"),
                tool_calls: vec![],
                tool_call_id: Some("tc-a".into()),
                is_error: None,
            },
            Message {
                role: "tool".into(),
                content: text_content("result B"),
                tool_calls: vec![],
                tool_call_id: Some("tc-b".into()),
                is_error: Some(true),
            },
            Message {
                role: "assistant".into(),
                content: text_content("ok continuing"),
                tool_calls: vec![],
                tool_call_id: None,
                is_error: None,
            },
        ];
        let api = build_api_messages(&messages);
        assert_eq!(api.len(), 2, "expected user + assistant; got {api:?}");
        assert_eq!(api[0]["role"], "user");
        assert_eq!(api[1]["role"], "assistant");
        let content = api[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "tool_result");
        let ids: Vec<&str> = content
            .iter()
            .map(|b| b["tool_use_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["tc-a", "tc-b"]);
        let texts: Vec<&str> = content
            .iter()
            .map(|b| {
                b["content"].as_array().unwrap()[0]["text"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(texts, vec!["result A", "result B"]);
        assert_eq!(content[1]["is_error"], serde_json::Value::Bool(true));
    }

    #[test]
    fn tool_results_with_no_tool_call_ids_emit_placeholder_text() {
        let messages = vec![
            Message {
                role: "tool".into(),
                content: text_content("dropped result"),
                tool_calls: vec![],
                tool_call_id: None,
                is_error: None,
            },
            Message {
                role: "tool".into(),
                content: text_content("also dropped"),
                tool_calls: vec![],
                tool_call_id: None,
                is_error: None,
            },
        ];
        let api = build_api_messages(&messages);
        assert_eq!(api.len(), 1);
        assert_eq!(api[0]["role"], "user");
        let content = api[0]["content"].as_array().unwrap();
        assert!(
            !content.is_empty(),
            "synthesized user content must not be empty"
        );
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "(empty tool result)");
    }

    #[test]
    fn image_block_converts_to_anthropic_format() {
        let messages = vec![Message {
            role: "user".into(),
            content: vec![
                text_block("Describe this".into()),
                image_block("image/png".into(), b"hello".to_vec()),
            ],
            tool_calls: vec![],
            tool_call_id: None,
            is_error: None,
        }];
        let api = build_api_messages(&messages);
        let content = api[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "Describe this");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
    }

    #[test]
    #[should_panic(expected = "FileIncoming must be replaced")]
    fn file_incoming_panics_in_provider() {
        let messages = vec![Message {
            role: "user".into(),
            content: vec![file_block("f.png".into(), "image/png".into(), 1)],
            tool_calls: vec![],
            tool_call_id: None,
            is_error: None,
        }];
        build_api_messages(&messages);
    }

    #[test]
    fn build_api_tools_converts_each_tool_and_caches_only_the_last() {
        let tools = vec![
            ToolDefinition {
                name: "alpha".into(),
                description: "a".into(),
                parameters_json: r#"{"type":"object"}"#.into(),
            },
            ToolDefinition {
                name: "beta".into(),
                description: "b".into(),
                parameters_json: r#"{"type":"object"}"#.into(),
            },
            ToolDefinition {
                name: "gamma".into(),
                description: "g".into(),
                parameters_json: r#"{"type":"object"}"#.into(),
            },
        ];
        let api = build_api_tools(&tools);
        assert_eq!(api.len(), 3);
        assert_eq!(api[0]["name"], "alpha");
        assert_eq!(api[0]["description"], "a");
        assert!(
            api[0].get("cache_control").is_none(),
            "first tool must not carry cache_control"
        );
        assert!(
            api[1].get("cache_control").is_none(),
            "middle tool must not carry cache_control"
        );
        assert_eq!(
            api[2].get("cache_control"),
            Some(&serde_json::json!({"type": "ephemeral"})),
            "last tool carries the single breakpoint"
        );
    }

    #[test]
    fn build_api_messages_does_not_attach_cache_control_to_messages() {
        let messages = vec![
            Message {
                role: "user".into(),
                content: text_content("hello"),
                tool_calls: vec![],
                tool_call_id: None,
                is_error: None,
            },
            Message {
                role: "assistant".into(),
                content: text_content("hi back"),
                tool_calls: vec![],
                tool_call_id: None,
                is_error: None,
            },
        ];
        let api = build_api_messages(&messages);
        for msg in &api {
            for block in msg["content"].as_array().expect("array") {
                assert!(
                    block.get("cache_control").is_none(),
                    "messages must not carry cache_control: {block:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod sse_parsing {
    use super::*;

    #[test]
    fn text_delta_parses() {
        let text = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}";
        let event = parse_sse_event(text).unwrap();
        match event {
            StreamEvent::ContentDelta { text } => assert_eq!(text, "Hello"),
            _ => panic!("expected ContentDelta"),
        }
    }

    #[test]
    fn tool_use_start_parses() {
        let text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tc-001\",\"name\":\"bash\",\"input\":{}}}";
        let event = parse_sse_event(text).unwrap();
        match event {
            StreamEvent::ToolUseStart { id, name } => {
                assert_eq!(id, "tc-001");
                assert_eq!(name, "bash");
            }
            _ => panic!("expected ToolUseStart"),
        }
    }

    #[test]
    fn input_json_delta_parses() {
        let text = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\"\"}}";
        let event = parse_sse_event(text).unwrap();
        match event {
            StreamEvent::ToolUseInput { json } => assert_eq!(json, "{\"command\""),
            _ => panic!("expected ToolUseInput"),
        }
    }

    #[test]
    fn message_delta_with_stop_reason_parses() {
        let text = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}";
        let event = parse_sse_event(text).unwrap();
        match event {
            StreamEvent::Done { stop_reason } => assert_eq!(stop_reason, "end_turn"),
            _ => panic!("expected Done"),
        }
    }

    #[test]
    fn message_stop_returns_none() {
        let text = "event: message_stop\ndata: {\"type\":\"message_stop\"}";
        assert!(parse_sse_event(text).is_none());
    }

    #[test]
    fn text_block_start_with_initial_text_captures_it() {
        let text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Hello\"}}";
        let event = parse_sse_event(text).unwrap();
        match event {
            StreamEvent::ContentDelta { text } => assert_eq!(text, "Hello"),
            _ => panic!("expected ContentDelta"),
        }
    }

    #[test]
    fn thinking_delta_parses_into_thinking_event() {
        let text = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"reasoning step\"}}";
        let event = parse_sse_event(text).expect("thinking_delta should produce ThinkingDelta");
        match event {
            StreamEvent::ThinkingDelta { text } => assert_eq!(text, "reasoning step"),
            _ => panic!("expected ThinkingDelta"),
        }
    }

    #[test]
    fn content_block_start_thinking_parses_into_thinking_event() {
        let text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}";
        let event =
            parse_sse_event(text).expect("thinking block_start should produce ThinkingDelta");
        match event {
            StreamEvent::ThinkingDelta { text } => assert_eq!(text, ""),
            _ => panic!("expected ThinkingDelta with empty text"),
        }
    }
}
