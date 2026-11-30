use crate::commands::command;
use crate::commands::common::wait_for;
use crate::commands::sysadmin::Sysadmin;
use crate::runner::{run_output, run_silent};
use crate::scope::Scope;

pub(crate) fn run(scope: &Scope, keepalive: &str) -> Result<(), String> {
    let ns = scope.release_name()?;

    if !run_silent("kubectl", &["get", "namespace", &ns]) {
        eprintln!("Tenant namespace '{ns}' does not exist; nothing to scale down.");
        return Ok(());
    }

    eprintln!("Suspending tenant '{ns}'...");
    command::suspend(&Sysadmin::login(&scope.oidc_dir())?, &ns, keepalive)?;
    wait_for("tenant Deployments scaled to zero", 120, || {
        run_output(
            "kubectl",
            &[
                "get",
                "deploy",
                "-n",
                &ns,
                "-o",
                "jsonpath={range .items[*]}{.spec.replicas}{\" \"}{end}",
            ],
        )
        .is_ok_and(|r| r.split_whitespace().all(|n| n == "0"))
    })
}
