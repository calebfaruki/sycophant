use std::sync::Arc;

use futures::StreamExt;
use proto_common::{
    channel_stream_outbound, AwaitToolResultRequest, CallToolRequest, CancelToolRequest,
    CancelToolResponse, CancelTurnRequest, CancelTurnResponse, ChannelStreamAck,
    ChannelStreamIngestAck, ChannelStreamIngestRequest, ChannelStreamOutbound,
    ChannelStreamReceiveRequest, ClearContextRequest, ClearContextResponse, CompactContextRequest,
    CompactContextResponse, DispatchToolResponse, GetConversationHistoryRequest,
    GetConversationHistoryResponse, GetTurnStateRequest, ListAgentsRequest, ListAgentsResponse,
    ListSubAgentsRequest, ListSubAgentsResponse, MessageSubAgentRequest, MessageSubAgentResponse,
    ReadSubAgentLogRequest, StopSubAgentRequest, StopSubAgentResponse, TakeBackMessageRequest,
    TakeBackMessageResponse, ToolListUpdate, ToolResultFrame, TurnStateEvent, UserMessage,
    WatchToolsRequest,
};
use relay_proto::relay_gateway_server::RelayGateway;
use relay_proto::{DiscoverRequest, DiscoverResponse};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::harness_client::HarnessClient;
use crate::listener::ListenerClass;
use crate::state::{ChannelStreamOpener, GatewayState};
use shared::auth::{
    build_subject_access_review, extract_bearer_token, review_token_username,
    serviceaccount_from_username, CHANNEL_RELAY_AUDIENCE,
};

const CHANNEL_STREAM_DRAIN_SECS: u64 = 55;

const CHANNEL_SA_NAME_PREFIX: &str = "ch-";

#[derive(Clone, Debug)]
enum Caller {
    Person { subject: String },
    Channel { channel: String },
}

struct ChannelStreamDropGuard {
    state: Arc<GatewayState>,
    channel_stream_id: String,
}

impl Drop for ChannelStreamDropGuard {
    fn drop(&mut self) {
        let state = self.state.clone();
        let channel_stream_id = std::mem::take(&mut self.channel_stream_id);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(CHANNEL_STREAM_DRAIN_SECS)).await;
            tracing::info!(
                channel_stream_id = %channel_stream_id,
                "channel_stream_receive: drain elapsed after stream drop, unregistering channel stream"
            );
            state.unregister_channel_stream(&channel_stream_id).await;
        });
    }
}

struct GuardedStream<S> {
    inner: S,
    _guard: ChannelStreamDropGuard,
}

impl<S: futures::Stream + Unpin> futures::Stream for GuardedStream<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

type BoxedStream<T> = std::pin::Pin<Box<dyn futures::Stream<Item = Result<T, Status>> + Send>>;

async fn review_reach(
    client: kube::Client,
    namespace: &str,
    subject: &str,
    agent: &str,
) -> Result<(), Status> {
    let review: kube::Api<k8s_openapi::api::authorization::v1::SubjectAccessReview> =
        kube::Api::all(client);
    let result = review
        .create(
            &kube::api::PostParams::default(),
            &build_subject_access_review(subject, agent, namespace),
        )
        .await
        .map_err(|e| Status::internal(format!("SubjectAccessReview API error: {e}")))?;
    if result.status.map(|s| s.allowed).unwrap_or(false) {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "caller cannot reach the named agent",
        ))
    }
}

struct HandleCheck {
    identity: Arc<tokio::sync::RwLock<crate::identity::IdentityTable>>,
    channel: String,
    sender: String,
}

struct TokenCheck {
    token: String,
    audience: Option<&'static str>,
}

#[allow(clippy::result_large_err)]
fn token_check<T>(request: &Request<T>) -> Result<TokenCheck, Status> {
    let audience = match request.extensions().get::<ListenerClass>() {
        Some(ListenerClass::ChannelToken) => Some(CHANNEL_RELAY_AUDIENCE),
        _ => None,
    };
    Ok(TokenCheck {
        token: extract_bearer_token(request)?.to_string(),
        audience,
    })
}

pub struct GatewayService {
    state: Arc<GatewayState>,
}

fn denied_call() -> Status {
    Status::permission_denied("call belongs to a different subject or agent")
}

fn denied_sender() -> Status {
    Status::permission_denied("sender has no sysadmin handle binding")
}

async fn resolve_sender(
    identity: &tokio::sync::RwLock<crate::identity::IdentityTable>,
    channel: &str,
    sender: &str,
) -> Result<String, Status> {
    identity
        .read()
        .await
        .resolve_handle(channel, sender)
        .map(str::to_string)
        .ok_or_else(denied_sender)
}

async fn require_sender(
    identity: &tokio::sync::RwLock<crate::identity::IdentityTable>,
    channel: &str,
    sender: &str,
    subject: &str,
) -> Result<(), Status> {
    if resolve_sender(identity, channel, sender).await? == subject {
        Ok(())
    } else {
        Err(denied_sender())
    }
}

#[allow(clippy::result_large_err)]
fn require_agent(agent: &str) -> Result<(), Status> {
    if agent.is_empty() {
        return Err(Status::invalid_argument("request must name its agent"));
    }
    Ok(())
}

fn channel_from_service_account(username: &str, namespace: &str) -> Option<String> {
    serviceaccount_from_username(username)
        .and_then(|(ns, sa)| (ns == namespace).then_some(sa))
        .and_then(|sa| sa.strip_prefix(CHANNEL_SA_NAME_PREFIX))
        .filter(|channel| !channel.is_empty())
        .map(str::to_string)
}

impl GatewayService {
    pub fn new(state: Arc<GatewayState>) -> Self {
        Self { state }
    }

    #[allow(clippy::result_large_err)]
    fn kube_client(&self) -> Result<kube::Client, Status> {
        self.state
            .kube_client()
            .cloned()
            .ok_or_else(|| Status::unavailable("no kube client configured"))
    }

    async fn authenticate<T>(&self, request: &Request<T>) -> Result<Caller, Status> {
        let class = request
            .extensions()
            .get::<ListenerClass>()
            .copied()
            .ok_or_else(|| {
                Status::permission_denied("missing listener class; middleware must populate it")
            })?;
        let token = extract_bearer_token(request)?;
        let client = self.kube_client()?;
        match class {
            ListenerClass::PersonToken => {
                let subject = review_token_username(&client, token, None).await?;
                Ok(Caller::Person { subject })
            }
            ListenerClass::ChannelToken => {
                let username =
                    review_token_username(&client, token, Some(CHANNEL_RELAY_AUDIENCE)).await?;
                let namespace = self.state.namespace();
                let channel =
                    channel_from_service_account(&username, namespace).ok_or_else(|| {
                        Status::permission_denied(format!(
                            "caller is not a channel ServiceAccount of {namespace}"
                        ))
                    })?;
                Ok(Caller::Channel { channel })
            }
        }
    }

    async fn harness(&self, agent: &str) -> Result<HarnessClient, Status> {
        self.state
            .harness_clients()
            .get(agent)
            .await
            .map_err(|e| Status::unavailable(format!("harness unavailable: {e}")))
    }

    async fn reach(&self, subject: &str, agent: &str) -> Result<(), Status> {
        review_reach(self.kube_client()?, self.state.namespace(), subject, agent).await
    }

    #[allow(clippy::result_large_err)]
    fn reauthorized<T, S>(
        &self,
        inner: S,
        token: TokenCheck,
        subject: &str,
        agent: &str,
        handle: Option<HandleCheck>,
    ) -> Result<BoxedStream<T>, Status>
    where
        T: Send + 'static,
        S: futures::Stream<Item = Result<T, Status>> + Send + 'static,
    {
        let client = self.kube_client()?;
        let namespace = self.state.namespace().to_string();
        let subject = subject.to_string();
        let agent = agent.to_string();
        let handle = handle.map(Arc::new);
        let token = Arc::new(token);
        let inner = Box::pin(inner);
        Ok(Box::pin(futures::stream::unfold(
            Some(inner),
            move |inner| {
                let client = client.clone();
                let namespace = namespace.clone();
                let subject = subject.clone();
                let agent = agent.clone();
                let handle = handle.clone();
                let token = token.clone();
                async move {
                    let mut inner = inner?;
                    let item = inner.next().await?;
                    if let Err(e) =
                        review_token_username(&client, &token.token, token.audience).await
                    {
                        return Some((Err(e), None));
                    }
                    if let Some(h) = handle {
                        if let Err(e) =
                            require_sender(&h.identity, &h.channel, &h.sender, &subject).await
                        {
                            return Some((Err(e), None));
                        }
                    }
                    match review_reach(client, &namespace, &subject, &agent).await {
                        Ok(()) => Some((item, Some(inner))),
                        Err(e) => Some((Err(e), None)),
                    }
                }
            },
        )))
    }

    async fn display_name(&self, subject: &str) -> String {
        self.state
            .identity()
            .read()
            .await
            .display_name(subject)
            .unwrap_or_default()
            .to_string()
    }

    async fn person_subject<T>(&self, request: &Request<T>) -> Result<String, Status> {
        match self.authenticate(request).await? {
            Caller::Person { subject } => Ok(subject),
            Caller::Channel { .. } => Err(Status::permission_denied(
                "person RPCs are not served on the channel listener",
            )),
        }
    }

    async fn authorize_agent<T>(
        &self,
        request: &Request<T>,
        agent: &str,
    ) -> Result<String, Status> {
        require_agent(agent)?;
        let subject = self.person_subject(request).await?;
        self.reach(&subject, agent).await?;
        Ok(subject)
    }

    async fn authorized_harness<T>(
        &self,
        request: &Request<T>,
        agent: &str,
    ) -> Result<(String, HarnessClient), Status> {
        let subject = self.authorize_agent(request, agent).await?;
        Ok((subject, self.harness(agent).await?))
    }

    async fn authorize_receive(
        &self,
        request: &Request<ChannelStreamReceiveRequest>,
    ) -> Result<(ChannelStreamOpener, String), Status> {
        let caller = self.authenticate(request).await?;
        let req = request.get_ref();
        require_agent(&req.agent)?;
        let (opener, subject) = match &caller {
            Caller::Person { subject } => {
                if !req.sender.is_empty() {
                    return Err(Status::invalid_argument(
                        "ChannelStreamReceiveRequest.sender is for the channel path only",
                    ));
                }
                (ChannelStreamOpener::Person, subject.clone())
            }
            Caller::Channel { channel } => {
                if req.sender.is_empty() {
                    return Err(Status::invalid_argument(
                        "ChannelStreamReceiveRequest.sender required",
                    ));
                }
                let subject = resolve_sender(&self.state.identity(), channel, &req.sender).await?;
                (
                    ChannelStreamOpener::Channel {
                        channel: channel.clone(),
                        sender: req.sender.clone(),
                    },
                    subject,
                )
            }
        };
        self.reach(&subject, &req.agent).await?;
        Ok((opener, subject))
    }

    async fn owned_call(&self, call_id: &str, subject: &str) -> Result<String, Status> {
        let (owner, agent) = self.state.dispatched_call(call_id).await.ok_or_else(|| {
            Status::not_found("call_id is not registered (call DispatchTool first)")
        })?;
        if owner != subject {
            return Err(denied_call());
        }
        Ok(agent)
    }
}

fn warn_on_undelivered(delivered: bool) -> bool {
    !delivered
}

#[tonic::async_trait]
impl RelayGateway for GatewayService {
    async fn discover(
        &self,
        _request: Request<DiscoverRequest>,
    ) -> Result<Response<DiscoverResponse>, Status> {
        let (issuer, client_id, ca) = self.state.idp_config();
        Ok(Response::new(DiscoverResponse {
            issuer: issuer.to_string(),
            client_id: client_id.to_string(),
            certificate_authority: ca.to_string(),
        }))
    }

    async fn list_agents(
        &self,
        request: Request<ListAgentsRequest>,
    ) -> Result<Response<ListAgentsResponse>, Status> {
        let subject = self.person_subject(&request).await?;
        let identity = self.state.identity();
        let table = identity.read().await;
        Ok(Response::new(ListAgentsResponse {
            agents: table.agents_for(&subject),
            display_name: table.display_name(&subject).unwrap_or_default().to_string(),
        }))
    }

    async fn get_conversation_history(
        &self,
        request: Request<GetConversationHistoryRequest>,
    ) -> Result<Response<GetConversationHistoryResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (_, mut client) = self.authorized_harness(&request, &agent).await?;
        client
            .as_mut()
            .get_conversation_history(request.into_inner())
            .await
    }

    async fn get_turn_state(
        &self,
        request: Request<GetTurnStateRequest>,
    ) -> Result<Response<TurnStateEvent>, Status> {
        let agent = request.get_ref().agent.clone();
        self.authorize_agent(&request, &agent).await?;
        Ok(Response::new(self.state.turn_state_record(&agent).await))
    }

    async fn cancel_turn(
        &self,
        request: Request<CancelTurnRequest>,
    ) -> Result<Response<CancelTurnResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (_, mut client) = self.authorized_harness(&request, &agent).await?;
        client.as_mut().cancel_turn(request.into_inner()).await
    }

    async fn take_back_message(
        &self,
        request: Request<TakeBackMessageRequest>,
    ) -> Result<Response<TakeBackMessageResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (subject, mut client) = self.authorized_harness(&request, &agent).await?;
        client
            .as_mut()
            .take_back_message(TakeBackMessageRequest {
                agent,
                sender: subject,
            })
            .await
    }

    async fn clear_context(
        &self,
        request: Request<ClearContextRequest>,
    ) -> Result<Response<ClearContextResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (sender, mut client) = self.authorized_harness(&request, &agent).await?;
        let sender_name = self.display_name(&sender).await;
        client
            .as_mut()
            .clear_context(ClearContextRequest {
                agent,
                sender,
                sender_name,
            })
            .await
    }

    async fn compact_context(
        &self,
        request: Request<CompactContextRequest>,
    ) -> Result<Response<CompactContextResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (sender, mut client) = self.authorized_harness(&request, &agent).await?;
        let sender_name = self.display_name(&sender).await;
        client
            .as_mut()
            .compact_context(CompactContextRequest {
                agent,
                sender,
                sender_name,
            })
            .await
    }

    async fn list_sub_agents(
        &self,
        request: Request<ListSubAgentsRequest>,
    ) -> Result<Response<ListSubAgentsResponse>, Status> {
        let (_, mut client) = self
            .authorized_harness(&request, &request.get_ref().agent)
            .await?;
        client.as_mut().list_sub_agents(request.into_inner()).await
    }

    async fn read_sub_agent_log(
        &self,
        request: Request<ReadSubAgentLogRequest>,
    ) -> Result<Response<GetConversationHistoryResponse>, Status> {
        let (_, mut client) = self
            .authorized_harness(&request, &request.get_ref().agent)
            .await?;
        client
            .as_mut()
            .read_sub_agent_log(request.into_inner())
            .await
    }

    async fn message_sub_agent(
        &self,
        request: Request<MessageSubAgentRequest>,
    ) -> Result<Response<MessageSubAgentResponse>, Status> {
        let (sender, mut client) = self
            .authorized_harness(&request, &request.get_ref().agent)
            .await?;
        let req = request.into_inner();
        let sender_name = self.display_name(&sender).await;
        client
            .as_mut()
            .message_sub_agent(MessageSubAgentRequest {
                sender,
                sender_name,
                ..req
            })
            .await
    }

    async fn stop_sub_agent(
        &self,
        request: Request<StopSubAgentRequest>,
    ) -> Result<Response<StopSubAgentResponse>, Status> {
        let (_, mut client) = self
            .authorized_harness(&request, &request.get_ref().agent)
            .await?;
        client.as_mut().stop_sub_agent(request.into_inner()).await
    }

    async fn channel_stream_ingest(
        &self,
        request: Request<ChannelStreamIngestRequest>,
    ) -> Result<Response<ChannelStreamIngestAck>, Status> {
        let caller = self.authenticate(&request).await?;
        let req = request.into_inner();
        if req.channel_stream_id.is_empty() {
            return Err(Status::invalid_argument(
                "ChannelStreamIngestRequest.channel_stream_id required",
            ));
        }
        let (opener, subject, agent) = self
            .state
            .channel_stream_binding(&req.channel_stream_id)
            .await
            .ok_or_else(|| {
                Status::not_found(
                    "ChannelStreamIngestRequest.channel_stream_id is not registered (call ChannelStreamReceive first)",
                )
            })?;
        let opened_by_caller = match (&caller, opener) {
            (
                Caller::Person {
                    subject: caller_subject,
                },
                ChannelStreamOpener::Person,
            ) => *caller_subject == subject,
            (
                Caller::Channel { channel },
                ChannelStreamOpener::Channel {
                    channel: opener,
                    sender,
                },
            ) => {
                if *channel != opener {
                    false
                } else {
                    require_sender(&self.state.identity(), &opener, &sender, &subject).await?;
                    true
                }
            }
            _ => false,
        };
        if !opened_by_caller {
            return Err(Status::permission_denied(
                "caller did not open this channel stream",
            ));
        }
        self.reach(&subject, &agent).await?;

        if !req.supported_methods.is_empty() {
            self.state
                .update_supported_methods(&req.channel_stream_id, req.supported_methods.clone())
                .await;
        }

        match (req.user_message, req.client_response) {
            (Some(_), Some(_)) => Err(Status::invalid_argument(
                "ChannelStreamIngestRequest must carry exactly one of user_message or client_response",
            )),
            (None, None) => Err(Status::invalid_argument(
                "ChannelStreamIngestRequest must carry user_message or client_response",
            )),
            (Some(user_message), None) => {
                let message_id = uuid::Uuid::new_v4().to_string();
                let sender_name = self.display_name(&subject).await;
                self.state
                    .notify_subscriber(
                        &agent,
                        UserMessage {
                            content: user_message.content,
                            sender: subject,
                            reply_channel_stream: Some(req.channel_stream_id.clone()),
                            message_id: message_id.clone(),
                            sender_name,
                        },
                    )
                    .await;
                Ok(Response::new(ChannelStreamIngestAck {
                    channel_stream_id: req.channel_stream_id,
                    message_id,
                }))
            }
            (None, Some(cr)) => {
                let result_set = !cr.result_json.is_empty();
                let error_set = cr.error.is_some();
                if result_set && error_set {
                    return Err(Status::invalid_argument(
                        "ClientResponse must carry exactly one of result_json or error",
                    ));
                }
                if !result_set && !error_set {
                    return Err(Status::invalid_argument(
                        "ClientResponse must carry result_json or error",
                    ));
                }
                let outcome = if error_set {
                    crate::state::ServerRequestOutcome::Error(cr.error.unwrap())
                } else {
                    crate::state::ServerRequestOutcome::Result(cr.result_json)
                };
                if warn_on_undelivered(
                    self.state
                        .deliver_client_response(&agent, &cr.request_id, outcome)
                        .await,
                ) {
                    tracing::warn!(
                        channel_stream_id = %req.channel_stream_id,
                        request_id = %cr.request_id,
                        "channel_stream_ingest: ClientResponse for unknown/expired request_id"
                    );
                }
                Ok(Response::new(ChannelStreamIngestAck {
                    channel_stream_id: req.channel_stream_id,
                    message_id: String::new(),
                }))
            }
        }
    }

    type ChannelStreamReceiveStream = BoxedStream<ChannelStreamOutbound>;

    async fn channel_stream_receive(
        &self,
        request: Request<ChannelStreamReceiveRequest>,
    ) -> Result<Response<Self::ChannelStreamReceiveStream>, Status> {
        let (opener, subject) = self.authorize_receive(&request).await?;
        let token = token_check(&request)?;
        let req = request.into_inner();
        let handle_check = match &opener {
            ChannelStreamOpener::Channel { channel, sender } => Some(HandleCheck {
                identity: self.state.identity(),
                channel: channel.clone(),
                sender: sender.clone(),
            }),
            ChannelStreamOpener::Person => None,
        };

        let (tx, rx) = mpsc::channel(16);
        let channel_stream_id = self
            .state
            .mint_channel_stream(opener, subject.clone(), req.agent.clone(), tx.clone())
            .await;
        tracing::info!(
            channel_stream_id = %channel_stream_id,
            subject = %subject,
            agent = %req.agent,
            channel_hint = ?req.channel_hint,
            "channel_stream_receive: minted channel_stream_id"
        );

        if let Err(e) = tx
            .send(ChannelStreamOutbound {
                command: Some(channel_stream_outbound::Command::Ack(ChannelStreamAck {
                    channel_stream_id: channel_stream_id.clone(),
                })),
            })
            .await
        {
            tracing::warn!(
                ?e,
                "channel_stream_receive: failed to send initial ChannelStreamAck"
            );
        }

        self.state.replay_turn_state(&channel_stream_id).await;
        self.state.spawn_heartbeat(&channel_stream_id).await;

        let guard = ChannelStreamDropGuard {
            state: self.state.clone(),
            channel_stream_id: channel_stream_id.clone(),
        };

        #[allow(clippy::result_large_err)]
        let outbound_stream =
            ReceiverStream::new(rx).map(|msg| -> Result<ChannelStreamOutbound, Status> { Ok(msg) });
        let guarded = GuardedStream {
            inner: self.reauthorized(outbound_stream, token, &subject, &req.agent, handle_check)?,
            _guard: guard,
        };

        Ok(Response::new(Box::pin(guarded)))
    }

    type WatchToolsStream = BoxedStream<ToolListUpdate>;

    async fn watch_tools(
        &self,
        request: Request<WatchToolsRequest>,
    ) -> Result<Response<Self::WatchToolsStream>, Status> {
        let agent = request.get_ref().agent.clone();
        let subject = self.authorize_agent(&request, &agent).await?;
        let token = token_check(&request)?;
        let mut client = self.harness(&agent).await?;
        let upstream = client
            .as_mut()
            .watch_tools(WatchToolsRequest {
                agent: agent.clone(),
            })
            .await?
            .into_inner();
        Ok(Response::new(
            self.reauthorized(upstream, token, &subject, &agent, None)?,
        ))
    }

    async fn dispatch_tool(
        &self,
        request: Request<CallToolRequest>,
    ) -> Result<Response<DispatchToolResponse>, Status> {
        let agent = request.get_ref().agent.clone();
        let (subject, mut client) = self.authorized_harness(&request, &agent).await?;
        let req = CallToolRequest {
            sender: subject.clone(),
            sender_name: self.display_name(&subject).await,
            ..request.into_inner()
        };
        let resp = client.as_mut().dispatch_tool(req).await?;
        let call_id = resp.get_ref().call_id.clone();
        self.state
            .record_dispatched_call(&call_id, &subject, &agent)
            .await;
        Ok(resp)
    }

    type AwaitToolResultStream = BoxedStream<ToolResultFrame>;

    async fn await_tool_result(
        &self,
        request: Request<AwaitToolResultRequest>,
    ) -> Result<Response<Self::AwaitToolResultStream>, Status> {
        let agent = request.get_ref().agent.clone();
        let subject = self.authorize_agent(&request, &agent).await?;
        let token = token_check(&request)?;
        let req = request.into_inner();
        if req.call_id.is_empty() {
            return Err(Status::invalid_argument(
                "AwaitToolResultRequest.call_id required",
            ));
        }
        let call_agent = self.owned_call(&req.call_id, &subject).await?;
        if call_agent != agent {
            return Err(denied_call());
        }
        let mut client = self.harness(&agent).await?;
        let upstream = client.as_mut().await_tool_result(req).await?.into_inner();
        Ok(Response::new(
            self.reauthorized(upstream, token, &subject, &agent, None)?,
        ))
    }

    async fn cancel_tool(
        &self,
        request: Request<CancelToolRequest>,
    ) -> Result<Response<CancelToolResponse>, Status> {
        let subject = self.person_subject(&request).await?;
        let req = request.into_inner();
        if req.call_id.is_empty() {
            return Err(Status::invalid_argument(
                "CancelToolRequest.call_id required",
            ));
        }
        let agent = self.owned_call(&req.call_id, &subject).await?;
        self.reach(&subject, &agent).await?;
        let mut client = self.harness(&agent).await?;
        client.as_mut().cancel_tool(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_from_service_account_extracts_the_channel() {
        assert_eq!(
            channel_from_service_account(
                "system:serviceaccount:tenant-acme:ch-slack",
                "tenant-acme"
            ),
            Some("slack".to_string())
        );
        assert_eq!(
            channel_from_service_account("system:serviceaccount:other-ns:ch-slack", "tenant-acme"),
            None
        );
        assert_eq!(
            channel_from_service_account(
                "system:serviceaccount:tenant-acme:harness",
                "tenant-acme"
            ),
            None
        );
        assert_eq!(
            channel_from_service_account("https://issuer.example#alice", "tenant-acme"),
            None
        );
    }
}
