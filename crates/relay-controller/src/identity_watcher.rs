use std::sync::Arc;

use k8s_openapi::api::core::v1::ConfigMap;
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::{Client as KubeClient, Resource};
use tokio::sync::RwLock;

use crate::identity::{apply_delivery, IdentityTable, RowError};

const REPORTING_CONTROLLER: &str = "relay-controller";

const IDENTITY_LABEL: &str = "sycophant.md/type=relay-identity";

pub async fn watch_identities(
    client: KubeClient,
    namespace: &str,
    table: Arc<RwLock<IdentityTable>>,
    ready_tx: tokio::sync::watch::Sender<bool>,
) -> Result<(), String> {
    let events_client = client.clone();
    let events_namespace = namespace.to_string();
    shared::configmap_watcher::watch_configmaps(
        client,
        namespace,
        IDENTITY_LABEL,
        "identity",
        table,
        ready_tx,
        move |current| {
            let cms: Vec<ConfigMap> = current.values().cloned().collect();
            let (parsed, errors) = apply_delivery(&cms);
            let reasons = errors
                .iter()
                .map(|e| format!("{}: {}", e.key, e.reason))
                .collect();
            let client = events_client.clone();
            let namespace = events_namespace.clone();
            tokio::spawn(async move {
                if let Err(e) = publish_row_errors(&client, &namespace, &cms, &errors).await {
                    tracing::warn!(error = %e, "failed to publish identity row Warning Events");
                }
            });
            (parsed, reasons)
        },
    )
    .await
}

pub async fn publish_row_errors(
    client: &KubeClient,
    namespace: &str,
    cms: &[ConfigMap],
    errors: &[RowError],
) -> Result<(), String> {
    if errors.is_empty() {
        return Ok(());
    }

    let recorder = Recorder::new(
        client.clone(),
        Reporter {
            controller: REPORTING_CONTROLLER.into(),
            instance: None,
        },
    );

    for err in errors {
        let regarding = cms
            .iter()
            .find(|cm| cm.metadata.name.as_deref() == Some(err.key.as_str()))
            .or_else(|| cms.first());
        let mut reference = regarding.map(|cm| cm.object_ref(&())).unwrap_or_default();
        if reference.namespace.is_none() {
            reference.namespace = Some(namespace.to_string());
        }
        recorder
            .publish(
                &Event {
                    type_: EventType::Warning,
                    reason: "InvalidIdentityRow".into(),
                    action: format!("ValidateRow:{}", err.key),
                    note: Some(format!(
                        "identity row \"{}\" rejected and treated as absent: {}",
                        err.key, err.reason
                    )),
                    secondary: None,
                },
                &reference,
            )
            .await
            .map_err(|e| format!("publishing Warning Event for row {}: {e}", err.key))?;
    }

    Ok(())
}
