//! Sun Grid Engine launch intents: a batch job on a Grid Engine cluster reached via its login
//! node. `--host` names an `~/.ssh/config` alias (defaultable in the sge settings); `--flavor`
//! asks for GPUs.

use crate::error::{anyhow, Result};
use crate::jobs::{huggingface, sge};

/// Prepare the engine's durable launch intent. Authentication and environment
/// secrets are resolved by the adapter only after the run has been committed.
pub fn launch_spec(args: &crate::ExpRunArgs, _command: &str) -> Result<crate::store::LaunchSpec> {
    if args.image.is_some() {
        return Err(anyhow!(
            "--image doesn't apply to --backend sge — the job runs in your cluster \
             environment (modules/conda), not a container."
        ));
    }
    if args.manifest.is_some() {
        return Err(anyhow!("--manifest only applies with --backend k8s."));
    }

    let settings = sge::load_settings()?.unwrap_or_default();
    let host = args
        .host
        .clone()
        .or_else(|| settings.host.clone())
        .ok_or_else(|| {
            anyhow!(
                "--backend sge needs a login node: pass --host <alias> (an ~/.ssh/config \
                 alias) or configure a default Grid Engine host."
            )
        })?;
    let resources = sge::resolve_resources(args.flavor.as_deref(), &settings)?;
    let time_limit_secs = huggingface::parse_timeout(
        args.timeout
            .as_deref()
            .unwrap_or(&settings.time_limit_or_default()),
    )?;

    Ok(crate::store::LaunchSpec {
        kind: "sge_job".into(),
        target: Some(host),
        options: serde_json::json!({
            "flavor": args.flavor,
            "workDir": settings.resolved_work_dir()?,
            "resources": resources,
            "sccProject": settings.scc_project_or_default(),
            "parallelEnvironment": settings.pe_or_default(),
            "slots": settings.slots_or_default(),
            "timeout_seconds": time_limit_secs,
        }),
    })
}
