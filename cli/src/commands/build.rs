use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::commands::common::{ok, step};
use crate::commands::setup::{BuildArch, CLUSTER};
use crate::runner::{run_passthrough, run_passthrough_in};

const REGISTRY_PUSH: &str = "localhost:5555";

const TOOLSET_BASE_TAG: &str = "toolset-base:local";

const CONTROLLER_BINS: [&str; 2] = ["relay-controller", "inference-runtime"];

const IMPORT_IMAGES: [&str; 6] = [
    "inference-runtime:local",
    "sycophant-harness:local",
    "relay-controller:local",
    "sycophant-kubectl:local",
    "sycophant-provisioner:local",
    "sycophant-caddy:local",
];

const TOOLSET_IMAGES: [&str; 2] = ["toolset", "toolset-hello-world"];

fn toolset_context(image: &str) -> &'static str {
    match image {
        "toolset" => "images/toolset",
        "toolset-hello-world" => "examples/sycoadm/toolsets/hello-world",
        _ => unreachable!("unknown toolset image"),
    }
}

pub(crate) fn build_and_load(repo: &Path, arch: &BuildArch) -> Result<(), String> {
    step("Building images");
    let triple = arch.rust_target;
    let darch = arch.docker_arch;

    run_passthrough_in(
        repo,
        "cargo",
        &[
            "build",
            "--release",
            "--target",
            triple,
            "-p",
            "inference-runtime",
            "-p",
            "toolset-runtime",
            "-p",
            "harness",
            "-p",
            "relay-controller",
        ],
    )?;

    let archarg = format!("TARGETARCH={darch}");
    let staged = stage(
        repo,
        triple,
        "toolset-runtime",
        &format!("images/toolset-base/toolset-runtime-linux-musl-{darch}"),
    )?;
    docker_build(
        repo,
        &[
            "--build-arg",
            &archarg,
            "-f",
            "images/toolset-base/Dockerfile",
            "images/toolset-base",
            "-t",
            TOOLSET_BASE_TAG,
        ],
    )?;
    let _ = fs::remove_file(&staged);

    for bin in CONTROLLER_BINS {
        let staged = stage(repo, triple, bin, &format!("{bin}-linux-musl-{darch}"))?;
        let binarg = format!("BINARY={bin}");
        let tag = format!("{bin}:local");
        docker_build(
            repo,
            &[
                "-f",
                "build/Dockerfile",
                "--build-arg",
                &binarg,
                "--build-arg",
                &archarg,
                "-t",
                &tag,
                ".",
            ],
        )?;
        let _ = fs::remove_file(&staged);
    }

    let staged = stage(
        repo,
        triple,
        "harness",
        &format!("harness-linux-musl-{darch}"),
    )?;
    docker_build(
        repo,
        &[
            "-f",
            "build/harness.Dockerfile",
            "--build-arg",
            &archarg,
            "-t",
            "sycophant-harness:local",
            ".",
        ],
    )?;
    let _ = fs::remove_file(&staged);

    for img in TOOLSET_IMAGES {
        let ctx = toolset_context(img);
        let basearg = format!("BASE_IMAGE={TOOLSET_BASE_TAG}");
        let tag = format!("{img}:local");
        let dockerfile = format!("{ctx}/Dockerfile");
        let label = format!("md.sycophant.tools={}", tools_label(&repo.join(ctx))?);
        docker_build(
            repo,
            &[
                "--build-arg",
                &basearg,
                "--label",
                &label,
                "-f",
                &dockerfile,
                ctx,
                "-t",
                &tag,
            ],
        )?;
    }

    docker_build(
        repo,
        &[
            "--build-arg",
            &archarg,
            "images/kubectl/",
            "-t",
            "sycophant-kubectl:local",
        ],
    )?;

    docker_build(
        repo,
        &[
            "--build-arg",
            &archarg,
            "images/caddy/",
            "-t",
            "sycophant-caddy:local",
        ],
    )?;

    docker_build(
        repo,
        &[
            "--build-arg",
            &archarg,
            "-f",
            "images/provisioner/Dockerfile",
            ".",
            "-t",
            "sycophant-provisioner:local",
        ],
    )?;

    step("Loading images into k3d + registry");
    for img in IMPORT_IMAGES {
        run_passthrough("k3d", &["image", "import", img, "--cluster", CLUSTER])?;
    }
    for img in TOOLSET_IMAGES {
        let local = format!("{img}:local");
        let remote = format!("{REGISTRY_PUSH}/{img}:latest");
        run_passthrough("docker", &["tag", &local, &remote])?;
        run_passthrough("docker", &["push", &remote])?;
    }
    ok("images built + loaded");
    Ok(())
}

fn tools_label(ctx: &Path) -> Result<String, String> {
    let path = ctx.join("tools.yaml");
    let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let parsed: BTreeMap<String, serde_yaml::Value> =
        serde_yaml::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let flat = parsed
        .into_iter()
        .map(|(k, v)| match v {
            serde_yaml::Value::String(s) => Ok((k, s)),
            _ => Err(format!("{}: {k} is not a string", path.display())),
        })
        .collect::<Result<BTreeMap<String, String>, String>>()?;
    serde_json::to_string(&flat).map_err(|e| e.to_string())
}

fn stage(repo: &Path, triple: &str, src_bin: &str, dst_rel: &str) -> Result<PathBuf, String> {
    let src = repo
        .join("target")
        .join(triple)
        .join("release")
        .join(src_bin);
    let dst = repo.join(dst_rel);
    fs::copy(&src, &dst).map_err(|e| format!("stage {src_bin}: {e}"))?;
    Ok(dst)
}

fn docker_build(repo: &Path, args: &[&str]) -> Result<(), String> {
    let mut full = vec!["build", "-q"];
    full.extend_from_slice(args);
    run_passthrough_in(repo, "docker", &full)
}
