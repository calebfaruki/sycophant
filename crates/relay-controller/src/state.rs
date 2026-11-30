use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use proto_common::{
    channel_stream_outbound, ChannelStreamOutbound, ClientResponseError, Heartbeat, ServerRequest,
    TurnState, TurnStateEvent, UserMessage,
};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, RwLock};
use tokio::task::AbortHandle;

use crate::harness_client::HarnessClientPool;
use crate::identity::IdentityTable;

pub enum ServerRequestOutcome {
    Result(String),
    Error(ClientResponseError),
}

#[derive(Debug)]
pub enum ServerRequestError {
    UnknownChannelStream,
    UnsupportedMethod,
    SendFailed,
    Timeout,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelStreamOpener {
    Person,
    Channel { channel: String, sender: String },
}

pub struct ChannelStreamEntry {
    pub opener: ChannelStreamOpener,
    pub subject: String,
    pub agent: String,
    pub tx: mpsc::Sender<ChannelStreamOutbound>,
    pub supported_methods: Mutex<HashSet<String>>,
    pub heartbeat_handle: Mutex<Option<AbortHandle>>,
}

#[derive(Default)]
pub struct SubscriberRegistry {
    senders: RwLock<HashMap<String, broadcast::Sender<UserMessage>>>,
}

impl SubscriberRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn subscribe_or_create(&self, agent: &str) -> broadcast::Receiver<UserMessage> {
        {
            let senders = self.senders.read().await;
            if let Some(tx) = senders.get(agent) {
                return tx.subscribe();
            }
        }
        let mut senders = self.senders.write().await;
        senders
            .entry(agent.to_string())
            .or_insert_with(|| broadcast::channel(16).0)
            .subscribe()
    }

    pub async fn notify(&self, agent: &str, message: UserMessage) {
        let senders = self.senders.read().await;
        if let Some(tx) = senders.get(agent) {
            let _ = tx.send(message);
        }
    }
}

pub struct GatewayState {
    channel_streams: RwLock<HashMap<String, ChannelStreamEntry>>,
    last_turn_state: RwLock<HashMap<String, TurnStateEvent>>,
    subscribers: SubscriberRegistry,
    identity: Arc<RwLock<IdentityTable>>,
    dispatched_calls: RwLock<HashMap<String, (String, String)>>,
    kube_client: Option<kube::Client>,
    namespace: String,
    harness_clients: Arc<HarnessClientPool>,
    idp_issuer: String,
    idp_audience: String,
    idp_certificate_authority: String,
    pending_server_requests:
        RwLock<HashMap<(String, String), oneshot::Sender<ServerRequestOutcome>>>,
    heartbeat_interval: Duration,
}

impl GatewayState {
    pub fn new(kube_client: Option<kube::Client>, namespace: String) -> Self {
        let harness_clients = HarnessClientPool::new(&namespace);
        Self {
            channel_streams: RwLock::new(HashMap::new()),
            last_turn_state: RwLock::new(HashMap::new()),
            subscribers: SubscriberRegistry::new(),
            identity: Arc::new(RwLock::new(IdentityTable::default())),
            dispatched_calls: RwLock::new(HashMap::new()),
            kube_client,
            namespace,
            harness_clients,
            idp_issuer: String::new(),
            idp_audience: String::new(),
            idp_certificate_authority: String::new(),
            pending_server_requests: RwLock::new(HashMap::new()),
            heartbeat_interval: Duration::from_secs(15),
        }
    }

    pub fn set_heartbeat_interval(&mut self, interval: Duration) {
        self.heartbeat_interval = interval;
    }

    pub fn new_with_idp(
        kube_client: Option<kube::Client>,
        namespace: String,
        idp_issuer: String,
        idp_audience: String,
        idp_certificate_authority: String,
    ) -> Self {
        Self {
            idp_issuer,
            idp_audience,
            idp_certificate_authority,
            ..Self::new(kube_client, namespace)
        }
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn with_harness_template(
        kube_client: Option<kube::Client>,
        namespace: String,
        template: String,
    ) -> Self {
        Self {
            harness_clients: HarnessClientPool::from_service_template(template),
            ..Self::new(kube_client, namespace)
        }
    }

    pub fn identity(&self) -> Arc<RwLock<IdentityTable>> {
        self.identity.clone()
    }

    pub fn idp_config(&self) -> (&str, &str, &str) {
        (
            &self.idp_issuer,
            &self.idp_audience,
            &self.idp_certificate_authority,
        )
    }

    pub async fn record_dispatched_call(&self, call_id: &str, subject: &str, agent: &str) {
        self.dispatched_calls.write().await.insert(
            call_id.to_string(),
            (subject.to_string(), agent.to_string()),
        );
    }

    pub async fn dispatched_call(&self, call_id: &str) -> Option<(String, String)> {
        self.dispatched_calls.read().await.get(call_id).cloned()
    }

    pub fn kube_client(&self) -> Option<&kube::Client> {
        self.kube_client.as_ref()
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn harness_clients(&self) -> &Arc<HarnessClientPool> {
        &self.harness_clients
    }

    pub async fn subscribe_or_create(&self, agent: &str) -> broadcast::Receiver<UserMessage> {
        self.subscribers.subscribe_or_create(agent).await
    }

    pub async fn notify_subscriber(&self, agent: &str, message: UserMessage) {
        self.subscribers.notify(agent, message).await;
    }

    pub async fn mint_channel_stream(
        &self,
        opener: ChannelStreamOpener,
        subject: String,
        agent: String,
        tx: mpsc::Sender<ChannelStreamOutbound>,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        self.channel_streams.write().await.insert(
            id.clone(),
            ChannelStreamEntry {
                opener,
                subject,
                agent,
                tx,
                supported_methods: Mutex::new(HashSet::new()),
                heartbeat_handle: Mutex::new(None),
            },
        );
        id
    }

    pub async fn unregister_channel_stream(&self, channel_stream_id: &str) {
        if let Some(entry) = self.channel_streams.write().await.remove(channel_stream_id) {
            if let Some(handle) = entry.heartbeat_handle.lock().await.take() {
                handle.abort();
            }
        }
    }

    pub async fn send_to_agent(&self, agent: &str, msg: ChannelStreamOutbound) -> usize {
        let senders = self.agent_senders(agent).await;
        send_to_each(agent, senders, msg).await
    }

    async fn agent_senders(
        &self,
        agent: &str,
    ) -> Vec<(String, mpsc::Sender<ChannelStreamOutbound>)> {
        self.channel_streams
            .read()
            .await
            .iter()
            .filter(|(_, e)| e.agent == agent)
            .map(|(id, e)| (id.clone(), e.tx.clone()))
            .collect()
    }

    pub async fn spawn_heartbeat(&self, channel_stream_id: &str) {
        let interval = self.heartbeat_interval;
        if interval.is_zero() {
            return;
        }
        let channel_streams = self.channel_streams.read().await;
        let Some(entry) = channel_streams.get(channel_stream_id) else {
            return;
        };
        let tx = entry.tx.clone();
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let msg = ChannelStreamOutbound {
                    command: Some(channel_stream_outbound::Command::Heartbeat(Heartbeat {})),
                };
                if tx.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let abort_handle = task.abort_handle();
        *entry.heartbeat_handle.lock().await = Some(abort_handle);
    }

    pub async fn channel_stream_binding(
        &self,
        channel_stream_id: &str,
    ) -> Option<(ChannelStreamOpener, String, String)> {
        self.channel_streams
            .read()
            .await
            .get(channel_stream_id)
            .map(|entry| {
                (
                    entry.opener.clone(),
                    entry.subject.clone(),
                    entry.agent.clone(),
                )
            })
    }

    pub async fn set_and_broadcast_turn_state(&self, agent: &str, event: TurnStateEvent) -> usize {
        let senders = {
            let mut records = self.last_turn_state.write().await;
            records.insert(
                agent.to_string(),
                TurnStateEvent {
                    state: event.state,
                    reason: event.reason.clone(),
                    code: event.code.clone(),
                    ..Default::default()
                },
            );
            self.agent_senders(agent).await
        };
        let msg = ChannelStreamOutbound {
            command: Some(channel_stream_outbound::Command::TurnState(event)),
        };
        send_to_each(agent, senders, msg).await
    }

    pub async fn turn_state_record(&self, agent: &str) -> TurnStateEvent {
        recorded_or_idle(&*self.last_turn_state.read().await, agent)
    }

    pub async fn replay_turn_state(&self, channel_stream_id: &str) {
        let records = self.last_turn_state.read().await;
        let channel_streams = self.channel_streams.read().await;
        let Some(entry) = channel_streams.get(channel_stream_id) else {
            return;
        };
        let event = recorded_or_idle(&records, &entry.agent);
        let msg = ChannelStreamOutbound {
            command: Some(channel_stream_outbound::Command::TurnState(event)),
        };
        let _ = entry.tx.try_send(msg);
    }

    pub async fn update_supported_methods(
        &self,
        channel_stream_id: &str,
        methods: Vec<String>,
    ) -> bool {
        let channel_streams = self.channel_streams.read().await;
        let Some(entry) = channel_streams.get(channel_stream_id) else {
            return false;
        };
        let mut guard = entry.supported_methods.lock().await;
        *guard = methods.into_iter().collect();
        true
    }

    pub async fn deliver_client_response(
        &self,
        agent: &str,
        request_id: &str,
        outcome: ServerRequestOutcome,
    ) -> bool {
        let key = (agent.to_string(), request_id.to_string());
        let mut pending = self.pending_server_requests.write().await;
        let Some(sender) = pending.remove(&key) else {
            return false;
        };
        sender.send(outcome).is_ok()
    }

    pub async fn send_server_notification(
        &self,
        agent: &str,
        method: &str,
        params_json: String,
    ) -> Result<(), ServerRequestError> {
        let channel_streams = self.channel_streams.read().await;
        let agent_channel_streams: Vec<_> = channel_streams
            .values()
            .filter(|e| e.agent == agent)
            .collect();
        if agent_channel_streams.is_empty() {
            return Err(ServerRequestError::UnknownChannelStream);
        }
        let mut any_sent = false;
        for entry in agent_channel_streams {
            if !entry.supported_methods.lock().await.contains(method) {
                continue;
            }
            let msg = ChannelStreamOutbound {
                command: Some(channel_stream_outbound::Command::ServerRequest(
                    ServerRequest {
                        request_id: String::new(),
                        method: method.to_string(),
                        params_json: params_json.clone(),
                    },
                )),
            };
            if entry.tx.send(msg).await.is_ok() {
                any_sent = true;
            }
        }
        if !any_sent {
            return Err(ServerRequestError::UnsupportedMethod);
        }
        Ok(())
    }

    pub async fn send_server_request_and_await(
        self: &Arc<Self>,
        agent: &str,
        request_id: &str,
        method: &str,
        params_json: String,
        timeout: Duration,
    ) -> Result<ServerRequestOutcome, ServerRequestError> {
        let (tx_oneshot, rx_oneshot) = oneshot::channel();
        {
            let channel_streams = self.channel_streams.read().await;
            let agent_channel_streams: Vec<_> = channel_streams
                .values()
                .filter(|e| e.agent == agent)
                .collect();
            if agent_channel_streams.is_empty() {
                return Err(ServerRequestError::UnknownChannelStream);
            }
            let any_supports = {
                let mut found = false;
                for entry in &agent_channel_streams {
                    if entry.supported_methods.lock().await.contains(method) {
                        found = true;
                        break;
                    }
                }
                found
            };
            if !any_supports {
                return Err(ServerRequestError::UnsupportedMethod);
            }
            self.pending_server_requests
                .write()
                .await
                .insert((agent.to_string(), request_id.to_string()), tx_oneshot);
            let msg = ChannelStreamOutbound {
                command: Some(channel_stream_outbound::Command::ServerRequest(
                    ServerRequest {
                        request_id: request_id.to_string(),
                        method: method.to_string(),
                        params_json,
                    },
                )),
            };
            let mut any_sent = false;
            for entry in &agent_channel_streams {
                if entry.tx.send(msg.clone()).await.is_ok() {
                    any_sent = true;
                }
            }
            if !any_sent {
                self.pending_server_requests
                    .write()
                    .await
                    .remove(&(agent.to_string(), request_id.to_string()));
                return Err(ServerRequestError::SendFailed);
            }
        }
        let agent_owned = agent.to_string();
        let request_id_owned = request_id.to_string();
        match tokio::time::timeout(timeout, rx_oneshot).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_)) => Err(ServerRequestError::Disconnected),
            Err(_) => {
                self.pending_server_requests
                    .write()
                    .await
                    .remove(&(agent_owned, request_id_owned));
                Err(ServerRequestError::Timeout)
            }
        }
    }
}

fn recorded_or_idle(records: &HashMap<String, TurnStateEvent>, agent: &str) -> TurnStateEvent {
    records.get(agent).cloned().unwrap_or(TurnStateEvent {
        state: TurnState::Idle as i32,
        ..Default::default()
    })
}

async fn send_to_each(
    agent: &str,
    senders: Vec<(String, mpsc::Sender<ChannelStreamOutbound>)>,
    msg: ChannelStreamOutbound,
) -> usize {
    let mut delivered = 0;
    for (channel_stream_id, tx) in senders {
        tracing::info!(agent = %agent, channel_stream_id = %channel_stream_id, "send_to_each: channel stream");
        if tx.send(msg.clone()).await.is_ok() {
            delivered += 1;
        }
    }
    delivered
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn make_state() -> Arc<GatewayState> {
        Arc::new(GatewayState::new(None, "default".into()))
    }

    pub(crate) async fn mint_person(
        state: &GatewayState,
        subject: &str,
        agent: &str,
        tx: mpsc::Sender<ChannelStreamOutbound>,
    ) -> String {
        state
            .mint_channel_stream(
                ChannelStreamOpener::Person,
                subject.into(),
                agent.into(),
                tx,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{make_state, mint_person};
    use super::*;

    fn extract_turn_state_event(msg: &ChannelStreamOutbound) -> Option<&TurnStateEvent> {
        match &msg.command {
            Some(channel_stream_outbound::Command::TurnState(e)) => Some(e),
            _ => None,
        }
    }

    #[tokio::test]
    async fn mint_channel_stream_returns_unique_ids() {
        let state = make_state();
        let (tx, _rx) = mpsc::channel(1);
        let a = mint_person(&state, "subject-ag", "ag", tx.clone()).await;
        let b = mint_person(&state, "subject-ag", "ag", tx).await;
        assert_ne!(a, b, "each mint must produce a distinct channel_stream_id");
    }

    #[tokio::test]
    async fn unregister_channel_stream_removes() {
        let state = make_state();
        let (tx, _rx) = mpsc::channel(1);
        let id = mint_person(&state, "subject-ag", "ag", tx).await;
        state.unregister_channel_stream(&id).await;
        assert!(state.channel_stream_binding(&id).await.is_none());
    }

    #[tokio::test]
    async fn set_and_broadcast_turn_state_emits_and_records_the_phase() {
        let state = make_state();
        let (tx, mut rx) = mpsc::channel(4);
        mint_person(&state, "subject-ag", "ag", tx).await;
        let delivered = state
            .set_and_broadcast_turn_state(
                "ag",
                TurnStateEvent {
                    state: TurnState::Working as i32,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(delivered, 1);
        let msg = rx.recv().await.unwrap();
        let event = extract_turn_state_event(&msg).unwrap();
        assert_eq!(event.state, TurnState::Working as i32);
        let rec = state.turn_state_record("ag").await;
        assert_eq!(rec.state(), TurnState::Working);
    }

    #[tokio::test]
    async fn set_and_broadcast_with_no_open_channel_stream_records_but_reports_unsent() {
        let state = make_state();
        assert_eq!(
            state
                .set_and_broadcast_turn_state(
                    "ag",
                    TurnStateEvent {
                        state: TurnState::Working as i32,
                        ..Default::default()
                    },
                )
                .await,
            0,
            "an agent with no open stream reports nothing sent"
        );
        let rec = state.turn_state_record("ag").await;
        assert_eq!(rec.state(), TurnState::Working);
    }

    #[tokio::test]
    async fn notify_subscriber_does_not_leak_to_other_agent() {
        let state = make_state();
        let mut alpha_rx = state.subscribe_or_create("alpha").await;
        let mut beta_rx = state.subscribe_or_create("beta").await;
        state
            .notify_subscriber(
                "alpha",
                UserMessage {
                    content: vec![],
                    sender: "only-alpha".into(),
                    reply_channel_stream: None,
                    message_id: String::new(),
                    sender_name: String::new(),
                },
            )
            .await;
        assert_eq!(alpha_rx.recv().await.unwrap().sender, "only-alpha");
        assert!(
            beta_rx.try_recv().is_err(),
            "beta's bus must not receive alpha's message"
        );
    }

    #[tokio::test]
    async fn notify_unknown_agent_is_noop() {
        let state = make_state();
        state
            .notify_subscriber(
                "never-opened",
                UserMessage {
                    content: vec![],
                    sender: "x".into(),
                    reply_channel_stream: None,
                    message_id: String::new(),
                    sender_name: String::new(),
                },
            )
            .await;
    }

    #[tokio::test]
    async fn send_server_notification_unsupported_method_errors() {
        let state = make_state();
        let (tx, _rx) = mpsc::channel(4);
        let _id = mint_person(&state, "subject-ag", "ag", tx).await;
        let err = state
            .send_server_notification("ag", "RevealPath", "{}".into())
            .await
            .unwrap_err();
        assert!(matches!(err, ServerRequestError::UnsupportedMethod));
    }

    #[tokio::test]
    async fn update_supported_methods_unknown_channel_stream_is_false() {
        let state = make_state();
        assert!(
            !state
                .update_supported_methods("ghost", vec!["X".into()])
                .await
        );
    }

    #[tokio::test]
    async fn send_server_notification_fans_out_to_every_supporting_channel_stream() {
        let state = make_state();
        let (tx, mut rx) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let id = mint_person(&state, "subject-ag", "ag", tx).await;
        let id_b = mint_person(&state, "subject-ag", "ag", tx_b).await;
        state
            .update_supported_methods(&id, vec!["RevealPath".into()])
            .await;
        state
            .update_supported_methods(&id_b, vec!["RevealPath".into()])
            .await;
        state
            .send_server_notification("ag", "RevealPath", "{\"p\":1}".into())
            .await
            .unwrap();
        assert!(
            rx_b.recv().await.is_some(),
            "every supporting agent channel stream must receive"
        );
        let msg = rx.recv().await.unwrap();
        match msg.command {
            Some(channel_stream_outbound::Command::ServerRequest(sr)) => {
                assert_eq!(sr.method, "RevealPath");
                assert!(
                    sr.request_id.is_empty(),
                    "notification carries empty request_id"
                );
            }
            other => panic!("expected ServerRequest, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_server_request_and_await_rejects_unsupported_method_without_dispatch() {
        let state = make_state();
        let (tx, mut rx) = mpsc::channel(4);
        let _id = mint_person(&state, "subject-ag", "ag", tx).await;
        let result = state
            .send_server_request_and_await(
                "ag",
                "req-1",
                "AskUser",
                "{}".into(),
                Duration::from_millis(200),
            )
            .await;
        assert!(matches!(result, Err(ServerRequestError::UnsupportedMethod)));
        assert!(
            rx.try_recv().is_err(),
            "no frame should be dispatched for an unsupported method"
        );
    }

    #[tokio::test]
    async fn send_server_request_and_await_times_out_and_cleans_up() {
        tokio::time::pause();
        let state = make_state();
        let (tx, _rx) = mpsc::channel(4);
        let id = mint_person(&state, "subject-ag", "ag", tx).await;
        state
            .update_supported_methods(&id, vec!["AskUser".into()])
            .await;
        let handle = tokio::spawn(async move {
            state
                .send_server_request_and_await(
                    "ag",
                    "req-1",
                    "AskUser",
                    "{}".into(),
                    Duration::from_secs(5),
                )
                .await
        });
        tokio::time::advance(Duration::from_secs(6)).await;
        let result = handle.await.unwrap();
        assert!(matches!(result, Err(ServerRequestError::Timeout)));
    }

    #[tokio::test]
    async fn send_server_request_and_await_delivers_client_response() {
        let state = make_state();
        let (tx, mut rx) = mpsc::channel(4);
        let id = mint_person(&state, "subject-ag", "ag", tx).await;
        state
            .update_supported_methods(&id, vec!["AskUser".into()])
            .await;
        let state_for_await = state.clone();
        let handle = tokio::spawn(async move {
            state_for_await
                .send_server_request_and_await(
                    "ag",
                    "req-7",
                    "AskUser",
                    "{}".into(),
                    Duration::from_secs(5),
                )
                .await
        });
        let _frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("ServerRequest frame must be dispatched before await")
            .unwrap();
        assert!(
            !state
                .deliver_client_response("", "req-7", ServerRequestOutcome::Result("ok".into()))
                .await,
            "empty agent should not match"
        );
        assert!(
            state
                .deliver_client_response("ag", "req-7", ServerRequestOutcome::Result("ok".into()))
                .await
        );
        let outcome = handle.await.unwrap().unwrap();
        match outcome {
            ServerRequestOutcome::Result(s) => assert_eq!(s, "ok"),
            ServerRequestOutcome::Error(_) => panic!("expected Result outcome"),
        }
    }

    #[tokio::test]
    async fn send_to_agent_fans_out_to_all_live_channel_streams() {
        let state = make_state();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let _a = mint_person(&state, "subject-ag", "ag", tx_a).await;
        let _b = mint_person(&state, "subject-ag", "ag", tx_b).await;
        let msg = ChannelStreamOutbound {
            command: Some(channel_stream_outbound::Command::Ack(
                proto_common::ChannelStreamAck {
                    channel_stream_id: "test".into(),
                },
            )),
        };
        let delivered = state.send_to_agent("ag", msg).await;
        assert_eq!(delivered, 2);
        assert!(rx_a.recv().await.is_some());
        assert!(rx_b.recv().await.is_some());
    }
}
