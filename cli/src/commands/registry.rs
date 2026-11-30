use crate::commands::common::{ok, step};
use crate::runner::{run_output, run_passthrough};

const REGISTRY_HOST: &str = "localhost:5555";

const REGISTRY_CLUSTER: &str = "sycophant-registry:5000";

pub(crate) fn push_local_image(image: &str) -> Result<String, String> {
    let (name, tag) = match image.split_once(':') {
        Some((n, t)) => (n, t),
        None => (image, "latest"),
    };
    let name = name.rsplit('/').next().unwrap_or(name);

    let host_ref = format!("{REGISTRY_HOST}/{name}:{tag}");
    let cluster_ref = format!("{REGISTRY_CLUSTER}/{name}:{tag}");

    let local_digest = run_output(
        "docker",
        &["inspect", "--format", "{{index .RepoDigests 0}}", image],
    )
    .unwrap_or_default();
    let local_digest = local_digest.split('@').nth(1).unwrap_or("").to_string();

    if !local_digest.is_empty() {
        let existing = run_output(
            "docker",
            &[
                "manifest",
                "inspect",
                &format!("{host_ref}@sha256:{local_digest}"),
            ],
        );
        if existing.is_ok() {
            ok(&format!("{cluster_ref} already in registry"));
            return Ok(format!("{cluster_ref}@sha256:{local_digest}"));
        }
    }

    step(&format!("Pushing {image} to {REGISTRY_HOST}"));
    run_passthrough("docker", &["tag", image, &host_ref])?;
    run_passthrough("docker", &["push", &host_ref])?;

    let digest = run_output(
        "docker",
        &["inspect", "--format", "{{index .RepoDigests 0}}", &host_ref],
    )?;
    let pinned = digest.replace(REGISTRY_HOST, REGISTRY_CLUSTER);
    ok(&format!("pushed {cluster_ref}"));
    Ok(pinned)
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_name_tag() {
        let (name, tag) = match "llama-server:local".split_once(':') {
            Some((n, t)) => (n, t),
            None => ("llama-server:local", "latest"),
        };
        assert_eq!(name, "llama-server");
        assert_eq!(tag, "local");
    }
}
