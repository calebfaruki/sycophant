use harness_proto::harness_control_client::HarnessControlClient;
use shared::auth::{SaTokenInterceptor, AGENT_PREFIX, RELAY_HARNESS_TOKEN_PATH};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tonic::codegen::InterceptedService;
use tonic::transport::Channel;

type AuthenticatedChannel = InterceptedService<Channel, SaTokenInterceptor>;

#[derive(Clone)]
pub struct HarnessClient {
    inner: HarnessControlClient<AuthenticatedChannel>,
}

impl HarnessClient {
    pub fn into_inner(self) -> HarnessControlClient<AuthenticatedChannel> {
        self.inner
    }

    #[allow(clippy::should_implement_trait)]
    pub fn as_mut(&mut self) -> &mut HarnessControlClient<AuthenticatedChannel> {
        &mut self.inner
    }
}

const DIAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

pub struct HarnessClientPool {
    clients: RwLock<HashMap<String, HarnessClient>>,
    service_template: String,
}

impl HarnessClientPool {
    pub fn new(namespace: &str) -> Arc<Self> {
        Self::from_service_template(format!(
            "http://{}{{agent}}.{namespace}.svc.cluster.local:9091",
            AGENT_PREFIX
        ))
    }

    pub(crate) fn from_service_template(template: String) -> Arc<Self> {
        Arc::new(Self {
            clients: RwLock::new(HashMap::new()),
            service_template: template,
        })
    }

    fn addr_for(&self, agent: &str) -> String {
        self.service_template.replace("{agent}", agent)
    }

    pub async fn get(&self, agent: &str) -> Result<HarnessClient, String> {
        {
            let clients = self.clients.read().await;
            if let Some(c) = clients.get(agent) {
                return Ok(c.clone());
            }
        }
        let addr = self.addr_for(agent);
        let connect = shared::grpc_client::connect_with_keepalive(&addr, "harness");
        let channel = match tokio::time::timeout(DIAL_BUDGET, connect).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(format!(
                    "timed out dialing harness at {addr} within the dial budget"
                ))
            }
        };
        let inner = HarnessControlClient::with_interceptor(
            channel,
            SaTokenInterceptor::new(RELAY_HARNESS_TOKEN_PATH),
        );
        let client = HarnessClient { inner };
        let mut clients = self.clients.write().await;
        if let Some(existing) = clients.get(agent) {
            return Ok(existing.clone());
        }
        clients.insert(agent.to_string(), client.clone());
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr_for_substitutes_agent_into_template() {
        let pool = HarnessClientPool::new("sycophant");
        assert_eq!(
            pool.addr_for("hello-world"),
            "http://ag-hello-world.sycophant.svc.cluster.local:9091"
        );
    }
}
