use k8s_openapi::api::core::v1::{
    ProjectedVolumeSource, ServiceAccountTokenProjection, Volume, VolumeMount, VolumeProjection,
};

pub fn sa_token_volume(volume_name: &str, audience: &str) -> (Volume, VolumeMount) {
    let volume = Volume {
        name: volume_name.to_string(),
        projected: Some(ProjectedVolumeSource {
            default_mode: None,
            sources: Some(vec![VolumeProjection {
                service_account_token: Some(ServiceAccountTokenProjection {
                    path: "token".to_string(),
                    audience: Some(audience.to_string()),
                    expiration_seconds: Some(3600),
                }),
                ..Default::default()
            }]),
        }),
        ..Default::default()
    };
    let mount = VolumeMount {
        name: volume_name.to_string(),
        mount_path: "/var/run/secrets/kubernetes.io/serviceaccount".to_string(),
        read_only: Some(true),
        ..Default::default()
    };
    (volume, mount)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_projection(volume: &Volume) -> &ServiceAccountTokenProjection {
        volume
            .projected
            .as_ref()
            .expect("projected source")
            .sources
            .as_ref()
            .expect("sources")
            .first()
            .expect("one projection")
            .service_account_token
            .as_ref()
            .expect("sa-token projection")
    }

    #[test]
    fn sa_token_volume_projects_audience_and_expiry_read_only_at_kubelet_path() {
        let (volume, mount) = sa_token_volume("relay-sa-token", "relay.internal");
        let projection = token_projection(&volume);
        assert_eq!(projection.audience.as_deref(), Some("relay.internal"));
        assert_eq!(projection.expiration_seconds, Some(3600));
        assert_eq!(mount.name, "relay-sa-token");
        assert_eq!(mount.name, volume.name);
        assert_eq!(
            mount.mount_path,
            "/var/run/secrets/kubernetes.io/serviceaccount"
        );
        assert_eq!(mount.read_only, Some(true));
    }
}
