use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::LocalBoxFuture;
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;
use tonic::Request;

use proto_common::{
    tool_result_frame, AwaitToolResultRequest, CallToolRequest, CancelTurnRequest,
    ChannelStreamIngestRequest, ChannelStreamReceiveRequest, ClearContextRequest,
    CompactContextRequest, ContentBlock, GetTurnStateRequest, ListAgentsRequest,
    ListSubAgentsRequest, MessageSubAgentRequest, ReadSubAgentLogRequest, StopSubAgentRequest,
    TakeBackMessageRequest, ToolListUpdate, ToolResultFrame, TurnState, TurnStateEvent,
    UserMessage, WatchToolsRequest,
};
use relay_controller::gateway::GatewayService;
use relay_controller::listener::ListenerClass;
use relay_proto::relay_gateway_server::RelayGateway;
use shared::auth::CHANNEL_RELAY_AUDIENCE;

mod common;
use common::apiserver::{
    assert_cut_on_next_item, bearer, bearer_classed, first_ack, load_identities,
    load_named_identity, next_item, state_for, state_with_harness, stream_err, K8s, ALICE,
    ALICE_TOKEN, BOB, BOB_TOKEN, CHANNEL_SLACK, CHANNEL_TOKEN,
};
use common::harness::{spawn_mock_harness, MockHarness};
use common::NAMESPACE;

async fn service(k8s: &Arc<K8s>) -> GatewayService {
    let state = state_for(
        k8s,
        &[
            (
                "user-alice",
                ALICE,
                "alpha,beta",
                &[("slack", "U0123ABCDEF")],
            ),
            ("user-bob", BOB, "gamma", &[]),
        ],
    )
    .await;
    GatewayService::new(state)
}

fn call_tool(agent: &str) -> CallToolRequest {
    CallToolRequest {
        name: "Bash".into(),
        input_json: "{}".into(),
        agent: agent.into(),
        sender: String::new(),
        sender_name: String::new(),
    }
}

fn receive(agent: &str, sender: &str) -> ChannelStreamReceiveRequest {
    ChannelStreamReceiveRequest {
        channel_hint: None,
        agent: agent.into(),
        sender: sender.into(),
    }
}

#[tokio::test]
async fn a_person_request_is_authorized_by_a_subject_review_for_the_caller() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        svc.dispatch_tool(bearer(ALICE_TOKEN, call_tool("alpha"))),
    )
    .await
    .expect("an allowed review must forward the call without hanging")
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unavailable);

    let reviews = k8s.seen_access_reviews();
    assert!(
        reviews.iter().any(|(_, r)| {
            r.pointer("/spec/resourceAttributes/name")
                .and_then(|v| v.as_str())
                == Some("ag-alpha")
                && r.pointer("/spec/user").and_then(|v| v.as_str()) == Some(ALICE)
                && r.pointer("/spec/resourceAttributes/namespace")
                    .and_then(|v| v.as_str())
                    == Some(NAMESPACE)
        }),
        "the relay must review ag-alpha for the authenticated subject in its \
         own namespace; got {reviews:?}"
    );
    assert!(
        reviews
            .iter()
            .all(|(token, _)| token.as_deref() != Some(ALICE_TOKEN)),
        "the caller's token is for its TokenReview only, never the credential \
         an access review rides; got {reviews:?}"
    );
}

#[allow(clippy::result_large_err)]
fn erased<'a, T: 'a>(
    call: impl std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>> + 'a,
) -> LocalBoxFuture<'a, Result<(), tonic::Status>> {
    call.map(|r| r.map(drop)).boxed_local()
}

#[tokio::test]
async fn each_agent_command_from_a_denied_subject_is_refused_without_a_harness_dial() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE);
    let svc = service(&k8s).await;
    let cases = [
        (
            "DispatchTool",
            erased(svc.dispatch_tool(bearer(ALICE_TOKEN, call_tool("gamma")))),
        ),
        (
            "CancelTurn",
            erased(svc.cancel_turn(bearer(
                ALICE_TOKEN,
                CancelTurnRequest {
                    agent: "gamma".into(),
                },
            ))),
        ),
        (
            "TakeBackMessage",
            erased(svc.take_back_message(bearer(
                ALICE_TOKEN,
                TakeBackMessageRequest {
                    agent: "gamma".into(),
                    sender: String::new(),
                },
            ))),
        ),
        (
            "ClearContext",
            erased(svc.clear_context(bearer(
                ALICE_TOKEN,
                ClearContextRequest {
                    agent: "gamma".into(),
                    sender: String::new(),
                    sender_name: String::new(),
                },
            ))),
        ),
        (
            "CompactContext",
            erased(svc.compact_context(bearer(
                ALICE_TOKEN,
                CompactContextRequest {
                    agent: "gamma".into(),
                    sender: String::new(),
                    sender_name: String::new(),
                },
            ))),
        ),
        (
            "ListSubAgents",
            erased(svc.list_sub_agents(bearer(
                ALICE_TOKEN,
                ListSubAgentsRequest {
                    agent: "gamma".into(),
                },
            ))),
        ),
        (
            "ReadSubAgentLog",
            erased(svc.read_sub_agent_log(bearer(
                ALICE_TOKEN,
                ReadSubAgentLogRequest {
                    agent: "gamma".into(),
                    path: "scout".into(),
                },
            ))),
        ),
        (
            "MessageSubAgent",
            erased(svc.message_sub_agent(bearer(
                ALICE_TOKEN,
                MessageSubAgentRequest {
                    agent: "gamma".into(),
                    path: "scout".into(),
                    text: "hello".into(),
                    sender: String::new(),
                    sender_name: String::new(),
                },
            ))),
        ),
        (
            "StopSubAgent",
            erased(svc.stop_sub_agent(bearer(
                ALICE_TOKEN,
                StopSubAgentRequest {
                    agent: "gamma".into(),
                    path: "scout".into(),
                },
            ))),
        ),
    ];
    for (command, call) in cases {
        let err = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("a denied review must be refused before the harness is dialed")
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{command}");
        assert!(
            err.message()
                .contains("caller cannot reach the named agent"),
            "{command}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_person_request_without_a_bearer_token_is_refused() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE);
    let svc = service(&k8s).await;

    let mut req = Request::new(call_tool("alpha"));
    req.extensions_mut().insert(ListenerClass::PersonToken);
    let err = svc.dispatch_tool(req).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("missing authorization metadata"),
        "the refusal must name the missing bearer; got {err:?}"
    );
    assert!(
        k8s.seen().is_empty(),
        "no review may run without a bearer; got {:?}",
        k8s.seen()
    );
}

#[tokio::test]
async fn a_token_the_apiserver_rejects_resolves_to_no_subject() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE);
    let svc = service(&k8s).await;

    let err = svc
        .list_agents(bearer("forged-token", ListAgentsRequest {}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(err.message().contains("invalid token"), "{err:?}");
}

#[tokio::test]
async fn list_agents_answers_the_watched_identity_table() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE);
    let svc = service(&k8s).await;

    let resp = svc
        .list_agents(bearer(ALICE_TOKEN, ListAgentsRequest {}))
        .await
        .expect("a bound subject must list its agents")
        .into_inner();
    let mut got = resp.agents;
    got.sort();
    assert_eq!(
        got,
        vec!["alpha".to_string(), "beta".to_string()],
        "the whole list from the identity ConfigMap, and nothing else"
    );
    assert!(
        k8s.seen_access_reviews().is_empty(),
        "ListAgents must not submit any access review or enumerate anything"
    );
    assert_eq!(
        k8s.seen_token_reviews().len(),
        1,
        "one TokenReview authenticates the caller"
    );
}

#[tokio::test]
async fn list_agents_for_an_unbound_subject_is_empty() {
    let k8s = K8s::with_token("mallory-token", "https://issuer.example#mallory");
    let svc = service(&k8s).await;

    let resp = svc
        .list_agents(bearer("mallory-token", ListAgentsRequest {}))
        .await
        .expect("an empty list is a valid answer")
        .into_inner();
    assert!(resp.agents.is_empty());
}

#[tokio::test]
async fn a_person_token_opens_a_receive_stream_on_a_reached_agent() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let resp = svc
        .channel_stream_receive(bearer(ALICE_TOKEN, receive("alpha", "")))
        .await
        .expect("a person token on a reached agent must open a receive stream");
    drop(resp);

    let reviews = k8s.seen_access_reviews();
    assert!(
        reviews.iter().any(|(_, r)| {
            r.pointer("/spec/user").and_then(|v| v.as_str()) == Some(ALICE)
                && r.pointer("/spec/resourceAttributes/name")
                    .and_then(|v| v.as_str())
                    == Some("ag-alpha")
        }),
        "the receive must be reviewed for the authenticated subject; got {reviews:?}"
    );
}

#[tokio::test]
async fn a_person_receive_on_an_unreached_agent_is_denied() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let err = stream_err(
        svc.channel_stream_receive(bearer(ALICE_TOKEN, receive("gamma", "")))
            .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller cannot reach the named agent"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_person_receive_naming_a_sender_is_refused() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", None);
    let svc = service(&k8s).await;

    let err = stream_err(
        svc.channel_stream_receive(bearer(ALICE_TOKEN, receive("alpha", "U0123ABCDEF")))
            .await,
    );
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .contains("sender is for the channel path only"),
        "{err:?}"
    );
}

fn alice_bob_and_channel() -> Arc<K8s> {
    K8s::with_tokens(&[
        (ALICE_TOKEN, ALICE),
        (BOB_TOKEN, BOB),
        (CHANNEL_TOKEN, CHANNEL_SLACK),
    ])
    .allow("ag-alpha", Some(ALICE))
    .allow("ag-alpha", Some(BOB))
}

async fn open_channel_stream(
    svc: &GatewayService,
    req: Request<ChannelStreamReceiveRequest>,
) -> String {
    let mut stream = svc
        .channel_stream_receive(req)
        .await
        .expect("the opener must be able to open its channel stream")
        .into_inner();
    let channel_stream_id = first_ack(&mut stream).await;
    std::mem::forget(stream);
    channel_stream_id
}

fn ingest(channel_stream_id: &str) -> ChannelStreamIngestRequest {
    ChannelStreamIngestRequest {
        channel_stream_id: channel_stream_id.into(),
        user_message: Some(UserMessage {
            content: vec![ContentBlock::default()],
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_removed_rolebinding_denies_the_next_request() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let err = svc
        .dispatch_tool(bearer(ALICE_TOKEN, call_tool("alpha")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unavailable, "bound: {err:?}");

    k8s.decisions.lock().unwrap().clear();
    let err = svc
        .dispatch_tool(bearer(ALICE_TOKEN, call_tool("alpha")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller cannot reach the named agent"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_removed_rolebinding_cuts_an_open_channel_streams_next_message() {
    let k8s = alice_bob_and_channel();
    let svc = service(&k8s).await;
    let ch = open_channel_stream(&svc, bearer(ALICE_TOKEN, receive("alpha", ""))).await;

    svc.channel_stream_ingest(bearer(ALICE_TOKEN, ingest(&ch)))
        .await
        .expect("bound: the ingest is accepted");

    k8s.decisions.lock().unwrap().clear();
    let err = svc
        .channel_stream_ingest(bearer(ALICE_TOKEN, ingest(&ch)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller cannot reach the named agent"),
        "{err:?}"
    );
}

#[tokio::test]
async fn another_persons_token_cannot_ingest_on_the_channel_stream() {
    let k8s = alice_bob_and_channel();
    let svc = service(&k8s).await;
    let ch = open_channel_stream(&svc, bearer(ALICE_TOKEN, receive("alpha", ""))).await;

    let err = svc
        .channel_stream_ingest(bearer(BOB_TOKEN, ingest(&ch)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller did not open this channel stream"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_channel_cannot_ingest_on_a_person_channel_stream() {
    let k8s = alice_bob_and_channel();
    let svc = service(&k8s).await;
    let ch = open_channel_stream(&svc, bearer(ALICE_TOKEN, receive("alpha", ""))).await;

    let err = svc
        .channel_stream_ingest(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            ingest(&ch),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller did not open this channel stream"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_person_cannot_ingest_on_a_channel_opened_stream() {
    let k8s = alice_bob_and_channel();
    let svc = service(&k8s).await;
    let ch = open_channel_stream(
        &svc,
        bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ),
    )
    .await;

    let err = svc
        .channel_stream_ingest(bearer(ALICE_TOKEN, ingest(&ch)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller did not open this channel stream"),
        "{err:?}"
    );
}

async fn service_with_alices_call(k8s: &Arc<K8s>) -> GatewayService {
    let state = state_for(
        k8s,
        &[
            ("user-alice", ALICE, "alpha,beta", &[]),
            ("user-bob", BOB, "alpha", &[]),
        ],
    )
    .await;
    state
        .record_dispatched_call("alice-call", ALICE, "alpha")
        .await;
    GatewayService::new(state)
}

fn await_req(call_id: &str, agent: &str) -> AwaitToolResultRequest {
    AwaitToolResultRequest {
        call_id: call_id.into(),
        agent: agent.into(),
    }
}

fn alice_and_bob_on_alpha() -> Arc<K8s> {
    K8s::with_tokens(&[(ALICE_TOKEN, ALICE), (BOB_TOKEN, BOB)])
        .allow("ag-alpha", Some(ALICE))
        .allow("ag-beta", Some(ALICE))
        .allow("ag-alpha", Some(BOB))
}

#[tokio::test]
async fn another_subject_cannot_await_a_call_it_did_not_dispatch() {
    let k8s = alice_and_bob_on_alpha();
    let svc = service_with_alices_call(&k8s).await;
    let err = stream_err(
        svc.await_tool_result(bearer(BOB_TOKEN, await_req("alice-call", "alpha")))
            .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("call belongs to a different subject or agent"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_call_is_not_awaited_through_another_agent() {
    let k8s = alice_and_bob_on_alpha();
    let svc = service_with_alices_call(&k8s).await;
    let err = stream_err(
        svc.await_tool_result(bearer(ALICE_TOKEN, await_req("alice-call", "beta")))
            .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("call belongs to a different subject or agent"),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_unknown_call_id_is_not_found() {
    let k8s = alice_and_bob_on_alpha();
    let svc = service_with_alices_call(&k8s).await;
    let err = stream_err(
        svc.await_tool_result(bearer(ALICE_TOKEN, await_req("no-such-call", "alpha")))
            .await,
    );
    assert_eq!(err.code(), tonic::Code::NotFound);
    assert!(
        err.message().contains("call_id is not registered"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_removed_handle_binding_cuts_an_open_channel_opened_stream() {
    let k8s = alice_bob_and_channel();
    let state = state_for(
        &k8s,
        &[("user-alice", ALICE, "alpha", &[("slack", "U0123ABCDEF")])],
    )
    .await;
    let svc = GatewayService::new(state.clone());

    let ch = open_channel_stream(
        &svc,
        bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ),
    )
    .await;

    svc.channel_stream_ingest(bearer_classed(
        CHANNEL_TOKEN,
        ListenerClass::ChannelToken,
        ingest(&ch),
    ))
    .await
    .expect("bound: the ingest is accepted");

    load_identities(&state, &[("user-alice", ALICE, "alpha", &[])]).await;

    let err = svc
        .channel_stream_ingest(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            ingest(&ch),
        ))
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        tonic::Code::PermissionDenied,
        "a removed handle binding must cut the open channel stream: {err:?}"
    );
    assert!(
        err.message()
            .contains("sender has no sysadmin handle binding"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_channel_senders_message_carries_the_display_name_of_the_person_its_handle_maps_to() {
    let k8s = alice_bob_and_channel();
    let state = state_for(&k8s, &[]).await;
    load_named_identity(
        &state,
        ("user-alice", ALICE, "alpha", &[("slack", "U0123ABCDEF")]),
        "Alice Liddell",
    )
    .await;
    let svc = GatewayService::new(state.clone());
    let mut harness_bus = state.subscribe_or_create("alpha").await;

    let ch = open_channel_stream(
        &svc,
        bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ),
    )
    .await;
    svc.channel_stream_ingest(bearer_classed(
        CHANNEL_TOKEN,
        ListenerClass::ChannelToken,
        ingest(&ch),
    ))
    .await
    .expect("bound: the ingest is accepted");

    let queued = tokio::time::timeout(std::time::Duration::from_secs(5), harness_bus.recv())
        .await
        .expect("the message must reach the harness bus")
        .unwrap();
    assert_eq!(
        (queued.sender.as_str(), queued.sender_name.as_str()),
        (ALICE, "Alice Liddell")
    );
}

#[tokio::test]
async fn a_removed_rolebinding_cuts_an_open_receive_stream() {
    let k8s = alice_bob_and_channel();
    let state = state_for(&k8s, &[("user-alice", ALICE, "alpha", &[])]).await;
    let svc = GatewayService::new(state.clone());
    let mut stream = svc
        .channel_stream_receive(bearer(ALICE_TOKEN, receive("alpha", "")))
        .await
        .expect("alice reaches alpha")
        .into_inner();
    first_ack(&mut stream).await;
    assert!(matches!(stream.next().await, Some(Ok(_))));

    k8s.decisions.lock().unwrap().clear();

    state.set_and_broadcast_turn_state("alpha", working()).await;
    assert_cut_on_next_item(&mut stream, "caller cannot reach the named agent").await;
}

#[tokio::test]
async fn an_expired_token_cuts_an_open_receive_stream() {
    let k8s = alice_bob_and_channel();
    let state = state_for(&k8s, &[("user-alice", ALICE, "alpha", &[])]).await;
    let svc = GatewayService::new(state.clone());
    let mut stream = svc
        .channel_stream_receive(bearer(ALICE_TOKEN, receive("alpha", "")))
        .await
        .expect("alice reaches alpha")
        .into_inner();
    first_ack(&mut stream).await;
    assert!(matches!(stream.next().await, Some(Ok(_))));

    k8s.tokens.lock().unwrap().remove(ALICE_TOKEN);

    state.set_and_broadcast_turn_state("alpha", working()).await;
    assert_cut_on_next_item(&mut stream, "invalid token").await;
}

#[tokio::test]
async fn a_removed_handle_binding_cuts_an_open_channel_receive_stream() {
    let k8s = alice_bob_and_channel();
    let state = state_for(
        &k8s,
        &[("user-alice", ALICE, "alpha", &[("slack", "U0123ABCDEF")])],
    )
    .await;
    let svc = GatewayService::new(state.clone());

    let mut stream = svc
        .channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ))
        .await
        .expect("a bound sender opens its stream")
        .into_inner();
    first_ack(&mut stream).await;
    assert!(
        matches!(stream.next().await, Some(Ok(_))),
        "replay arrives while bound"
    );

    load_identities(&state, &[("user-alice", ALICE, "alpha", &[])]).await;

    state.set_and_broadcast_turn_state("alpha", working()).await;
    assert_cut_on_next_item(&mut stream, "sender has no sysadmin handle binding").await;
}

#[tokio::test]
async fn a_channel_message_is_authorized_by_a_subject_review() {
    let k8s = K8s::with_token(CHANNEL_TOKEN, CHANNEL_SLACK).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let resp = svc
        .channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ))
        .await
        .expect("a bound sender on an allowed agent must be received");
    drop(resp);

    let token_reviews = k8s.seen_token_reviews();
    assert_eq!(
        token_reviews.len(),
        1,
        "one TokenReview per channel request"
    );
    assert_eq!(
        token_reviews[0]
            .1
            .pointer("/spec/token")
            .and_then(|v| v.as_str()),
        Some(CHANNEL_TOKEN),
        "the TokenReview must carry the channel's token"
    );
    assert!(
        token_reviews[0]
            .1
            .pointer("/spec/audiences")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.as_str() == Some(CHANNEL_RELAY_AUDIENCE)))
            .unwrap_or(false),
        "the channel TokenReview must pin the channel audience; got {}",
        token_reviews[0]
            .1
            .pointer("/spec/audiences")
            .cloned()
            .unwrap_or_default()
    );

    let reviews = k8s.seen_access_reviews();
    let sar = reviews
        .iter()
        .find(|(_, r)| r.pointer("/spec/user").and_then(|v| v.as_str()) == Some(ALICE))
        .expect("the relay must submit a SubjectAccessReview for the resolved subject");
    assert_eq!(
        sar.1
            .pointer("/spec/resourceAttributes/name")
            .and_then(|v| v.as_str()),
        Some("ag-alpha"),
        "the SAR must name the requested agent's harness Service"
    );
    assert_eq!(
        sar.1
            .pointer("/spec/resourceAttributes/namespace")
            .and_then(|v| v.as_str()),
        Some(NAMESPACE),
        "the SAR must carry RELAY_NAMESPACE, never a caller-supplied namespace"
    );
}

#[tokio::test]
async fn a_channel_message_from_an_unbound_sender_is_refused() {
    let k8s = K8s::with_token(CHANNEL_TOKEN, CHANNEL_SLACK);
    let svc = service(&k8s).await;

    let err = stream_err(
        svc.channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U999ZZZZZZZ"),
        ))
        .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("sender has no sysadmin handle binding"),
        "{err:?}"
    );
    assert!(
        k8s.seen_access_reviews().is_empty(),
        "an unbound sender must be refused before any access review"
    );
}

#[tokio::test]
async fn a_non_channel_serviceaccount_is_refused_on_the_channel_path() {
    let k8s = K8s::with_token(CHANNEL_TOKEN, "system:serviceaccount:tenant-other:ch-slack")
        .allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let err = stream_err(
        svc.channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ))
        .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("not a channel ServiceAccount"),
        "{}",
        err.message()
    );
}

#[tokio::test]
async fn a_channel_message_for_an_unreachable_agent_is_refused() {
    let k8s = K8s::with_token(CHANNEL_TOKEN, CHANNEL_SLACK);
    let svc = service(&k8s).await;

    let err = stream_err(
        svc.channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("gamma", "U0123ABCDEF"),
        ))
        .await,
    );
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message()
            .contains("caller cannot reach the named agent"),
        "{err:?}"
    );
}

fn turn_state(agent: &str) -> GetTurnStateRequest {
    GetTurnStateRequest {
        agent: agent.into(),
    }
}

fn working() -> TurnStateEvent {
    TurnStateEvent {
        state: TurnState::Working as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn get_turn_state_after_the_rolebinding_is_removed_is_refused() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let svc = service(&k8s).await;

    let idle = svc
        .get_turn_state(bearer(ALICE_TOKEN, turn_state("alpha")))
        .await
        .expect("a bound subject polls its turn state")
        .into_inner();
    assert_eq!(idle.state, TurnState::Idle as i32);

    k8s.decisions.lock().unwrap().clear();
    let err = svc
        .get_turn_state(bearer(ALICE_TOKEN, turn_state("alpha")))
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        tonic::Code::PermissionDenied,
        "a revoked subject must not read Ok(IDLE): {err:?}"
    );
    assert!(
        err.message()
            .contains("caller cannot reach the named agent"),
        "{err:?}"
    );
}

async fn alice_on_a_streaming_harness(
    k8s: &Arc<K8s>,
) -> (
    GatewayService,
    mpsc::Sender<Result<ToolListUpdate, tonic::Status>>,
    mpsc::Sender<Result<ToolResultFrame, tonic::Status>>,
) {
    let (updates, updates_rx) = mpsc::channel(4);
    let (frames, frames_rx) = mpsc::channel(4);
    let addr = spawn_mock_harness(MockHarness {
        tool_updates: Mutex::new(Some(updates_rx)),
        result_frames: Mutex::new(Some(frames_rx)),
        ..Default::default()
    })
    .await;
    let state = state_with_harness(k8s, &[("user-alice", ALICE, "alpha", &[])], addr).await;
    state
        .record_dispatched_call("alice-call", ALICE, "alpha")
        .await;
    (GatewayService::new(state), updates, frames)
}

fn stdout_frame(text: &str) -> ToolResultFrame {
    ToolResultFrame {
        frame: Some(tool_result_frame::Frame::Stdout(text.into())),
    }
}

async fn open_watch_tools(
    svc: &GatewayService,
    updates: &mpsc::Sender<Result<ToolListUpdate, tonic::Status>>,
) -> <GatewayService as RelayGateway>::WatchToolsStream {
    let mut stream = svc
        .watch_tools(bearer(
            ALICE_TOKEN,
            WatchToolsRequest {
                agent: "alpha".into(),
            },
        ))
        .await
        .expect("alice reaches alpha")
        .into_inner();
    updates.send(Ok(ToolListUpdate::default())).await.unwrap();
    assert!(
        matches!(next_item(&mut stream).await, Some(Ok(_))),
        "an update arrives while bound"
    );
    stream
}

async fn open_await_tool_result(
    svc: &GatewayService,
    frames: &mpsc::Sender<Result<ToolResultFrame, tonic::Status>>,
) -> <GatewayService as RelayGateway>::AwaitToolResultStream {
    let mut stream = svc
        .await_tool_result(bearer(ALICE_TOKEN, await_req("alice-call", "alpha")))
        .await
        .expect("alice awaits her own call")
        .into_inner();
    frames.send(Ok(stdout_frame("first"))).await.unwrap();
    assert!(
        matches!(next_item(&mut stream).await, Some(Ok(_))),
        "a frame arrives while bound"
    );
    stream
}

#[tokio::test]
async fn a_removed_rolebinding_cuts_an_open_watch_tools_stream() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let (svc, updates, _frames) = alice_on_a_streaming_harness(&k8s).await;
    let mut stream = open_watch_tools(&svc, &updates).await;

    k8s.decisions.lock().unwrap().clear();
    updates.send(Ok(ToolListUpdate::default())).await.unwrap();
    assert_cut_on_next_item(&mut stream, "caller cannot reach the named agent").await;
}

#[tokio::test]
async fn a_removed_rolebinding_cuts_an_open_await_tool_result_stream() {
    let k8s = K8s::with_token(ALICE_TOKEN, ALICE).allow("ag-alpha", Some(ALICE));
    let (svc, _updates, frames) = alice_on_a_streaming_harness(&k8s).await;
    let mut stream = open_await_tool_result(&svc, &frames).await;

    k8s.decisions.lock().unwrap().clear();
    frames.send(Ok(stdout_frame("second"))).await.unwrap();
    assert_cut_on_next_item(&mut stream, "caller cannot reach the named agent").await;
}

async fn open_channel_receive_stream(
    svc: &GatewayService,
) -> <GatewayService as RelayGateway>::ChannelStreamReceiveStream {
    let mut stream = svc
        .channel_stream_receive(bearer_classed(
            CHANNEL_TOKEN,
            ListenerClass::ChannelToken,
            receive("alpha", "U0123ABCDEF"),
        ))
        .await
        .expect("a bound sender opens its stream")
        .into_inner();
    first_ack(&mut stream).await;
    assert!(
        matches!(next_item(&mut stream).await, Some(Ok(_))),
        "replay arrives while bound"
    );
    stream
}

#[tokio::test]
async fn a_channel_streams_per_item_reviews_carry_the_channel_audience() {
    let k8s = alice_bob_and_channel();
    let state = state_for(
        &k8s,
        &[("user-alice", ALICE, "alpha", &[("slack", "U0123ABCDEF")])],
    )
    .await;
    let svc = GatewayService::new(state.clone());
    let mut stream = open_channel_receive_stream(&svc).await;

    state.set_and_broadcast_turn_state("alpha", working()).await;
    assert!(
        matches!(next_item(&mut stream).await, Some(Ok(_))),
        "a live turn reaches the channel while it is bound"
    );

    let reviews = k8s.seen_token_reviews();
    assert_eq!(reviews.len(), 4, "{reviews:?}");
    for (_, review) in &reviews {
        let audiences = review
            .pointer("/spec/audiences")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            audiences,
            vec![serde_json::Value::from(CHANNEL_RELAY_AUDIENCE)],
            "every review of the channel's token must pin the channel audience"
        );
    }
}
