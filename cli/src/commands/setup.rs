use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::cli::SetupCmd;
use crate::commands::build;
use crate::commands::command::{COMMAND_WRITER_VERBS, SYSTEM_NS};
use crate::commands::common::{ok, step, wait_for, warn};
use crate::commands::sysadmin;
use crate::runner::{run_output, run_passthrough, run_silent, run_stdin};
use crate::scope::Scope;

pub(crate) const CLUSTER: &str = "sycophant";
const NODE: &str = "k3d-sycophant-server-0";
const REGISTRY: &str = "sycophant-registry";
const APISERVER_AUTH_CONFIG: &str = "/etc/rancher/k3s/auth-config.yaml";

const SKIP_BUILD_ENV: &str = "SYCO_SKIP_BUILD";
const K3D_ARGS_ENV: &str = "SYCO_K3D_ARGS";
const AUTH_CONFIG_APPEND_ENV: &str = "SYCO_AUTH_CONFIG_APPEND";
const KYVERNO_VALUES_ENV: &str = "SYCO_KYVERNO_VALUES";
const CLUSTER_VALUES_ENV: &str = "SYCO_CLUSTER_VALUES";
const CILIUM_PRELOAD_ENV: &str = "SYCO_CILIUM_PRELOAD";

fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

fn env_path(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn extra_values(name: &str) -> Vec<String> {
    env_path(name)
        .map(|f| vec!["-f".to_string(), f])
        .unwrap_or_default()
}
const CILIUM_VERSION: &str = "1.19.10";
const KYVERNO_VERSION: &str = "3.9.1";
const GVISOR_CHANNEL: &str = "release/20260914";

const KYVERNO_VALUES: &str = include_str!("../../values/kyverno.yaml");

const CILIUM_VALUES: &str = include_str!("../../values/cilium.yaml");

fn cluster_layer_helm_args(chart: &str, ca: &str, sysadmin_id: Option<&str>) -> Vec<String> {
    [
        "upgrade",
        "--install",
        "sycophant",
        chart,
        "-n",
        SYSTEM_NS,
        "--set-string",
        &format!("idp.issuer={}", sysadmin::ISSUER),
        "--set-string",
        &format!("idp.audience={}", sysadmin::AUDIENCE),
        "--set-file",
        &format!("idp.certificateAuthority={ca}"),
        "--wait",
        "--timeout=5m",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(extra_values(CLUSTER_VALUES_ENV))
    .chain(sysadmin_id.into_iter().flat_map(|id| {
        [
            "--set-string".to_string(),
            format!("selfService.sysadmin={id}"),
        ]
    }))
    .collect()
}

fn self_service_enabled() -> Result<bool, String> {
    let Some(file) = env_path(CLUSTER_VALUES_ENV) else {
        return Ok(false);
    };
    let text = fs::read_to_string(&file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&text).map_err(|e| format!("{file} is not YAML: {e}"))?;
    Ok(doc
        .get("selfService")
        .and_then(|s| s.get("enabled"))
        .and_then(serde_yaml::Value::as_bool)
        == Some(true))
}

const KYVERNO_NS_YAML: &str = "apiVersion: v1
kind: Namespace
metadata:
  name: kyverno
  labels:
    pod-security.kubernetes.io/enforce: restricted
    pod-security.kubernetes.io/enforce-version: latest
    pod-security.kubernetes.io/warn: restricted
    pod-security.kubernetes.io/audit: restricted
";

pub(crate) struct BuildArch {
    pub rust_target: &'static str,
    pub docker_arch: &'static str,
    pub cross_linker: &'static str,
}

pub(crate) fn run(_cmd: SetupCmd) -> Result<(), String> {
    let repo = repo_root();
    let arch = match &repo {
        Some(_) if !env_flag(SKIP_BUILD_ENV) => Some(build_arch(env::consts::ARCH)?),
        _ => None,
    };
    check_prereqs(arch.as_ref())?;
    let scope = Scope::global()?;
    let need_dex = !sysadmin::dex_installed();
    let need_grant = !sysadmin::command_writer_bound(SYSTEM_NS);
    let login = if need_dex {
        Some(prompt_login()?)
    } else if need_grant || self_service_enabled()? {
        Some(sysadmin::credentials(&scope.oidc_dir())?)
    } else {
        None
    };
    crate::sync::extract_assets(&scope)?;
    ok("global config scaffolded");
    ensure_cluster(&scope)?;
    install_gvisor(&scope)?;
    install_cilium()?;
    patch_coredns_registry()?;
    install_kyverno(&scope)?;
    match (&repo, &arch) {
        (Some(repo), Some(arch)) => build::build_and_load(repo, arch)?,
        (Some(_), None) => ok(&format!("images: {SKIP_BUILD_ENV} set — skipping build")),
        _ => ok("images: no repo checkout — skipping build (expecting prebuilt images)"),
    }
    let identity = match login {
        Some((email, password)) => Some(install_sysadmin(&scope, need_dex, email, password)?),
        None => None,
    };
    install_cluster_layer(&scope, identity.as_deref())?;
    install_objectstore(&scope)?;
    create_instructions_bucket()?;
    eprintln!(
        "\n\x1b[1;32m==> Cluster ready.\x1b[0m Next: `sycoadm tenant up -f <tenant values.yaml>`."
    );
    Ok(())
}

fn prompt_login() -> Result<(String, String), String> {
    eprintln!("Dex sysadmin login (the password is kept only as a bcrypt hash in the cluster)");
    let email = sysadmin::prompt("Sysadmin email", sysadmin::EMAIL_ENV, false)?;
    let password = sysadmin::prompt("Sysadmin password", sysadmin::PASSWORD_ENV, true)?;
    if sysadmin::prompt("Confirm password", sysadmin::PASSWORD_ENV, true)? != password {
        return Err("passwords do not match".into());
    }
    Ok((email, password))
}

fn install_sysadmin(
    scope: &Scope,
    install: bool,
    email: String,
    password: String,
) -> Result<String, String> {
    if install {
        if !sysadmin::dex_tls_present() {
            return Err(
                "Dex TLS Secret missing from sycophant-system; run `sycoadm destroy` then `sycoadm setup`"
                    .into(),
            );
        }
        sysadmin::install_dex(&scope.dex_chart_dir(), &email, &password)?;
        sysadmin::save_email(&scope.oidc_dir(), &email)?;
    }
    let kube = sysadmin::Sysadmin::for_setup(&scope.oidc_dir(), email, password)?.kubeconfig()?;
    sysadmin::grant_command_writer(SYSTEM_NS, COMMAND_WRITER_VERBS, &kube.identity)?;
    ok(&format!(
        "{} may write the tenant provision command",
        kube.identity
    ));
    Ok(kube.identity)
}

fn repo_root() -> Option<PathBuf> {
    let top = run_output("git", &["rev-parse", "--show-toplevel"]).ok()?;
    let root = PathBuf::from(top);
    is_repo_checkout(&root).then_some(root)
}

fn is_repo_checkout(root: &Path) -> bool {
    root.join("Cargo.toml").is_file() && root.join("build").join("Dockerfile").is_file()
}

fn build_arch(arch: &str) -> Result<BuildArch, String> {
    match arch {
        "aarch64" => Ok(BuildArch {
            rust_target: "aarch64-unknown-linux-musl",
            docker_arch: "arm64",
            cross_linker: "aarch64-linux-musl-gcc",
        }),
        "x86_64" => Ok(BuildArch {
            rust_target: "x86_64-unknown-linux-musl",
            docker_arch: "amd64",
            cross_linker: "x86_64-linux-musl-gcc",
        }),
        other => Err(format!("unsupported build arch: {other}")),
    }
}

fn check_prereqs(build: Option<&BuildArch>) -> Result<(), String> {
    let mac = cfg!(target_os = "macos");
    let mut fails: Vec<String> = Vec::new();

    require(
        &mut fails,
        "Docker (running)",
        run_silent("docker", &["info"]),
        if mac {
            "open Docker Desktop (or: brew install --cask docker)"
        } else {
            "install Docker Engine and start it: https://docs.docker.com/engine/install/"
        },
    );
    require(
        &mut fails,
        "k3d",
        run_silent("k3d", &["version"]),
        if mac {
            "brew install k3d"
        } else {
            "curl -s https://raw.githubusercontent.com/k3d-io/k3d/main/install.sh | bash"
        },
    );
    require(
        &mut fails,
        "Helm",
        run_silent("helm", &["version"]),
        if mac {
            "brew install helm"
        } else {
            "curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-3 | bash"
        },
    );
    require(
        &mut fails,
        "kubectl",
        run_silent("kubectl", &["version", "--client"]),
        if mac {
            "brew install kubectl"
        } else {
            "https://kubernetes.io/docs/tasks/tools/#kubectl"
        },
    );
    require(
        &mut fails,
        "openssl",
        run_silent("openssl", &["version"]),
        if mac {
            "brew install openssl"
        } else {
            "apt-get install -y openssl"
        },
    );
    require(
        &mut fails,
        "htpasswd",
        run_silent("sh", &["-c", "command -v htpasswd"]),
        if mac {
            "htpasswd ships with macOS; reinstall the command-line tools"
        } else {
            "apt-get install -y apache2-utils"
        },
    );
    require(
        &mut fails,
        "grpcurl",
        run_silent("grpcurl", &["--version"]),
        if mac {
            "brew install grpcurl"
        } else {
            "https://github.com/fullstorydev/grpcurl/releases"
        },
    );

    if let Some(arch) = build {
        let target = arch.rust_target;
        require(
            &mut fails,
            "cargo",
            run_silent("cargo", &["--version"]),
            "https://rustup.rs",
        );
        require(
            &mut fails,
            "protoc",
            run_silent("protoc", &["--version"]),
            if mac {
                "brew install protobuf"
            } else {
                "apt-get install -y protobuf-compiler"
            },
        );
        require(
            &mut fails,
            "cmake",
            run_silent("cmake", &["--version"]),
            if mac {
                "brew install cmake"
            } else {
                "apt-get install -y cmake"
            },
        );
        if mac {
            require(
                &mut fails,
                "Xcode command-line tools",
                run_silent("xcode-select", &["-p"]),
                "xcode-select --install",
            );
        } else {
            require(
                &mut fails,
                "C compiler (cc)",
                run_silent("cc", &["--version"]),
                "apt-get install -y build-essential",
            );
        }
        let has_target = run_output("rustup", &["target", "list", "--installed"])
            .map(|o| o.lines().any(|l| l.trim() == target))
            .unwrap_or(false);
        require(
            &mut fails,
            &format!("rustup target {target}"),
            has_target,
            &format!("rustup target add {target}"),
        );
        let linker_fix = if mac {
            format!("brew install messense/macos-cross-toolchains/{target}")
        } else {
            format!(
                "install a {} cross toolchain providing {}",
                arch.docker_arch, arch.cross_linker
            )
        };
        require(
            &mut fails,
            &format!("cross-linker {}", arch.cross_linker),
            run_silent(arch.cross_linker, &["--version"]),
            &linker_fix,
        );
        require(
            &mut fails,
            &format!("~/.cargo/config.toml linker for {target}"),
            cargo_config_has_target(target),
            &format!(
                "add to ~/.cargo/config.toml:\n        [target.{target}]\n        linker = \"{}\"",
                arch.cross_linker
            ),
        );
        check_vm_disk(&mut fails);
    }

    if fails.is_empty() {
        ok("prerequisites present");
        Ok(())
    } else {
        Err(format!(
            "{} prerequisite(s) missing:\n{}",
            fails.len(),
            fails.join("\n")
        ))
    }
}

fn require(fails: &mut Vec<String>, label: &str, present: bool, fix: &str) {
    if present {
        ok(label);
    } else {
        fails.push(format!("  \u{2717} {label}\n      fix: {fix}"));
    }
}

fn cargo_config_has_target(target: &str) -> bool {
    let dir = env::var("CARGO_HOME")
        .ok()
        .or_else(|| env::var("HOME").ok().map(|h| format!("{h}/.cargo")));
    match dir {
        Some(d) => fs::read_to_string(PathBuf::from(d).join("config.toml"))
            .map(|c| c.contains(&format!("target.{target}")))
            .unwrap_or(false),
        None => false,
    }
}

fn check_vm_disk(fails: &mut Vec<String>) {
    let Ok(out) = run_output("docker", &["run", "--rm", "busybox", "df", "-Pk", "/"]) else {
        return;
    };
    let Some(gb) = parse_df_avail_gb(&out) else {
        return;
    };
    if gb < 8 {
        fails.push(format!(
            "  \u{2717} Docker VM free disk: {gb}GB (< 8GB — kubelet will evict)\n      fix: docker system prune -af"
        ));
    } else if gb < 15 {
        ok(&format!(
            "Docker VM free disk: {gb}GB (low; consider docker system prune -af)"
        ));
    } else {
        ok(&format!("Docker VM free disk: {gb}GB"));
    }
}

fn parse_df_avail_gb(df_output: &str) -> Option<u64> {
    let avail_kb: u64 = df_output
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(avail_kb / 1024 / 1024)
}

fn ensure_cluster(scope: &Scope) -> Result<(), String> {
    step("Ensuring k3d cluster `sycophant`");
    let list = run_output("k3d", &["cluster", "list", "-o", "json"]).unwrap_or_default();
    let oidc = scope.oidc_dir();
    let auth_config = sysadmin::auth_config(&oidc);
    if cluster_exists(&list, CLUSTER) {
        if !auth_config.is_file() {
            return Err(format!(
                "cluster `sycophant` exists but {} is missing, so its apiserver trusts no Dex issuer; run `sycoadm destroy` then `sycoadm setup`",
                auth_config.display()
            ));
        }
        ok("cluster `sycophant` already exists");
        return Ok(());
    }
    let tls_key = sysadmin::generate_trust(
        &oidc,
        &scope.cluster_chart_dir(),
        &extra_values(CLUSTER_VALUES_ENV),
    )?;
    if let Some(extra) = env_path(AUTH_CONFIG_APPEND_ENV) {
        warn(&format!(
            "{AUTH_CONFIG_APPEND_ENV} is set: appending {extra} to the apiserver auth config, \
             so the apiserver trusts every issuer it adds beside Dex"
        ));
        let more =
            fs::read_to_string(&extra).map_err(|e| format!("failed to read {extra}: {e}"))?;
        let mut cfg = fs::read_to_string(&auth_config)
            .map_err(|e| format!("failed to read {}: {e}", auth_config.display()))?;
        cfg.push('\n');
        cfg.push_str(&more);
        fs::write(&auth_config, cfg)
            .map_err(|e| format!("failed to write {}: {e}", auth_config.display()))?;
    }
    let auth_mount = format!("{}:{APISERVER_AUTH_CONFIG}@server:*", auth_config.display());
    let auth_arg =
        format!("--kube-apiserver-arg=authentication-config={APISERVER_AUTH_CONFIG}@server:*");
    let dex_port = format!("127.0.0.1:{0}:{0}@loadbalancer", sysadmin::DEX_NODEPORT);
    let reg_list = run_output("k3d", &["registry", "list", "-o", "json"]).unwrap_or_default();
    let registry_arg = if registry_exists(&reg_list, REGISTRY) {
        ok("reusing existing toolset registry `sycophant-registry`");
        format!("--registry-use={REGISTRY}:5555")
    } else {
        format!("--registry-create={REGISTRY}:0.0.0.0:5555")
    };
    let instructions_dir_path = scope.instructions_dir();
    fs::create_dir_all(&instructions_dir_path)
        .map_err(|e| format!("failed to create {}: {e}", instructions_dir_path.display()))?;
    let k = instructions_dir_path.to_string_lossy();
    let instructions_mount = format!("{k}:{k}@all");
    let extra = env_path(K3D_ARGS_ENV).unwrap_or_default();
    if !extra.is_empty() {
        warn(&format!(
            "{K3D_ARGS_ENV} is set: passing extra `k3d cluster create` arguments, \
             which may change the cluster's mounts, ports, and apiserver flags: {extra}"
        ));
    }
    let mut args: Vec<&str> = vec![
        "cluster",
        "create",
        CLUSTER,
        "--k3s-arg",
        "--flannel-backend=none@server:*",
        "--k3s-arg",
        "--disable-network-policy@server:*",
        "--k3s-arg",
        "--disable=traefik@server:*",
        "--k3s-arg",
        "--disable=servicelb@server:*",
        "--k3s-arg",
        "--disable=metrics-server@server:*",
        "--k3s-arg",
        "--disable=helm-controller@server:*",
        "--k3s-arg",
        "--secrets-encryption@server:*",
        "--k3s-arg",
        &auth_arg,
        "-v",
        &auth_mount,
        "-v",
        &instructions_mount,
        &registry_arg,
        "--port",
        &dex_port,
        "--wait",
    ];
    args.extend(extra.split_whitespace());
    run_passthrough("k3d", &args)?;
    ok("cluster `sycophant` created");
    apply_system_ns(scope)?;
    sysadmin::upload_tls(&oidc, &tls_key)?;
    ok("Dex TLS Secret stored in sycophant-system");
    Ok(())
}

fn patch_coredns_registry() -> Result<(), String> {
    step("Wiring CoreDNS for sycophant-registry");
    let tmpl = format!("{{{{ (index .NetworkSettings.Networks \"k3d-{CLUSTER}\").IPAddress }}}}");
    let ip = run_output("docker", &["inspect", REGISTRY, "--format", &tmpl]).unwrap_or_default();
    if ip.is_empty() {
        warn(&format!(
            "could not resolve the {REGISTRY} IP on the k3d-{CLUSTER} network — skipping CoreDNS wiring; toolset image pulls from {REGISTRY}:5000 will fail"
        ));
        return Ok(());
    }
    let current = run_output(
        "kubectl",
        &[
            "get",
            "cm",
            "coredns",
            "-n",
            "kube-system",
            "-o",
            "jsonpath={.data.NodeHosts}",
        ],
    )
    .unwrap_or_default();
    if current.contains(REGISTRY) {
        ok("CoreDNS already resolves sycophant-registry");
        return Ok(());
    }
    let patch = serde_json::json!({
        "data": { "NodeHosts": format!("{current}\n{ip} {REGISTRY}") }
    })
    .to_string();
    run_passthrough(
        "kubectl",
        &[
            "patch",
            "cm",
            "coredns",
            "-n",
            "kube-system",
            "--type=merge",
            "--patch",
            &patch,
        ],
    )?;
    ok(&format!(
        "CoreDNS NodeHosts maps sycophant-registry -> {ip}"
    ));
    Ok(())
}

fn install_gvisor(scope: &Scope) -> Result<(), String> {
    if run_silent(
        "docker",
        &["exec", NODE, "test", "-x", "/usr/local/bin/runsc"],
    ) && run_silent("kubectl", &["get", "runtimeclass", "gvisor"])
    {
        ok("gVisor node runtime already installed");
        return Ok(());
    }
    step("Installing gVisor node runtime (before Cilium)");
    let arch = gvisor_arch(std::env::consts::ARCH)?;
    let url = format!("https://storage.googleapis.com/gvisor/releases/{GVISOR_CHANNEL}/{arch}");
    let tmp = std::env::temp_dir().join("syco-gvisor");
    fs::create_dir_all(&tmp).map_err(|e| format!("failed to create {}: {e}", tmp.display()))?;
    let t = tmp.to_string_lossy().into_owned();

    for f in ["gvisor.tar.bz2", "gvisor.tar.bz2.sha512"] {
        run_passthrough(
            "curl",
            &[
                "-sSfL",
                "--retry",
                "5",
                "--retry-delay",
                "2",
                "--retry-all-errors",
                "--connect-timeout",
                "10",
                "-o",
                &format!("{t}/{f}"),
                &format!("{url}/{f}"),
            ],
        )?;
    }
    run_passthrough(
        "sh",
        &[
            "-c",
            &format!(
                "cd {t} && sha512sum -c gvisor.tar.bz2.sha512 && mkdir -p gvisor-extract && tar -xjf gvisor.tar.bz2 -C gvisor-extract"
            ),
        ],
    )?;
    run_passthrough(
        "chmod",
        &[
            "+x",
            &format!("{t}/gvisor-extract/runsc"),
            &format!("{t}/gvisor-extract/containerd-shim-runsc-v1"),
        ],
    )?;
    run_passthrough("docker", &["exec", NODE, "mkdir", "-p", "/usr/local/bin"])?;
    run_passthrough(
        "docker",
        &[
            "cp",
            &format!("{t}/gvisor-extract/runsc"),
            &format!("{NODE}:/usr/local/bin/runsc"),
        ],
    )?;
    run_passthrough(
        "docker",
        &[
            "cp",
            &format!("{t}/gvisor-extract/containerd-shim-runsc-v1"),
            &format!("{NODE}:/usr/local/bin/containerd-shim-runsc-v1"),
        ],
    )?;
    run_passthrough(
        "docker",
        &[
            "cp",
            &format!("{t}/gvisor-extract/gvisor-bin"),
            &format!("{NODE}:/usr/local/bin/gvisor-bin"),
        ],
    )?;
    let _ = fs::remove_dir_all(&tmp);

    let tmpl = "{{ template \"base\" . }}\n\n[plugins.\"io.containerd.cri.v1.runtime\".containerd.runtimes.runsc]\n  runtime_type = \"io.containerd.runsc.v1\"\n";
    run_stdin(
        "docker",
        &[
            "exec",
            "-i",
            NODE,
            "sh",
            "-c",
            "cat > /var/lib/rancher/k3s/agent/etc/containerd/config-v3.toml.tmpl",
        ],
        tmpl,
    )?;
    run_passthrough(
        "docker",
        &["exec", NODE, "sh", "-c", "kill -HUP $(pidof k3s)"],
    )?;
    wait_healthz()?;

    let gvisor_chart = scope.gvisor_chart_dir().to_string_lossy().into_owned();
    run_passthrough(
        "helm",
        &[
            "upgrade",
            "--install",
            "sycophant-gvisor",
            &gvisor_chart,
            "--wait",
        ],
    )?;
    ok("gVisor + RuntimeClass installed");
    Ok(())
}

fn wait_healthz() -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if run_output("kubectl", &["get", "--raw", "/healthz"])
            .map(|out| out.trim() == "ok")
            .unwrap_or(false)
        {
            return Ok(());
        }
        sleep(Duration::from_secs(2));
    }
    Err("kube-apiserver did not return /healthz=ok within 120s after the gVisor HUP".into())
}

fn install_cilium() -> Result<(), String> {
    step("Installing Cilium");
    let tmpl = format!("{{{{ (index .NetworkSettings.Networks \"k3d-{CLUSTER}\").IPAddress }}}}");
    let api_host = run_output("docker", &["inspect", NODE, "-f", &tmpl])?;
    let _ = run_silent(
        "helm",
        &["repo", "add", "cilium", "https://helm.cilium.io/"],
    );
    run_passthrough("helm", &["repo", "update"])?;

    let values_path = std::env::temp_dir().join("syco-cilium-values.yaml");
    fs::write(&values_path, CILIUM_VALUES)
        .map_err(|e| format!("failed to write cilium values: {e}"))?;
    let values_str = values_path.to_string_lossy().into_owned();
    if env_flag(CILIUM_PRELOAD_ENV) {
        preload_cilium()?;
    }
    run_passthrough(
        "helm",
        &[
            "upgrade",
            "--install",
            "cilium",
            "cilium/cilium",
            "--version",
            CILIUM_VERSION,
            "--namespace",
            "kube-system",
            "-f",
            &values_str,
            "--set",
            &format!("k8sServiceHost={api_host}"),
            "--set",
            "k8sServicePort=6443",
            "--wait",
            "--timeout=5m",
        ],
    )?;
    ok("Cilium ready");
    Ok(())
}

fn preload_cilium() -> Result<(), String> {
    let image = format!("quay.io/cilium/cilium:v{CILIUM_VERSION}");
    run_output("docker", &["pull", "-q", &image])?;
    let tar = sysadmin::TempFile::new("tar", "")?;
    let t = tar.path();
    run_output("docker", &["image", "save", "-o", &t, &image])?;
    run_output("k3d", &["image", "import", &t, "--cluster", CLUSTER])?;
    ok("Cilium agent image preloaded");
    Ok(())
}

fn install_kyverno(scope: &Scope) -> Result<(), String> {
    step("Installing Kyverno (CRDs, then engine)");
    run_stdin("kubectl", &["apply", "-f", "-"], KYVERNO_NS_YAML)?;
    let _ = run_silent(
        "helm",
        &[
            "repo",
            "add",
            "kyverno",
            "https://kyverno.github.io/kyverno/",
        ],
    );
    run_passthrough("helm", &["repo", "update"])?;

    let crds_chart = scope
        .kyverno_crds_chart_dir()
        .to_string_lossy()
        .into_owned();
    run_passthrough(
        "helm",
        &[
            "upgrade",
            "--install",
            "kyverno-crds",
            &crds_chart,
            "--wait",
            "--timeout=2m",
        ],
    )?;

    let values_path = std::env::temp_dir().join("syco-kyverno-values.yaml");
    fs::write(&values_path, KYVERNO_VALUES)
        .map_err(|e| format!("failed to write kyverno values: {e}"))?;
    let values_str = values_path.to_string_lossy().into_owned();
    let mut args = vec![
        "upgrade".to_string(),
        "--install".into(),
        "kyverno".into(),
        "kyverno/kyverno".into(),
        "--version".into(),
        KYVERNO_VERSION.into(),
        "-n".into(),
        "kyverno".into(),
        "-f".into(),
        values_str,
        "--wait".into(),
        "--timeout=5m".into(),
    ];
    args.extend(extra_values(KYVERNO_VALUES_ENV));
    run_passthrough("helm", &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    ok("Kyverno installed");
    Ok(())
}

fn apply_system_ns(scope: &Scope) -> Result<(), String> {
    let ns_manifest = scope.cluster_chart_dir().join("system-ns.yaml");
    run_passthrough(
        "kubectl",
        &["apply", "-f", ns_manifest.to_string_lossy().as_ref()],
    )
}

fn install_cluster_layer(scope: &Scope, sysadmin_id: Option<&str>) -> Result<(), String> {
    step("Installing sycophant cluster layer");
    apply_system_ns(scope)?;
    let chart = scope.cluster_chart_dir().to_string_lossy().into_owned();
    let ca = sysadmin::ca_cert(&scope.oidc_dir())
        .to_string_lossy()
        .into_owned();
    let args = cluster_layer_helm_args(&chart, &ca, sysadmin_id);
    run_passthrough("helm", &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    ok("sycophant cluster layer installed");
    Ok(())
}

fn install_objectstore(scope: &Scope) -> Result<(), String> {
    step("Installing object store");
    let chart = scope
        .chart_dir("sycophant-objectstore")
        .to_string_lossy()
        .into_owned();
    run_passthrough(
        "helm",
        &[
            "upgrade",
            "--install",
            "sycophant-objectstore",
            &chart,
            "-n",
            SYSTEM_NS,
            "--wait",
            "--timeout=5m",
        ],
    )?;
    ok("object store installed");
    Ok(())
}

const BUCKET: &str = "sycophant-instructions";

fn create_instructions_bucket() -> Result<(), String> {
    let mut last = String::new();
    wait_for(&format!("bucket {BUCKET}"), 60, || {
        let url = format!("http://localhost:8888/buckets/{BUCKET}/");
        last = run_output(
            "kubectl",
            &[
                "exec",
                "-n",
                SYSTEM_NS,
                "deploy/seaweedfs",
                "--",
                "curl",
                "-sS",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "-X",
                "POST",
                &url,
            ],
        )
        .unwrap_or_else(|e| e);
        last == "201" || last == "409"
    })
    .map_err(|e| format!("{e}; last answer: {last}"))
}

fn json_list_has_name(list_json: &str, name: &str) -> bool {
    serde_yaml::from_str::<serde_yaml::Value>(list_json)
        .ok()
        .and_then(|v| v.as_sequence().cloned())
        .map(|seq| {
            seq.iter()
                .any(|c| c.get("name").and_then(|n| n.as_str()) == Some(name))
        })
        .unwrap_or(false)
}

pub(crate) fn cluster_exists(list_json: &str, name: &str) -> bool {
    json_list_has_name(list_json, name)
}

fn registry_exists(list_json: &str, name: &str) -> bool {
    json_list_has_name(list_json, name)
}

fn gvisor_arch(arch: &str) -> Result<&'static str, String> {
    match arch {
        "aarch64" => Ok("aarch64"),
        "x86_64" => Ok("x86_64"),
        other => Err(format!("unsupported arch for gVisor: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_exists_only_finds_the_named_cluster_in_valid_json() {
        let cases = [
            (r#"[{"name":"other"},{"name":"sycophant"}]"#, true),
            (r#"[{"name":"other"},{"name":"dev"}]"#, false),
            ("[]", false),
            ("not json", false),
        ];
        for (json, want) in cases {
            assert_eq!(cluster_exists(json, "sycophant"), want, "{json}");
        }
    }

    #[test]
    fn registry_exists_detects_named_registry() {
        let json = r#"[{"name":"sycophant-registry","role":"registry"}]"#;
        assert!(registry_exists(json, "sycophant-registry"));
        assert!(!registry_exists(json, "other"));
        assert!(!registry_exists("[]", "sycophant-registry"));
    }

    #[test]
    fn gvisor_arch_rejects_unknown() {
        assert!(gvisor_arch("riscv64").is_err());
    }

    #[test]
    fn cluster_layer_trusts_dex() {
        let args = cluster_layer_helm_args("/c", "/oidc/ca.crt", None);
        let pairs: Vec<_> = args
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        assert!(pairs.contains(&("--set-string", "idp.issuer=https://127.0.0.1:30443/dex")));
        assert!(pairs.contains(&("--set-string", "idp.audience=sycophant-cluster")));
        assert!(pairs.contains(&("--set-file", "idp.certificateAuthority=/oidc/ca.crt")));
    }

    #[test]
    fn system_ns_manifest_carries_psa_restricted() {
        let manifest = include_str!("../../../charts/sycophant-cluster/system-ns.yaml");
        assert!(manifest.contains("name: sycophant-system"));
        assert!(manifest.contains("pod-security.kubernetes.io/enforce: restricted"));
        assert!(KYVERNO_NS_YAML.contains("pod-security.kubernetes.io/enforce: restricted"));
    }

    #[test]
    fn build_arch_rejects_unknown() {
        assert!(build_arch("riscv64").is_err());
    }

    #[test]
    fn is_repo_checkout_requires_both_markers() {
        let dir = std::env::temp_dir().join(format!("syco-repo-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("build")).unwrap();
        assert!(!is_repo_checkout(&dir));
        fs::write(dir.join("Cargo.toml"), "[workspace]").unwrap();
        assert!(!is_repo_checkout(&dir));
        fs::write(dir.join("build").join("Dockerfile"), "FROM scratch").unwrap();
        assert!(is_repo_checkout(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_df_avail_gb_reads_fourth_column_or_none_without_data() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted\n\
                  overlay 62725276 31000000 20971520 60% /";
        assert_eq!(parse_df_avail_gb(df), Some(20));
        assert_eq!(parse_df_avail_gb("Filesystem only header"), None);
    }
}
