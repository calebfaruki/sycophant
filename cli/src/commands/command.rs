use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cli::Values;
use crate::commands::common::{ok, wait_for};
use crate::commands::instructions;
use crate::commands::sysadmin::{self, Sysadmin, SysadminKube};
use crate::runner::{run_output, run_stdin, run_stdin_bytes};
use crate::scope::Scope;

pub(crate) const SYSTEM_NS: &str = "sycophant-system";
const TENANT_NS_PREFIX: &str = "tenant-";
pub(crate) const COMMAND_WRITER_VERBS: &str = "create,delete";

fn tenant_ns(name: &str) -> String {
    format!("{TENANT_NS_PREFIX}{name}")
}

pub(crate) fn uid10(uid: &str) -> String {
    uid.replace('-', "").chars().take(10).collect()
}

pub(crate) fn tenant_token(ns: &str) -> Result<&str, String> {
    ns.strip_prefix(TENANT_NS_PREFIX)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| format!("tenant namespace must be {TENANT_NS_PREFIX}<name>, got {ns}"))
}

pub(crate) const TARGET_ANNOTATION: &str = "sycophant.md/target";
pub(crate) const OWNER_ANNOTATION: &str = "sycophant.md/owner";
pub(crate) const TENANT_SELECTOR: &str = "app.kubernetes.io/part-of=sycophant-tenant";

fn tenant_hash(owner: &str, name: &str) -> String {
    Sha256::digest(format!("{owner}\n{name}"))
        .iter()
        .take(5)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn annotation<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj["metadata"]["annotations"][key]
        .as_str()
        .unwrap_or_default()
}

fn ns_name(ns: &Value) -> &str {
    ns["metadata"]["name"].as_str().unwrap_or_default()
}

fn existing_tenant_ns(list: &Value, owner: &str, target: &str) -> Result<Option<String>, String> {
    let found: Vec<&str> = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|ns| {
            annotation(ns, OWNER_ANNOTATION) == owner && annotation(ns, TARGET_ANNOTATION) == target
        })
        .map(ns_name)
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [ns] => Ok(Some((*ns).to_string())),
        many => Err(format!(
            "tenant {target} of {owner} has several namespaces: {}",
            many.join(", ")
        )),
    }
}

pub(crate) fn resolve_tenant_ns(list: &Value, owner: &str, target: &str) -> Result<String, String> {
    Ok(existing_tenant_ns(list, owner, target)?
        .unwrap_or_else(|| tenant_ns(&tenant_hash(owner, target))))
}

pub(crate) fn tenant_namespaces() -> Result<Value, String> {
    let out = run_output(
        "kubectl",
        &["get", "namespaces", "-l", TENANT_SELECTOR, "-o", "json"],
    )
    .map_err(|e| format!("cannot list tenant namespaces: {e}"))?;
    serde_json::from_str(&out).map_err(|e| format!("tenant namespace list is not JSON: {e}"))
}

pub(crate) fn find_tenant_ns(tenant: &str, owner: Option<&str>) -> Result<String, String> {
    find_tenant_ns_in(&tenant_namespaces()?, tenant, owner)
}

fn find_tenant_ns_in(list: &Value, tenant: &str, owner: Option<&str>) -> Result<String, String> {
    let items: Vec<&Value> = list["items"].as_array().into_iter().flatten().collect();
    for name in [tenant.to_string(), tenant_ns(tenant)] {
        if items.iter().any(|ns| ns_name(ns) == name) {
            return Ok(name);
        }
    }
    if let Some(owner) = owner {
        if let Some(ns) = existing_tenant_ns(list, owner, tenant)? {
            return Ok(ns);
        }
    }
    let named: Vec<&str> = items
        .iter()
        .filter(|ns| annotation(ns, TARGET_ANNOTATION) == tenant)
        .map(|ns| ns_name(ns))
        .collect();
    match named.as_slice() {
        [ns] => Ok((*ns).to_string()),
        [] => Err(format!("no tenant named {tenant}")),
        many => Err(format!(
            "several tenants are named {tenant} ({}); give its namespace instead",
            many.join(", ")
        )),
    }
}

pub(crate) fn render(template: &str, args: &[&str]) -> Result<String, String> {
    let chart = crate::sync::extract_commands_chart(&Scope::global()?)?;
    let chart = chart.to_string_lossy();
    let show = format!("templates/{template}.yaml");
    let mut argv = vec!["template", "c", &chart, "--show-only", &show];
    argv.extend_from_slice(args);
    run_output("helm", &argv)
}

fn write(kube: &SysadminKube, manifest: &str) -> Result<String, String> {
    let kc = kube.path();
    run_stdin(
        "kubectl",
        &[
            "--kubeconfig",
            &kc,
            "delete",
            "-f",
            "-",
            "--ignore-not-found",
        ],
        manifest,
    )?;
    let uid = run_stdin_bytes(
        "kubectl",
        &[
            "--kubeconfig",
            &kc,
            "create",
            "-f",
            "-",
            "-o",
            "jsonpath={.metadata.uid}",
        ],
        manifest,
    )?;
    Ok(String::from_utf8_lossy(&uid).trim().to_string())
}

pub(crate) fn job_state(status: &Value) -> Result<bool, String> {
    let failed = status["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == "Failed" && c["status"] == "True");
    if failed {
        return Err("Job failed".into());
    }
    Ok(status["succeeded"].as_i64() == Some(1))
}

pub(crate) fn apply(op: &Sysadmin, kind: &str, manifest: &str) -> Result<(), String> {
    let uid = write(&op.kubeconfig()?, manifest)?;
    wait_job(&format!("provision-{kind}-{}", uid10(&uid)), "provision")
}

fn reap(op: &Sysadmin, kind: &str, key: &str, value: &str, tenant: &str) -> Result<(), String> {
    let kube = op.kubeconfig()?;
    let ns = find_tenant_ns(tenant, Some(kube.identity.as_str()))?;
    let manifest = render(
        &format!("{kind}-reap"),
        &[
            "--set-string",
            &format!("{kind}.{key}={value}"),
            "--set-string",
            &format!("{kind}.tenant={}", tenant_token(&ns)?),
        ],
    )?;
    let uid = write(&kube, &manifest)?;
    wait_job(&format!("uninstall-{kind}-{}", uid10(&uid)), "reap")
}

fn wait_job(job: &str, verb: &str) -> Result<(), String> {
    ok(&format!("{verb} command written; waiting on Job {job}"));
    let mut failure = None;
    wait_for(&format!("Job {job} finished"), 600, || {
        let status = run_output(
            "kubectl",
            &[
                "get",
                "job",
                job,
                "-n",
                SYSTEM_NS,
                "-o",
                "jsonpath={.status}",
            ],
        )
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
        match job_state(&status) {
            Ok(done) => done,
            Err(e) => {
                failure = Some(format!("{job}: {e}; the {verb} command was left in place"));
                true
            }
        }
    })?;
    failure.map_or(Ok(()), Err)
}

pub(crate) fn up(kind: &str, values: &Values) -> Result<(), String> {
    let mut args = values.helm_args();

    let (overrides, extra) = match kind {
        "inference" => (push_inference_images(values)?, None),
        "toolset" => push_toolset_image(values)?,
        "instructions" => (Vec::new(), Some(instructions::pack(values)?)),
        _ => (Vec::new(), None),
    };
    for (key, val) in overrides {
        args.push("--set-string".to_string());
        args.push(format!("{key}={val}"));
    }
    if let Some(f) = &extra {
        args.extend(["-f".into(), f.path()]);
    }

    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let manifest = render(&format!("{kind}-provision"), &args)?;
    let op = Sysadmin::login(&Scope::global()?.oidc_dir())?;

    let named = manifest_namespace(&manifest).ok_or_else(|| {
        format!("the rendered {kind} command names no namespace; set {kind}.tenant")
    })?;
    let identity = op.kubeconfig()?.identity;
    let ns = find_tenant_ns(tenant_token(&named)?, Some(identity.as_str()))?;
    let tenant_arg = format!("{kind}.tenant={}", tenant_token(&ns)?);
    args.extend(["--set-string", tenant_arg.as_str()]);
    let manifest = render(&format!("{kind}-provision"), &args)?;

    if kind == "channel" {
        mint_channel_authkey(&ns)?;
    }

    apply(&op, kind, &manifest)
}

fn push_inference_images(values: &Values) -> Result<Vec<(String, String)>, String> {
    let merged = merge_values(values)?;

    let Some(server) = merged
        .get("inference")
        .and_then(|v| v.get("server"))
        .and_then(|v| v.as_mapping())
    else {
        return Ok(Vec::new());
    };

    let mut overrides = Vec::new();
    for field in ["image", "weights"] {
        let local = server
            .get(field)
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("inference.server.{field} not found in values"))?;
        if local.contains('/') || local.contains('@') {
            continue;
        }
        let pinned = crate::commands::registry::push_local_image(local)?;
        overrides.push((format!("inference.server.{field}"), pinned));
    }
    Ok(overrides)
}

type HelmOverrides = (Vec<(String, String)>, Option<sysadmin::TempFile>);

fn push_toolset_image(values: &Values) -> Result<HelmOverrides, String> {
    let merged = merge_values(values)?;

    let toolset = merged
        .get("toolset")
        .and_then(|v| v.as_mapping())
        .ok_or("toolset block not found in values")?;

    let local = toolset
        .get("image")
        .and_then(|v| v.as_str())
        .ok_or("toolset.image not found in values")?;

    if local.contains('/') || local.contains('@') {
        return Ok((Vec::new(), None));
    }

    let pinned = crate::commands::registry::push_local_image(local)?;

    let tools_json = crate::runner::run_output(
        "docker",
        &[
            "inspect",
            "--format",
            "{{ index .Config.Labels \"md.sycophant.tools\" }}",
            local,
        ],
    )
    .unwrap_or_default();

    let overrides = vec![("toolset.image".to_string(), pinned)];
    if tools_json.is_empty() {
        return Ok((overrides, None));
    }

    let tools: std::collections::BTreeMap<String, String> = serde_json::from_str(&tools_json)
        .map_err(|e| format!("parse md.sycophant.tools label: {e}"))?;

    let mut doc = serde_yaml::Mapping::new();
    let mut toolset_map = serde_yaml::Mapping::new();
    let mut tools_map = serde_yaml::Mapping::new();
    for (k, v) in tools {
        tools_map.insert(serde_yaml::Value::String(k), serde_yaml::Value::String(v));
    }
    toolset_map.insert(
        serde_yaml::Value::String("tools".to_string()),
        serde_yaml::Value::Mapping(tools_map),
    );
    doc.insert(
        serde_yaml::Value::String("toolset".to_string()),
        serde_yaml::Value::Mapping(toolset_map),
    );
    let yaml = serde_yaml::to_string(&serde_yaml::Value::Mapping(doc))
        .map_err(|e| format!("serialize tools values: {e}"))?;

    let tmp = sysadmin::TempFile::new("yaml", &yaml)?;
    Ok((overrides, Some(tmp)))
}

fn merge_values(
    values: &Values,
) -> Result<std::collections::BTreeMap<String, serde_yaml::Value>, String> {
    use std::collections::BTreeMap;
    use std::fs;

    let mut merged: BTreeMap<String, serde_yaml::Value> = BTreeMap::new();
    for file in &values.files {
        let text = fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&text).map_err(|e| format!("{file} is not YAML: {e}"))?;
        if let Some(map) = doc.as_mapping() {
            for (k, v) in map {
                if let Some(key) = k.as_str() {
                    merged.insert(key.to_string(), v.clone());
                }
            }
        }
    }
    Ok(merged)
}

pub(crate) fn down(kind: &str, name: &str, tenant: &str) -> Result<(), String> {
    let op = Sysadmin::login(&Scope::global()?.oidc_dir())?;
    reap(&op, kind, "name", name, tenant)
}

pub(crate) fn user_down(subject: &str, tenant: &str) -> Result<(), String> {
    let op = Sysadmin::login(&Scope::global()?.oidc_dir())?;
    reap(&op, "user", "subject", subject, tenant)
}

pub(crate) fn suspend(op: &Sysadmin, ns: &str, keepalive: &str) -> Result<(), String> {
    let name = format!("tenant.hash={}", tenant_token(ns)?);
    let keep = format!("tenant.keepalive={keepalive}");
    let manifest = render(
        "tenant-suspend",
        &["--set-string", &name, "--set-string", &keep],
    )?;
    let kube = op.kubeconfig()?;
    sysadmin::grant_command_writer(ns, COMMAND_WRITER_VERBS, &kube.identity)?;
    write(&kube, &manifest)?;
    ok(&format!("suspend-tenant command written in {ns}"));
    Ok(())
}

fn manifest_namespace(manifest: &str) -> Option<String> {
    let doc: serde_yaml::Value = serde_yaml::from_str(manifest).ok()?;
    doc["metadata"]["namespace"].as_str().map(|s| s.to_string())
}

fn mint_channel_authkey(ns: &str) -> Result<(), String> {
    use crate::runner::run_passthrough;
    run_passthrough("sh", &["-c", &format!(
        "kubectl exec -n {ns} deploy/headscale -- headscale users create channel 2>/dev/null; \
         uid=$(kubectl exec -n {ns} deploy/headscale -- headscale users list -o json | jq -r '.[] | select(.name == \"channel\") | .id'); \
         kubectl exec -n {ns} deploy/headscale -- headscale preauthkeys create -u \"$uid\" -e 8760h \
           | tr -d '\\n' \
           | kubectl create secret generic relay-tsnet-authkey -n {ns} --from-file=authkey=/dev/stdin --dry-run=client -o yaml \
           | kubectl apply -n {ns} -f - >/dev/null"
    )]).map_err(|e| format!("failed to mint channel authkey: {e}"))?;
    ok("channel pre-auth key minted");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tenant_token_strips_prefix() {
        assert_eq!(tenant_token("tenant-acme").unwrap(), "acme");
        assert!(tenant_token("acme").is_err());
        assert!(tenant_token("tenant-").is_err());
    }

    #[test]
    fn uid10_strips_dashes_before_truncating() {
        assert_eq!(uid10("0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"), "0a1b2c3d4e");
    }

    const OP: &str = "https://sycophant-dex.sycophant-system.svc.cluster.local:5556/dex#sysadmin";
    const ALICE: &str = "https://sycophant-dex.sycophant-system.svc.cluster.local:5556/dex#alice";

    fn ns(name: &str, owner: &str, target: &str) -> Value {
        json!({"metadata": {"name": name, "annotations": {
            "sycophant.md/owner": owner, "sycophant.md/target": target}}})
    }

    #[test]
    fn tenant_hash_is_sha256_of_owner_newline_name_first_ten_hex() {
        assert_eq!(tenant_hash(OP, "acme"), "b882bba5a1");
        assert_eq!(tenant_hash(OP, "Default"), "6fbeeed656");
        assert_eq!(tenant_hash(OP, "Hello World"), "c4600f7cd3");
        assert_eq!(tenant_hash(ALICE, "acme"), "10cc12a007");
    }

    #[test]
    fn existing_tenant_is_found_by_owner_and_target_annotations() {
        let list = json!({"items": [
            ns("tenant-1111111111", OP, "acme"),
            ns("tenant-2222222222", ALICE, "acme"),
            ns("tenant-3333333333", OP, "Default"),
        ]});
        assert_eq!(
            existing_tenant_ns(&list, OP, "acme").unwrap(),
            Some("tenant-1111111111".to_string()),
            "the stored hash wins over a recomputed one"
        );
        assert_eq!(
            existing_tenant_ns(&list, ALICE, "acme").unwrap(),
            Some("tenant-2222222222".to_string())
        );
        assert_eq!(
            existing_tenant_ns(&list, OP, "Acme").unwrap(),
            None,
            "target matches exactly"
        );
        assert_eq!(existing_tenant_ns(&list, ALICE, "Default").unwrap(), None);
        let twice = json!({"items": [ns("tenant-1111111111", OP, "acme"), ns("tenant-4444444444", OP, "acme")]});
        assert!(
            existing_tenant_ns(&twice, OP, "acme").is_err(),
            "two namespaces for one tenant is an error"
        );
    }

    #[test]
    fn tenant_namespace_is_the_existing_one_or_the_new_hash() {
        let list = json!({"items": [ns("tenant-1111111111", OP, "acme")]});
        assert_eq!(
            resolve_tenant_ns(&list, OP, "acme").unwrap(),
            "tenant-1111111111"
        );
        assert_eq!(
            resolve_tenant_ns(&list, OP, "Default").unwrap(),
            "tenant-6fbeeed656"
        );
        assert_eq!(
            resolve_tenant_ns(&json!({"items": []}), ALICE, "acme").unwrap(),
            "tenant-10cc12a007"
        );
    }

    #[test]
    fn find_tenant_ns_by_namespace_hash_or_chosen_name() {
        let list = json!({"items": [
            ns("tenant-1111111111", OP, "acme"),
            ns("tenant-2222222222", ALICE, "acme"),
            ns("tenant-3333333333", ALICE, "solo"),
        ]});
        let find = |tenant: &str, owner: Option<&str>| find_tenant_ns_in(&list, tenant, owner);
        assert_eq!(
            find("tenant-1111111111", None).unwrap(),
            "tenant-1111111111"
        );
        assert_eq!(find("2222222222", None).unwrap(), "tenant-2222222222");
        assert_eq!(find("acme", Some(ALICE)).unwrap(), "tenant-2222222222");
        assert_eq!(find("solo", None).unwrap(), "tenant-3333333333");
        assert_eq!(find("solo", Some(OP)).unwrap(), "tenant-3333333333");
        let shared = find("acme", None).unwrap_err();
        assert!(shared.contains("give its namespace"), "{shared}");
        assert!(find("missing", Some(OP))
            .unwrap_err()
            .contains("no tenant named missing"));
    }

    #[test]
    fn job_state_is_done_on_success_err_on_failure_else_pending() {
        assert_eq!(job_state(&json!({"succeeded": 1})), Ok(true));
        assert!(job_state(&json!({
            "failed": 1,
            "conditions": [{"type": "Failed", "status": "True"}],
        }))
        .is_err());
        assert_eq!(job_state(&json!({"active": 1})), Ok(false));
        assert_eq!(
            job_state(&json!({"conditions": [{"type": "Failed", "status": "False"}]})),
            Ok(false)
        );
        assert_eq!(job_state(&json!({})), Ok(false));
    }
}
