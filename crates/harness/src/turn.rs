use std::time::Duration;

use proto_common::{
    item_delta, item_start, stream_item, ItemDelta, ItemStart, ItemStop, StreamItem, TextItem,
    ToolUseItem,
};
use proto_common::{ContentBlock, StopReason, ToolCall, ToolOutcome};
use toolset_proto::{turn_event, TurnComplete, TurnEvent};

use crate::clients::{RelayRpc, TurnSource};

#[async_trait::async_trait]
pub(crate) trait StreamSink: Send {
    async fn emit(&mut self, item: StreamItem);
}

pub(crate) struct NullSink;

#[async_trait::async_trait]
impl StreamSink for NullSink {
    async fn emit(&mut self, _item: StreamItem) {}
}

pub(crate) struct GatewaySink<'a> {
    pub(crate) rpc: &'a mut dyn RelayRpc,
}

#[async_trait::async_trait]
impl StreamSink for GatewaySink<'_> {
    async fn emit(&mut self, item: StreamItem) {
        if let Err(e) = self.rpc.deliver_stream_item(item).await {
            tracing::warn!(error = %e, "failed to deliver streamed item");
        }
    }
}

pub(crate) struct EmitState {
    message_id: String,
    text_item: Option<String>,
    tool_item: Option<String>,
    text_runs: u64,
}

impl EmitState {
    pub(crate) fn new(message_id: String) -> Self {
        Self {
            message_id,
            text_item: None,
            tool_item: None,
            text_runs: 0,
        }
    }

    fn next_frame(&mut self, item_id: String, phase: stream_item::Phase) -> StreamItem {
        StreamItem {
            event_id: uuid::Uuid::new_v4().to_string(),
            item_id,
            message_id: self.message_id.clone(),
            phase: Some(phase),
        }
    }

    pub(crate) fn tool_stop(&mut self, item_id: String, outcome: ToolOutcome) -> StreamItem {
        self.next_frame(
            item_id,
            stream_item::Phase::Stop(ItemStop {
                outcome: outcome as i32,
            }),
        )
    }
}

fn stream_items_for(event: &TurnEvent, state: &mut EmitState) -> Vec<StreamItem> {
    match &event.event {
        Some(turn_event::Event::ContentDelta(d)) if !d.text.is_empty() => {
            let mut frames = Vec::new();
            let item_id = match &state.text_item {
                Some(id) => id.clone(),
                None => {
                    state.text_runs += 1;
                    let id = format!("text-{}", state.text_runs);
                    state.text_item = Some(id.clone());
                    frames.push(state.next_frame(
                        id.clone(),
                        stream_item::Phase::Start(ItemStart {
                            kind: Some(item_start::Kind::Text(TextItem {})),
                        }),
                    ));
                    id
                }
            };
            frames.push(state.next_frame(
                item_id,
                stream_item::Phase::Delta(ItemDelta {
                    kind: Some(item_delta::Kind::TextDelta(d.text.clone())),
                }),
            ));
            frames
        }
        Some(turn_event::Event::ToolUseStart(t)) => {
            let mut frames = Vec::new();
            if let Some(id) = state.text_item.take() {
                frames.push(state.next_frame(id, stream_item::Phase::Stop(ItemStop::default())));
            }
            state.tool_item = Some(t.id.clone());
            frames.push(state.next_frame(
                t.id.clone(),
                stream_item::Phase::Start(ItemStart {
                    kind: Some(item_start::Kind::ToolUse(ToolUseItem {
                        name: t.name.clone(),
                    })),
                }),
            ));
            frames
        }
        Some(turn_event::Event::ToolUseInput(i)) => match &state.tool_item {
            Some(id) => vec![state.next_frame(
                id.clone(),
                stream_item::Phase::Delta(ItemDelta {
                    kind: Some(item_delta::Kind::ToolInputJson(i.partial_json.clone())),
                }),
            )],
            None => vec![],
        },
        _ => vec![],
    }
}

#[derive(Debug)]
pub(crate) struct TurnResult {
    pub stop_reason: StopReason,
    pub content: Vec<ContentBlock>,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug)]
pub(crate) enum TurnAbort {
    Ended(String),
    Cancelled,
}

pub(crate) async fn consume_turn_stream(
    source: &mut dyn TurnSource,
    idle_gap: Duration,
    sink: &mut dyn StreamSink,
    emit: &mut EmitState,
    token: &tokio_util::sync::CancellationToken,
) -> Result<TurnResult, TurnAbort> {
    loop {
        let event = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(TurnAbort::Cancelled),
            r = tokio::time::timeout(idle_gap, source.next_event()) => r,
        };
        match event {
            Err(_) => {
                return Err(TurnAbort::Ended(format!(
                    "idle timeout: no inference-job progress in {}s",
                    idle_gap.as_secs()
                )))
            }
            Ok(None) => return Err(TurnAbort::Ended("stream ended without TurnComplete".into())),
            Ok(Some(event)) => {
                let event = event.map_err(TurnAbort::Ended)?;
                for frame in stream_items_for(&event, emit) {
                    sink.emit(frame).await;
                }
                if let Some(result) = process_turn_event(event).map_err(TurnAbort::Ended)? {
                    return Ok(result);
                }
            }
        }
    }
}

fn process_turn_event(event: TurnEvent) -> Result<Option<TurnResult>, String> {
    match event.event {
        Some(turn_event::Event::Complete(TurnComplete {
            stop_reason,
            content,
            tool_calls,
            ..
        })) => {
            let reason = StopReason::try_from(stop_reason).unwrap_or(StopReason::Unspecified);
            Ok(Some(TurnResult {
                stop_reason: reason,
                content,
                tool_calls,
            }))
        }
        Some(turn_event::Event::Error(e)) => Err(format!("turn error {}: {}", e.code, e.message)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use toolset_proto::{ToolUseInput, ToolUseStart, TurnError};

    use crate::test_doubles::{content_delta, text_delta_of};

    fn tool_start(id: &str, name: &str) -> TurnEvent {
        TurnEvent {
            event: Some(turn_event::Event::ToolUseStart(ToolUseStart {
                id: id.into(),
                name: name.into(),
            })),
        }
    }

    fn tool_input(partial: &str) -> TurnEvent {
        TurnEvent {
            event: Some(turn_event::Event::ToolUseInput(ToolUseInput {
                partial_json: partial.into(),
            })),
        }
    }

    fn tool_input_of(frame: &StreamItem) -> Option<&str> {
        match &frame.phase {
            Some(stream_item::Phase::Delta(ItemDelta {
                kind: Some(item_delta::Kind::ToolInputJson(j)),
            })) => Some(j),
            _ => None,
        }
    }

    fn is_text_start(frame: &StreamItem) -> bool {
        matches!(
            &frame.phase,
            Some(stream_item::Phase::Start(ItemStart {
                kind: Some(item_start::Kind::Text(_)),
            }))
        )
    }

    fn tool_name_of(frame: &StreamItem) -> Option<&str> {
        match &frame.phase {
            Some(stream_item::Phase::Start(ItemStart {
                kind: Some(item_start::Kind::ToolUse(t)),
            })) => Some(&t.name),
            _ => None,
        }
    }

    #[test]
    fn content_delta_opens_text_item_then_delta() {
        let mut state = EmitState::new("mid-1".into());
        let frames = stream_items_for(&content_delta("hello"), &mut state);
        assert_eq!(frames.len(), 2, "first delta emits Start then Delta");
        assert!(is_text_start(&frames[0]));
        assert_eq!(text_delta_of(&frames[1]), Some("hello"));
        assert_eq!(frames[0].item_id, frames[1].item_id);
        assert_eq!(frames[0].message_id, "mid-1");
    }

    #[test]
    fn subsequent_text_deltas_reuse_open_item_without_restart() {
        let mut state = EmitState::new("c".into());
        let first = stream_items_for(&content_delta("a"), &mut state);
        let second = stream_items_for(&content_delta("b"), &mut state);
        assert_eq!(second.len(), 1);
        assert_eq!(text_delta_of(&second[0]), Some("b"));
        assert_eq!(second[0].item_id, first[0].item_id);
    }

    #[test]
    fn tool_start_carries_name_and_upstream_id() {
        let mut state = EmitState::new("c".into());
        let frames = stream_items_for(&tool_start("tc-1", "Bash"), &mut state);
        assert_eq!(frames.len(), 1);
        assert_eq!(tool_name_of(&frames[0]), Some("Bash"));
        assert_eq!(frames[0].item_id, "tc-1");
    }

    #[test]
    fn tool_input_delta_shares_tool_item_id() {
        let mut state = EmitState::new("c".into());
        let start = stream_items_for(&tool_start("tc-1", "Bash"), &mut state);
        let delta = stream_items_for(&tool_input(r#"{"cmd""#), &mut state);
        assert_eq!(delta.len(), 1);
        assert_eq!(tool_input_of(&delta[0]), Some(r#"{"cmd""#));
        assert_eq!(delta[0].item_id, start[0].item_id);
    }

    #[test]
    fn tool_start_closes_open_text_run() {
        let mut state = EmitState::new("c".into());
        stream_items_for(&content_delta("thinking"), &mut state);
        let frames = stream_items_for(&tool_start("tc-1", "Bash"), &mut state);
        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0].phase, Some(stream_item::Phase::Stop(_))));
        assert_eq!(tool_name_of(&frames[1]), Some("Bash"));
    }

    #[test]
    fn separate_text_runs_number_item_ids_sequentially() {
        let mut state = EmitState::new("c".into());
        let first = stream_items_for(&content_delta("a"), &mut state);
        stream_items_for(&tool_start("t", "Bash"), &mut state);
        let second = stream_items_for(&content_delta("b"), &mut state);

        assert!(is_text_start(&first[0]));
        assert!(is_text_start(&second[0]));
        assert_eq!(first[0].item_id, "text-1");
        assert_eq!(second[0].item_id, "text-2");
        assert_ne!(first[0].item_id, second[0].item_id);
    }

    #[tokio::test]
    async fn frames_emit_before_terminal_complete() {
        use std::collections::VecDeque;

        use crate::test_doubles::{complete_turn, CapturingSink, ScriptedSource};

        let mut src = ScriptedSource {
            events: VecDeque::from(
                [
                    vec![
                        content_delta("hi"),
                        tool_start("t", "Bash"),
                        tool_input("{}"),
                    ],
                    complete_turn(StopReason::EndTurn, "", &[]),
                ]
                .concat(),
            ),
        };
        let mut sink = CapturingSink(vec![]);
        let mut emit = EmitState::new("c".into());
        let token = tokio_util::sync::CancellationToken::new();
        let result = consume_turn_stream(
            &mut src,
            std::time::Duration::from_secs(45),
            &mut sink,
            &mut emit,
            &token,
        )
        .await
        .unwrap();
        assert_eq!(result.stop_reason, StopReason::EndTurn);
        assert_eq!(sink.0.len(), 5);
        assert!(is_text_start(&sink.0[0]));
        assert_eq!(text_delta_of(&sink.0[1]), Some("hi"));
        assert!(matches!(sink.0[2].phase, Some(stream_item::Phase::Stop(_))));
        assert_eq!(tool_name_of(&sink.0[3]), Some("Bash"));
        assert_eq!(tool_input_of(&sink.0[4]), Some("{}"));
    }

    #[test]
    fn process_error_event_returns_err_with_code_and_message() {
        let event = TurnEvent {
            event: Some(turn_event::Event::Error(TurnError {
                code: 42,
                message: "boom".to_string(),
            })),
        };
        let err = process_turn_event(event).unwrap_err();
        assert!(err.contains("42"));
        assert!(err.contains("boom"));
    }

    #[tokio::test]
    async fn idle_timeout_fires_on_inference_job_silence() {
        let mut src = crate::test_doubles::ParkedSource;
        let mut sink = NullSink;
        let mut emit = EmitState::new("c".into());
        let token = tokio_util::sync::CancellationToken::new();
        let res = consume_turn_stream(
            &mut src,
            std::time::Duration::from_millis(50),
            &mut sink,
            &mut emit,
            &token,
        )
        .await;
        assert!(matches!(res.unwrap_err(), TurnAbort::Ended(e) if e.contains("idle timeout")));
    }

    #[tokio::test]
    async fn stream_ends_without_terminal_returns_err() {
        let mut src = crate::test_doubles::ScriptedSource {
            events: std::collections::VecDeque::new(),
        };
        let mut sink = NullSink;
        let mut emit = EmitState::new("c".into());
        let token = tokio_util::sync::CancellationToken::new();
        let res = consume_turn_stream(
            &mut src,
            std::time::Duration::from_secs(45),
            &mut sink,
            &mut emit,
            &token,
        )
        .await;
        assert!(matches!(
            res.unwrap_err(),
            TurnAbort::Ended(e) if e.contains("stream ended without TurnComplete")
        ));
    }

    #[tokio::test]
    async fn cancel_abandons_stream_before_it_completes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct Endless {
            polled: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl crate::clients::TurnSource for Endless {
            async fn next_event(&mut self) -> Option<Result<TurnEvent, String>> {
                self.polled.fetch_add(1, Ordering::SeqCst);
                Some(Ok(content_delta("more")))
            }
        }

        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();

        let polled = Arc::new(AtomicUsize::new(0));
        let mut src = Endless {
            polled: polled.clone(),
        };
        let mut sink = NullSink;
        let mut emit = EmitState::new("c".into());

        let outcome = consume_turn_stream(
            &mut src,
            std::time::Duration::from_secs(45),
            &mut sink,
            &mut emit,
            &token,
        )
        .await;

        assert!(
            matches!(outcome, Err(TurnAbort::Cancelled)),
            "a fired cancel must abandon the turn as Cancelled, got {outcome:?}"
        );
        assert_eq!(
            polled.load(Ordering::SeqCst),
            0,
            "a fired cancel never polls the source"
        );
    }
}
