use crate::commands::command;
use crate::commands::common::{ok, wait_for};
use crate::commands::sysadmin::Sysadmin;
use crate::runner::{run_output, run_silent};
use crate::scope::Scope;

pub(crate) fn run(scope: &Scope) -> Result<(), String> {
    let ns = scope.release_name()?;
    if !run_silent("kubectl", &["get", "namespace", &ns]) {
        eprintln!("Tenant '{ns}' does not exist; nothing to remove.");
        return Ok(());
    }

    eprintln!("Removing tenant '{ns}' (workloads + data)...");
    command::suspend(&Sysadmin::login(&scope.oidc_dir())?, &ns, "0")?;
    wait_for("cleanup label set on the tenant namespace", 120, || {
        run_output(
            "kubectl",
            &[
                "get",
                "namespace",
                &ns,
                "-o",
                "jsonpath={.metadata.labels.cleanup\\.kyverno\\.io/ttl}",
            ],
        )
        .is_ok_and(|a| !a.is_empty())
    })?;
    ok(&format!("{ns} is marked for deletion"));
    Ok(())
}
