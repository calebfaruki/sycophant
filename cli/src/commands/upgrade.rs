use crate::cli::UpgradeCmd;
use crate::commands::command;
use crate::commands::common::{ok, step, warn};
use crate::commands::sysadmin::Sysadmin;
use crate::commands::up;
use crate::runner::{run_output, run_passthrough, run_silent};
use crate::scope::Scope;

const KYVERNO_POLICIES: &[(&str, &str)] = &[
    (
        "validatingpolicies.policies.kyverno.io",
        "cluster-capability-job-gate",
    ),
    (
        "validatingpolicies.policies.kyverno.io",
        "cluster-protect-security",
    ),
    (
        "mutatingpolicies.policies.kyverno.io",
        "cluster-capability-job-gate-envelope",
    ),
    (
        "mutatingpolicies.policies.kyverno.io",
        "cluster-runtime-class",
    ),
    ("mutatingpolicies.policies.kyverno.io", "suspend-tenant"),
    ("mutatingpolicies.policies.kyverno.io", "reap-tenant-ttl"),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-tenant-base",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-tenant-stack",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-tenant-grant",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "tenant-rolebinding-generator",
    ),
    ("generatingpolicies.policies.kyverno.io", "provision-agent"),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-agent-grant",
    ),
    ("generatingpolicies.policies.kyverno.io", "uninstall-agent"),
    ("generatingpolicies.policies.kyverno.io", "provision-user"),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-user-grant",
    ),
    ("generatingpolicies.policies.kyverno.io", "uninstall-user"),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-toolset",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-toolset-grant",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "uninstall-toolset",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-inference",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-inference-grant",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "uninstall-inference",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-channel",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-channel-grant",
    ),
    (
        "generatingpolicies.policies.kyverno.io",
        "uninstall-channel",
    ),
];

const SELF_SERVICE_POLICIES: &[(&str, &str)] = &[
    (
        "generatingpolicies.policies.kyverno.io",
        "provision-tenant-owner",
    ),
    (
        "validatingpolicies.policies.kyverno.io",
        "tenant-command-entitlement",
    ),
];

fn kyverno_policies(self_service: bool) -> Vec<(&'static str, &'static str)> {
    let extra: &[(&str, &str)] = if self_service {
        SELF_SERVICE_POLICIES
    } else {
        &[]
    };
    KYVERNO_POLICIES.iter().chain(extra).copied().collect()
}

fn self_service_enabled(values: &str) -> Result<bool, String> {
    let v: serde_json::Value = serde_json::from_str(values)
        .map_err(|e| format!("cluster release values are not JSON: {e}"))?;
    Ok(v["selfService"]["enabled"].as_bool().unwrap_or(false))
}

pub(crate) fn run(cmd: UpgradeCmd) -> Result<(), String> {
    let scope = Scope::global()?;

    step("Cluster upgrade safety checks");
    let mut cluster_fails = Vec::new();
    require(
        &mut cluster_fails,
        "cluster helm release `sycophant`",
        run_silent("helm", &["status", "sycophant", "-n", "sycophant-system"]),
        "no cluster release \u{2014} run `sycoadm setup`",
    );
    let self_service = run_output(
        "helm",
        &[
            "get",
            "values",
            "sycophant",
            "-n",
            "sycophant-system",
            "--all",
            "-o",
            "json",
        ],
    )
    .and_then(|v| self_service_enabled(&v));
    require(
        &mut cluster_fails,
        "cluster release values readable",
        self_service.is_ok(),
        &format!(
            "cannot read the cluster release values: {}",
            self_service.as_ref().err().map_or("", String::as_str)
        ),
    );
    require(
        &mut cluster_fails,
        "Kyverno policies ready",
        kyverno_policies(matches!(self_service, Ok(true)))
            .iter()
            .all(|(resource, name)| policy_ready(resource, name)),
        "Kyverno policies not Ready \u{2014} check `kubectl get vpol,mpol,gpol`",
    );
    if let Some(cluster_ver) = cluster_app_version() {
        let cli_ver = env!("CARGO_PKG_VERSION");
        require(
            &mut cluster_fails,
            "sycoadm not older than the cluster",
            version_gte(cli_ver, &cluster_ver),
            &format!(
                "cluster is v{cluster_ver} but this sycoadm is v{cli_ver} \u{2014} `sycoadm upgrade` \
                 would downgrade the platform; update sycoadm instead"
            ),
        );
    }

    step("Tenant re-provision checks");
    let (plans, skipped, suspended) =
        reprovision_plan(&kubectl_tenant_namespaces()?, tenant_capacity);
    for ns in &suspended {
        warn(&format!("tenant `{ns}` is suspended; skipped"));
    }
    for (ns, capacity) in &plans {
        ok(&format!(
            "tenant `{ns}` re-provisions at capacity {capacity}"
        ));
    }
    for (ns, _) in &skipped {
        warn(&format!("tenant `{ns}` cannot be re-provisioned"));
    }

    if let Some(msg) = summarize_failures(&cluster_fails, &[]) {
        return Err(msg);
    }
    skipped_result(&skipped)?;
    if cmd.check {
        ok(&format!(
            "cluster checks passed; {} tenant(s) re-provisionable",
            plans.len()
        ));
        return Ok(());
    }

    crate::sync::extract_assets(&scope)?;
    step("Upgrading cluster");
    let dir = scope.cluster_chart_dir();
    let cluster_chart = dir.to_string_lossy().into_owned();
    run_passthrough(
        "helm",
        &[
            "upgrade",
            "--install",
            "sycophant",
            &cluster_chart,
            "-n",
            "sycophant-system",
            "--reuse-values",
            "--wait",
            "--timeout=5m",
        ],
    )?;
    ok("cluster upgraded");

    if !plans.is_empty() {
        let op = Sysadmin::login(&scope.oidc_dir())?;
        for (ns, capacity) in &plans {
            step(&format!("Re-provisioning tenant `{ns}`"));
            let tenant = Scope::for_tenant(ns)?;
            let manifest = up::tenant_manifest(&tenant, capacity)?;
            up::provision(&tenant, &op, &manifest, capacity)?;
            ok(&format!("tenant `{ns}` re-provisioned"));
        }
    }
    Ok(())
}

fn skipped_result(skipped: &[Skip]) -> Result<(), String> {
    if skipped.is_empty() {
        return Ok(());
    }
    let sections: Vec<String> = skipped
        .iter()
        .map(|(ns, why)| format!("tenant `{ns}`:\n{}", why.join("\n")))
        .collect();
    Err(format!(
        "{} tenant(s) cannot be re-provisioned; nothing applied:\n{}",
        skipped.len(),
        sections.join("\n")
    ))
}

fn tenant_capacity(ns: &str) -> Option<String> {
    run_output(
        "kubectl",
        &[
            "get",
            "resourcequota",
            &format!("{ns}-capacity"),
            "-n",
            ns,
            "-o",
            "jsonpath={.spec.hard.limits\\.memory}",
        ],
    )
    .ok()
    .filter(|c| !c.is_empty())
}

fn require(fails: &mut Vec<String>, label: &str, present: bool, detail: &str) {
    if present {
        ok(label);
    } else {
        fails.push(format!("  \u{2717} {label}\n      {detail}"));
    }
}

type Skip = (String, Vec<String>);

fn reprovision_plan(
    kubectl_out: &str,
    capacity: impl Fn(&str) -> Option<String>,
) -> (Vec<(String, String)>, Vec<Skip>, Vec<String>) {
    let mut plans = Vec::new();
    let mut skipped = Vec::new();
    let mut suspended = Vec::new();
    for line in kubectl_out.lines() {
        let mut fields = line.split_whitespace();
        let Some(ns) = fields.next() else {
            continue;
        };
        if fields.next().is_some() {
            suspended.push(ns.to_string());
            continue;
        }
        match capacity(ns) {
            Some(c) => plans.push((ns.to_string(), c)),
            None => skipped.push((
                ns.to_string(),
                vec![format!("  \u{2717} no {ns}-capacity quota")],
            )),
        }
    }
    (plans, skipped, suspended)
}

fn summarize_failures(cluster: &[String], tenants: &[(String, Vec<String>)]) -> Option<String> {
    if cluster.is_empty() && tenants.is_empty() {
        return None;
    }
    let mut sections = Vec::new();
    if !cluster.is_empty() {
        sections.push(format!("cluster:\n{}", cluster.join("\n")));
    }
    for (ns, fails) in tenants {
        sections.push(format!("tenant `{ns}`:\n{}", fails.join("\n")));
    }
    let names: Vec<&str> = tenants.iter().map(|(ns, _)| ns.as_str()).collect();
    Some(format!(
        "aborting: upgrade validation failed ({} cluster check(s), {} tenant namespace(s): {}); nothing applied:\n{}",
        cluster.len(),
        tenants.len(),
        names.join(", "),
        sections.join("\n"),
    ))
}

const TENANT_NAMESPACES_JSONPATH: &str = "jsonpath={range .items[*]}{.metadata.name}{\" \"}{.metadata.labels.cleanup\\.kyverno\\.io/ttl}{\"\\n\"}{end}";

fn kubectl_tenant_namespaces() -> Result<String, String> {
    run_output(
        "kubectl",
        &[
            "get",
            "ns",
            "-l",
            command::TENANT_SELECTOR,
            "-o",
            TENANT_NAMESPACES_JSONPATH,
        ],
    )
    .map_err(|e| format!("aborting: cannot list tenant namespaces ({e}); nothing applied"))
}

fn policy_ready(resource: &str, name: &str) -> bool {
    run_output(
        "kubectl",
        &[
            "get",
            resource,
            name,
            "-o",
            "jsonpath={.status.conditionStatus.ready}",
        ],
    )
    .is_ok_and(|s| s.trim() == "true")
}

fn cluster_app_version() -> Option<String> {
    let out = run_output("helm", &["list", "-n", "sycophant-system", "-o", "json"]).ok()?;
    let releases: serde_json::Value = serde_json::from_str(&out).ok()?;
    releases
        .as_array()?
        .iter()
        .find(|r| r.get("name").and_then(serde_json::Value::as_str) == Some("sycophant"))
        .and_then(|r| r.get("app_version").and_then(serde_json::Value::as_str))
        .map(str::to_string)
}

fn version_gte(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> (u64, u64, u64) {
        let mut it = v
            .split(['.', '-', '+'])
            .filter_map(|p| p.parse::<u64>().ok());
        (
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
        )
    }
    parts(a) >= parts(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_list_includes_self_service_policies_only_when_enabled() {
        let names =
            |on: bool| -> Vec<&str> { kyverno_policies(on).into_iter().map(|(_, n)| n).collect() };
        for name in ["provision-tenant-owner", "tenant-command-entitlement"] {
            assert!(
                names(true).contains(&name),
                "{name} missing with selfService on"
            );
            assert!(
                !names(false).contains(&name),
                "{name} listed with selfService off"
            );
        }
        for (_, base) in KYVERNO_POLICIES {
            assert!(
                names(false).contains(base) && names(true).contains(base),
                "{base}"
            );
        }
    }

    #[test]
    fn self_service_is_read_from_the_deployed_release_values() {
        assert!(
            self_service_enabled(r#"{"selfService":{"enabled":true,"sysadmin":"x"}}"#).unwrap()
        );
        assert!(!self_service_enabled(r#"{"selfService":{"enabled":false}}"#).unwrap());
        assert!(
            !self_service_enabled(r#"{"idp":{}}"#).unwrap(),
            "absent means off"
        );
        assert!(self_service_enabled("not json").is_err());
    }

    #[test]
    fn an_unprovisionable_tenant_fails_the_run() {
        assert!(skipped_result(&[]).is_ok());
        let err = skipped_result(&[("tenant-a".into(), vec!["x".into()])]).unwrap_err();
        assert!(err.contains("tenant-a"), "{err}");
    }

    #[test]
    fn version_gte_orders_numerically_not_lexically() {
        assert!(version_gte("0.1.0", "0.1.0"), "equal is allowed");
        assert!(version_gte("0.2.0", "0.1.0"), "newer sycoadm is allowed");
        assert!(
            !version_gte("0.1.0", "0.2.0"),
            "older sycoadm must be blocked"
        );
        assert!(
            version_gte("0.10.0", "0.9.0"),
            "numeric, not lexical (0.10 > 0.9)"
        );
        assert!(version_gte("1.0.0", "0.9.9"));
    }

    #[test]
    fn the_reprovision_plan_reads_the_ttl_label_and_skips_suspended_tenants() {
        assert!(
            TENANT_NAMESPACES_JSONPATH.contains("{.metadata.labels.cleanup\\.kyverno\\.io/ttl}"),
            "{TENANT_NAMESPACES_JSONPATH}"
        );
        let (plans, skipped, suspended) =
            reprovision_plan("tenant-active \ntenant-gone 2026-11-01T000000Z\n", |_| {
                Some("s".to_string())
            });
        assert_eq!(plans, vec![("tenant-active".to_string(), "s".to_string())]);
        assert!(skipped.is_empty());
        assert_eq!(suspended, vec!["tenant-gone"]);
    }

    #[test]
    fn summarize_failures_only_aborts_on_failure_and_names_every_one() {
        let tenants = vec![
            (
                "alpha".to_string(),
                vec!["  \u{2717} tenant helm release".to_string()],
            ),
            (
                "beta".to_string(),
                vec!["  \u{2717} data PVCs present".to_string()],
            ),
        ];
        let msg = summarize_failures(&[], &tenants).expect("must abort when any ns fails");
        assert!(msg.contains("alpha"), "missing alpha: {msg}");
        assert!(msg.contains("beta"), "missing beta: {msg}");
        assert!(
            msg.contains('2'),
            "count should reflect both failures: {msg}"
        );

        assert_eq!(summarize_failures(&[], &[]), None);
        let msg = summarize_failures(&["  \u{2717} CRDs present".to_string()], &[])
            .expect("must abort when the cluster fails");
        assert!(msg.contains("cluster"), "missing cluster section: {msg}");
    }
}
