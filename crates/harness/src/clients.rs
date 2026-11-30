use proto_common::{
    ContentBlock, EntryKind, SendServerNotificationRequest, SendServerRequestAndAwaitRequest,
    SendServerRequestAndAwaitResponse, StreamItem, SubscribeRequest, TurnStateEvent, UserMessage,
};
use relay_proto::deliver_sub_agent_event_request::Event as SubAgentEvent;
use relay_proto::relay_internal_client::RelayInternalClient;
use relay_proto::{
    DeliverReplyRequest, DeliverStreamItemRequest, DeliverSubAgentEventRequest,
    DeliverTurnStateRequest,
};
use shared::auth::{SaTokenInterceptor, HARNESS_RELAY_TOKEN_PATH};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::Streaming;
use toolset_proto::{TurnEvent, TurnRequest};

type AuthenticatedChannel = InterceptedService<Channel, SaTokenInterceptor>;

#[async_trait::async_trait]
pub(crate) trait TurnSource: Send {
    async fn next_event(&mut self) -> Option<Result<TurnEvent, String>>;
}

#[derive(Debug)]
pub(crate) enum ServerRequestOutcome {
    Result(String),
    Error { code: i32, message: String },
    TimedOut,
    UnknownChannelStream,
    UnsupportedMethod,
}

impl From<SendServerRequestAndAwaitResponse> for ServerRequestOutcome {
    fn from(resp: SendServerRequestAndAwaitResponse) -> Self {
        if resp.timed_out {
            Self::TimedOut
        } else if resp.unknown_channel_stream {
            Self::UnknownChannelStream
        } else if resp.unsupported_method {
            Self::UnsupportedMethod
        } else if let Some(err) = resp.error {
            Self::Error {
                code: err.code,
                message: err.message,
            }
        } else {
            Self::Result(resp.result_json)
        }
    }
}

#[async_trait::async_trait]
pub(crate) trait InferenceRpc: Send {
    async fn turn(&mut self, request: TurnRequest) -> Result<Box<dyn TurnSource>, String>;
}

#[async_trait::async_trait]
pub(crate) trait RelayRpc: Send {
    async fn send_server_notification(
        &mut self,
        method: &str,
        params_json: &str,
    ) -> Result<bool, String>;
    async fn send_server_request_and_await(
        &mut self,
        request_id: &str,
        method: &str,
        params_json: &str,
        timeout_seconds: u32,
    ) -> Result<ServerRequestOutcome, String>;
    async fn deliver_stream_item(&mut self, item: StreamItem) -> Result<bool, String>;
    async fn deliver_reply(
        &mut self,
        kind: EntryKind,
        content: Vec<ContentBlock>,
    ) -> Result<bool, String>;
    async fn deliver_sub_agent_event(&mut self, event: SubAgentEvent) -> Result<bool, String>;
    async fn deliver_turn_state(&mut self, turn_state: TurnStateEvent) -> Result<bool, String>;
}

#[derive(Clone)]
pub(crate) struct RelayClient {
    inner: RelayInternalClient<AuthenticatedChannel>,
}

impl RelayClient {
    pub(crate) async fn connect(addr: &str) -> Result<Self, String> {
        let channel = shared::grpc_client::connect_with_keepalive(addr, "relay").await?;
        let inner = RelayInternalClient::with_interceptor(
            channel,
            SaTokenInterceptor::new(HARNESS_RELAY_TOKEN_PATH),
        );
        Ok(Self { inner })
    }

    pub(crate) async fn subscribe(&mut self) -> Result<Streaming<UserMessage>, String> {
        self.inner
            .subscribe(SubscribeRequest {})
            .await
            .map(|resp| resp.into_inner())
            .map_err(|e| format!("subscribe RPC failed: {e}"))
    }
}

#[async_trait::async_trait]
impl RelayRpc for RelayClient {
    async fn send_server_notification(
        &mut self,
        method: &str,
        params_json: &str,
    ) -> Result<bool, String> {
        let resp = self
            .inner
            .send_server_notification(SendServerNotificationRequest {
                method: method.to_string(),
                params_json: params_json.to_string(),
            })
            .await
            .map_err(|e| format!("send_server_notification RPC failed: {e}"))?
            .into_inner();
        Ok(resp.delivered)
    }

    async fn send_server_request_and_await(
        &mut self,
        request_id: &str,
        method: &str,
        params_json: &str,
        timeout_seconds: u32,
    ) -> Result<ServerRequestOutcome, String> {
        let resp = self
            .inner
            .send_server_request_and_await(SendServerRequestAndAwaitRequest {
                request_id: request_id.to_string(),
                method: method.to_string(),
                params_json: params_json.to_string(),
                timeout_seconds,
            })
            .await
            .map_err(|e| format!("send_server_request_and_await RPC failed: {e}"))?
            .into_inner();
        Ok(ServerRequestOutcome::from(resp))
    }

    async fn deliver_stream_item(&mut self, item: StreamItem) -> Result<bool, String> {
        let resp = self
            .inner
            .deliver_stream_item(DeliverStreamItemRequest { item: Some(item) })
            .await
            .map_err(|e| format!("deliver_stream_item RPC failed: {e}"))?
            .into_inner();
        Ok(resp.delivered)
    }

    async fn deliver_reply(
        &mut self,
        kind: EntryKind,
        content: Vec<ContentBlock>,
    ) -> Result<bool, String> {
        let resp = self
            .inner
            .deliver_reply(DeliverReplyRequest {
                content,
                kind: kind.into(),
            })
            .await
            .map_err(|e| format!("deliver_reply RPC failed: {e}"))?
            .into_inner();
        Ok(resp.delivered)
    }

    async fn deliver_sub_agent_event(&mut self, event: SubAgentEvent) -> Result<bool, String> {
        let resp = self
            .inner
            .deliver_sub_agent_event(DeliverSubAgentEventRequest { event: Some(event) })
            .await
            .map_err(|e| format!("deliver_sub_agent_event RPC failed: {e}"))?
            .into_inner();
        Ok(resp.delivered)
    }

    async fn deliver_turn_state(&mut self, turn_state: TurnStateEvent) -> Result<bool, String> {
        let resp = self
            .inner
            .deliver_turn_state(DeliverTurnStateRequest {
                turn_state: Some(turn_state),
            })
            .await
            .map_err(|e| format!("deliver_turn_state RPC failed: {e}"))?
            .into_inner();
        Ok(resp.delivered)
    }
}
