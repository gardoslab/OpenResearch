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

    let settings = sge::load_settings()?
        .unwrap_or_default()
        .with_project(crate::local::experiment_project_settings(&args.exp_id)?.sge);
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

#[cfg(test)]
#[test]
fn two_projects_launch_with_their_own_cluster_project_and_work_dir() {
    if !crate::config::in_test_child(&[]) {
        return;
    }
    sge::save_settings(&sge::SgeSettings {
        host: Some("login".into()),
        scc_project: Some("herbdl".into()),
        work_dir: Some("/projectnb/herbdl/work".into()),
        gpu_type: Some("L40S".into()),
        ..Default::default()
    })
    .unwrap();
    let store = crate::store::Store::open().unwrap();
    for id in ["a", "b"] {
        let mut project = crate::local::agent_text::sample_project();
        project.id = id.into();
        project.slug = id.into();
        store.create_local_project(&project).unwrap();
        store
            .create_local_experiment(&crate::local::model::LocalExperiment {
                id: format!("exp-{id}"),
                project_id: id.into(),
                parent_experiment_id: None,
                slug: format!("exp-{id}"),
                branch_name: format!("orx/exp-{id}"),
                title: None,
                description: None,
                run_command: "true".into(),
                agent_status: "idle".into(),
                created_at: 0,
                updated_at: 0,
                chat_session_id: None,
                archived: false,
            })
            .unwrap();
    }
    store
        .update_project_settings("a", |settings| {
            settings.sge.scc_project = Some("cs599dg".into());
            settings.sge.work_dir = Some("/projectnb/cs599dg/farid".into());
        })
        .unwrap();

    let mut args = crate::compute::tests::tinker_args();
    args.backend = Some("sge".into());
    args.flavor = None;
    args.exp_id = "exp-a".into();
    let a = launch_spec(&args, "true").unwrap().options;
    args.exp_id = "exp-b".into();
    let b = launch_spec(&args, "true").unwrap().options;

    assert_eq!(a["sccProject"], "cs599dg");
    assert_eq!(a["workDir"], "/projectnb/cs599dg/farid");
    assert_eq!(b["sccProject"], "herbdl");
    assert_eq!(b["workDir"], "/projectnb/herbdl/work");
    // A field the project leaves unset keeps following the machine.
    assert_eq!(a["resources"], b["resources"]);
}
