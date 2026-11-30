use std::collections::HashMap;

use k8s_openapi::api::core::v1::ConfigMap;

pub(crate) const LOCAL_INFERENCE_PORT: u16 = 8080;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelConfig {
    Local {
        format: String,
        model: String,
    },
    Remote {
        format: String,
        model: String,
        base_url: String,
        image: String,
        secret: Option<String>,
    },
}

impl ModelConfig {
    pub(crate) fn format(&self) -> &str {
        match self {
            ModelConfig::Local { format, .. } | ModelConfig::Remote { format, .. } => format,
        }
    }

    pub(crate) fn model(&self) -> &str {
        match self {
            ModelConfig::Local { model, .. } | ModelConfig::Remote { model, .. } => model,
        }
    }

    fn from_data(data: &std::collections::BTreeMap<String, String>) -> Result<Self, String> {
        let field = |k: &str| {
            data.get(k)
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or_else(|| format!("missing {k}"))
        };
        let format = field("format")?;
        let model = field("model")?;
        if data.contains_key("server.image") {
            return Ok(ModelConfig::Local { format, model });
        }
        Ok(ModelConfig::Remote {
            format,
            model,
            base_url: field("baseUrl")?,
            image: field("image")?,
            secret: data.get("secret").filter(|v| !v.is_empty()).cloned(),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModelTable {
    models: HashMap<String, ModelConfig>,
}

impl ModelTable {
    pub(crate) fn merge_configmaps<'a, I>(cms: I) -> (Self, Vec<String>)
    where
        I: IntoIterator<Item = &'a ConfigMap>,
    {
        let (models, errors) =
            shared::configmap_watcher::merge_labelled(cms, ModelConfig::from_data);
        (Self { models }, errors)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&ModelConfig> {
        self.models.get(name)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use k8s_openapi::api::core::v1::ConfigMap;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    use super::*;

    pub(crate) fn model_cm(key: &str, data: &[(&str, &str)]) -> ConfigMap {
        ConfigMap {
            metadata: ObjectMeta {
                name: Some(format!("inf-{key}")),
                labels: Some(BTreeMap::from([
                    ("sycophant.md/type".to_string(), "model".to_string()),
                    ("app.kubernetes.io/name".to_string(), key.to_string()),
                ])),
                ..Default::default()
            },
            data: Some(
                data.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    pub(crate) const REMOTE: &[(&str, &str)] = &[
        ("format", "openai"),
        ("model", "deepseek/deepseek-v4-flash"),
        ("baseUrl", "https://openrouter.ai/api/v1"),
        ("image", "inference-runtime:local"),
        ("secret", "llm-openrouter"),
    ];

    #[test]
    fn a_model_with_a_server_image_is_local_without_a_base_url() {
        let (table, errors) = ModelTable::merge_configmaps(&[model_cm(
            "local",
            &[
                ("format", "openai"),
                ("model", "liquid/lfm2.5-8b-a1b"),
                ("server.image", "llama-server:local"),
                ("server.weights", "ghcr.io/example/weights:1"),
                ("server.weightsPath", "/weights/model.gguf"),
                ("server.slots", "2"),
            ],
        )]);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            table.get("local"),
            Some(&ModelConfig::Local {
                format: "openai".to_string(),
                model: "liquid/lfm2.5-8b-a1b".to_string(),
            })
        );
    }

    #[test]
    fn a_model_without_a_server_image_is_remote_with_its_optional_secret() {
        let unauthenticated: Vec<_> = REMOTE
            .iter()
            .copied()
            .filter(|(k, _)| *k != "secret")
            .collect();
        let (table, errors) = ModelTable::merge_configmaps(&[
            model_cm("deepseek", REMOTE),
            model_cm("open", &unauthenticated),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        let remote = |secret: Option<&str>| ModelConfig::Remote {
            format: "openai".to_string(),
            model: "deepseek/deepseek-v4-flash".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            image: "inference-runtime:local".to_string(),
            secret: secret.map(str::to_string),
        };
        assert_eq!(table.get("deepseek"), Some(&remote(Some("llm-openrouter"))));
        assert_eq!(table.get("open"), Some(&remote(None)));
    }

    #[test]
    fn a_configmap_missing_format_is_skipped_and_named() {
        let unformatted: Vec<_> = REMOTE
            .iter()
            .copied()
            .filter(|(k, _)| *k != "format")
            .collect();
        let (table, errors) = ModelTable::merge_configmaps(&[
            model_cm("deepseek", REMOTE),
            model_cm("broken", &unformatted),
        ]);
        assert!(table.get("deepseek").is_some());
        assert_eq!(table.get("broken"), None);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("inf-broken"), "{errors:?}");
    }
}
