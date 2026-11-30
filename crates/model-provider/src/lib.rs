pub mod claude;
pub mod gemini;
pub mod merge;
pub mod openai;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

pub(crate) fn split_first_sse_event(buffer: &str) -> Option<(String, String)> {
    let pos = buffer.find("\n\n")?;
    Some((buffer[..pos].to_string(), buffer[pos + 2..].to_string()))
}

#[cfg(test)]
mod sse_buffer_tests {
    use super::*;

    #[test]
    fn split_returns_none_when_no_separator() {
        assert_eq!(split_first_sse_event("event: foo\ndata: bar"), None);
    }

    #[test]
    fn split_with_two_events_extracted_in_sequence() {
        let (event1, rest) = split_first_sse_event("a\n\nb\n\nc").unwrap();
        assert_eq!(event1, "a");
        let (event2, rest2) = split_first_sse_event(&rest).unwrap();
        assert_eq!(event2, "b");
        assert_eq!(rest2, "c");
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    ContentDelta { text: String },
    ThinkingDelta { text: String },
    ToolUseStart { id: String, name: String },
    ToolUseInput { json: String },
    Done { stop_reason: String },
    Warning { field: String, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    Gemini,
}

impl Format {
    pub fn build(&self, base_url: &str) -> Box<dyn LlmProvider> {
        match self {
            Self::Anthropic => Box::new(claude::ClaudeProvider::new(base_url.to_string())),
            Self::OpenAi => Box::new(openai::OpenAiProvider::new(base_url.to_string())),
            Self::Gemini => Box::new(gemini::GeminiProvider::new(base_url.to_string())),
        }
    }
}

pub struct ProviderConfig {
    pub model: String,
    pub api_key: String,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn call(
        &self,
        messages: &[proto_common::Message],
        system: Option<&str>,
        tools: &[proto_common::ToolDefinition],
        params: Option<&serde_json::Map<String, serde_json::Value>>,
        config: &ProviderConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, String>> + Send>>, String>;

    fn managed_fields(&self) -> &'static [&'static str];
}

pub fn collect_tool_calls(events: &[StreamEvent]) -> Vec<proto_common::ToolCall> {
    let mut tool_calls: Vec<proto_common::ToolCall> = Vec::new();

    for event in events {
        match event {
            StreamEvent::ToolUseStart { id, name } => {
                tool_calls.push(proto_common::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input_json: String::new(),
                });
            }
            StreamEvent::ToolUseInput { json } => {
                if let Some(tc) = tool_calls.last_mut() {
                    tc.input_json.push_str(json);
                }
            }
            StreamEvent::Done { .. } => {
                for tc in &mut tool_calls {
                    if tc.input_json.is_empty() {
                        tc.input_json = "{}".to_string();
                    }
                }
            }
            StreamEvent::ContentDelta { .. }
            | StreamEvent::ThinkingDelta { .. }
            | StreamEvent::Warning { .. } => {}
        }
    }

    tool_calls
}

pub fn stream_event_to_turn_event(event: &StreamEvent) -> Option<toolset_proto::TurnEvent> {
    use toolset_proto::turn_event;
    let event = match event {
        StreamEvent::ContentDelta { text } => {
            turn_event::Event::ContentDelta(toolset_proto::ContentDelta { text: text.clone() })
        }
        StreamEvent::ToolUseStart { id, name } => {
            turn_event::Event::ToolUseStart(toolset_proto::ToolUseStart {
                id: id.clone(),
                name: name.clone(),
            })
        }
        StreamEvent::ToolUseInput { json } => {
            turn_event::Event::ToolUseInput(toolset_proto::ToolUseInput {
                partial_json: json.clone(),
            })
        }
        StreamEvent::Warning { field, reason } => {
            turn_event::Event::Warning(toolset_proto::TurnWarning {
                field: field.clone(),
                reason: reason.clone(),
            })
        }
        StreamEvent::ThinkingDelta { .. } | StreamEvent::Done { .. } => return None,
    };
    Some(toolset_proto::TurnEvent { event: Some(event) })
}

pub fn assemble_turn_complete(
    events: &[StreamEvent],
    stop_reason: &str,
) -> toolset_proto::TurnEvent {
    use toolset_proto::turn_event;
    let content = match collect_text(events) {
        Some(text) => vec![proto_common::text_block(text)],
        None => vec![],
    };
    let tool_calls = collect_tool_calls(events);
    let stop = match stop_reason {
        "end_turn" => proto_common::StopReason::EndTurn,
        "tool_use" => proto_common::StopReason::ToolUse,
        "max_tokens" => proto_common::StopReason::MaxTokens,
        _ => proto_common::StopReason::EndTurn,
    };
    toolset_proto::TurnEvent {
        event: Some(turn_event::Event::Complete(toolset_proto::TurnComplete {
            stop_reason: stop as i32,
            content,
            tool_calls,
        })),
    }
}

pub fn error_turn_event(message: String) -> toolset_proto::TurnEvent {
    use toolset_proto::turn_event;
    toolset_proto::TurnEvent {
        event: Some(turn_event::Event::Error(toolset_proto::TurnError {
            code: 0,
            message,
        })),
    }
}

pub fn collect_text(events: &[StreamEvent]) -> Option<String> {
    let mut text = String::new();
    for event in events {
        if let StreamEvent::ContentDelta { text: t } = event {
            text.push_str(t);
        }
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(test)]
mod provider_helpers {
    use super::*;

    #[test]
    fn collect_text_from_deltas() {
        let events = vec![
            StreamEvent::ContentDelta {
                text: "Hello ".into(),
            },
            StreamEvent::ContentDelta {
                text: "world".into(),
            },
        ];
        assert_eq!(collect_text(&events), Some("Hello world".into()));

        let events = vec![StreamEvent::Done {
            stop_reason: "end_turn".into(),
        }];
        assert_eq!(collect_text(&events), None);
    }

    #[test]
    fn assemble_turn_complete_maps_stop_reasons() {
        use toolset_proto::turn_event;
        let cases = [
            ("end_turn", proto_common::StopReason::EndTurn),
            ("tool_use", proto_common::StopReason::ToolUse),
            ("max_tokens", proto_common::StopReason::MaxTokens),
        ];
        for (raw, want) in cases {
            let Some(turn_event::Event::Complete(complete)) =
                assemble_turn_complete(&[], raw).event
            else {
                panic!("expected a TurnComplete for {raw}");
            };
            assert_eq!(complete.stop_reason, want as i32, "{raw}");
        }
    }

    #[test]
    fn collect_tool_calls_assembles_from_events() {
        let events = vec![
            StreamEvent::ToolUseStart {
                id: "tc-1".into(),
                name: "bash".into(),
            },
            StreamEvent::ToolUseInput {
                json: r#"{"comm"#.into(),
            },
            StreamEvent::ToolUseInput {
                json: r#"and":"ls"}"#.into(),
            },
            StreamEvent::ToolUseStart {
                id: "tc-2".into(),
                name: "read".into(),
            },
            StreamEvent::ToolUseInput {
                json: r#"{"path":"foo.rs"}"#.into(),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".into(),
            },
        ];
        let calls = collect_tool_calls(&events);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "tc-1");
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].input_json, r#"{"command":"ls"}"#);
        assert_eq!(calls[1].id, "tc-2");
        assert_eq!(calls[1].name, "read");
        assert_eq!(calls[1].input_json, r#"{"path":"foo.rs"}"#);
    }

    #[test]
    fn collect_tool_calls_zero_args_no_input_events_yields_empty_object() {
        let events = vec![
            StreamEvent::ToolUseStart {
                id: "tc-1".into(),
                name: "notion-whoami".into(),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".into(),
            },
        ];
        let calls = collect_tool_calls(&events);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input_json, "{}");
    }

    #[test]
    fn collect_tool_calls_keeps_raw_string_on_invalid_json() {
        let events = vec![
            StreamEvent::ToolUseStart {
                id: "tc-1".into(),
                name: "bash".into(),
            },
            StreamEvent::ToolUseInput {
                json: "not valid json{".into(),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".into(),
            },
        ];
        let calls = collect_tool_calls(&events);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].input_json, "not valid json{",
            "input should stay as the raw accumulated string"
        );
    }

    #[test]
    fn format_enum_parses_only_known_lowercase_names() {
        let f: Format = serde_json::from_str("\"anthropic\"").unwrap();
        assert_eq!(f, Format::Anthropic);
        let f: Format = serde_json::from_str("\"openai\"").unwrap();
        assert_eq!(f, Format::OpenAi);
        let f: Format = serde_json::from_str("\"gemini\"").unwrap();
        assert_eq!(f, Format::Gemini);
        let result: Result<Format, _> = serde_json::from_str("\"banana\"");
        assert!(result.is_err());
    }

    #[test]
    fn claude_managed_fields_returns_anthropic_keys() {
        let provider = Format::Anthropic.build("https://api.anthropic.com/v1");
        assert_eq!(
            provider.managed_fields(),
            &["model", "messages", "system", "tools", "stream"]
        );
    }

    #[test]
    fn openai_managed_fields_returns_chat_completion_keys() {
        let provider = Format::OpenAi.build("https://api.openai.com/v1");
        assert_eq!(
            provider.managed_fields(),
            &["model", "messages", "tools", "stream"]
        );
    }
}
