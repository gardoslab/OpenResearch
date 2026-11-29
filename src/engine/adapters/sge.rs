use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::join_all;
use orx_host_proto::{ByteRange, FileIdent, LogFile, LogPage};
use tokio::task::JoinHandle;

use super::super::{
    Backend, CancelOutcome, Fence, Handle, LaunchError, Observation, Recovery, RunIntent,
    WatchedRun,
};
use crate::error::{anyhow, Result};
use crate::jobs::{sge, BackendDescriptor};
use crate::store::Contact;

const FORCE_CANCEL_AFTER: Duration = Duration::from_secs(60);
const GONE_LIMIT: u32 = 60;
const ACCOUNTED_GONE_LIMIT: u32 = 36;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchOptions {
    work_dir: String,
    resources: Vec<String>,
    scc_project: String,
    parallel_environment: String,
    slots: u32,
    #[serde(rename = "timeout_seconds")]
    timeout_secs: u64,
}

struct Tracking {
    gone_polls: u32,
    no_accounting: u32,
    blocked_polls: u32,
    accounting: Option<JoinHandle<Result<Option<sge::AcctRecord>>>>,
    cancel_at: Option<Instant>,
    force_cancel_sent: bool,
}

impl Default for Tracking {
    fn default() -> Self {
        Self {
            gone_polls: 0,
            no_accounting: 0,
            blocked_polls: 0,
            accounting: None,
            cancel_at: None,
            force_cancel_sent: false,
        }
    }
}

/// Lifecycle adapter for SGE runs. Legacy runs keep their old descriptor and job ID;
/// the engine takes ownership only after the detached 0.2.x supervisor releases its lock.
pub struct Sge {
    host: String,
    data_dir: PathBuf,
    tracking: tokio::sync::Mutex<HashMap<String, Tracking>>,
}

impl Sge {
    pub fn new(host: String, data_dir: PathBuf) -> Self {
        Self {
            host,
            data_dir,
            tracking: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    fn location(run: &WatchedRun) -> Result<(String, String, String)> {
        match &run.handle {
            Handle::Sge { host, dir, job } => Ok((host.clone(), job.clone(), dir.clone())),
            Handle::Legacy { descriptor } if descriptor.kind == "sge_job" => {
                let (host, job) = descriptor.sge_ref()?;
                let dir = match &descriptor.run_dir {
                    Some(dir) => dir.clone(),
                    None => {
                        let settings = sge::load_settings()?.unwrap_or_default();
                        sge::run_dir(&settings.resolved_work_dir()?, &run.id)
                    }
                };
                Ok((host.to_owned(), job.to_owned(), dir))
            }
            _ => Err(anyhow!("Run {} is not an SGE run", run.id)),
        }
    }

    async fn observe_one(&self, run: &WatchedRun) -> (String, Observation) {
        let (host, job, dir) = match Self::location(run) {
            Ok(location) => location,
            Err(error) => {
                return (
                    run.id.clone(),
                    Observation::Unreconciled {
                        detail: error.to_string(),
                    },
                )
            }
        };
        if host != self.host {
            return (
                run.id.clone(),
                Observation::Unreconciled {
                    detail: format!(
                        "The SGE descriptor names host {host}, but its engine adapter is for {}.",
                        self.host
                    ),
                },
            );
        }

        let job_state = match sge::inspect_job(&host, &dir, &job).await {
            Ok(state) => state,
            Err(error) => {
                let cause = error.to_string();
                let observation = if error
                    .downcast_ref::<crate::jobs::ssh::MasterRequired>()
                    .is_some()
                    || crate::jobs::ssh::is_second_factor_failure(&cause)
                {
                    Observation::NeedsAuth { cause }
                } else {
                    Observation::Unreachable { cause }
                };
                return (run.id.clone(), observation);
            }
        };

        if job_state.stage == "GONE" {
            let observation = self.observe_gone(&run.id, &host, &job).await;
            return (run.id.clone(), observation);
        }

        let blocked_polls = {
            let mut tracking = self.tracking.lock().await;
            let state = tracking.entry(run.id.clone()).or_default();
            state.gone_polls = 0;
            state.no_accounting = 0;
            if let Some(task) = state.accounting.take() {
                task.abort();
            }
            if job_state.stage == "BLOCKED" {
                state.blocked_polls += 1;
            } else {
                state.blocked_polls = 0;
            }
            state.blocked_polls
        };
        if blocked_polls >= 2 {
            let reason = sge::blocked_reason(&host, &job)
                .await
                .unwrap_or_else(|| "no reason reported by qstat -j".into());
            let _ = sge::cancel_job(&host, &job).await;
            return (
                run.id.clone(),
                Observation::Failed {
                    started_at: None,
                    finished_at: Some(crate::store::now_ms()),
                    reason: format!("Grid Engine rejected the job (Eqw): {reason}"),
                },
            );
        }

        let force_cancel = {
            let tracking = self.tracking.lock().await;
            !matches!(job_state.stage.as_str(), "COMPLETED" | "ERROR" | "CANCELED")
                && tracking.get(&run.id).is_some_and(|state| {
                    !state.force_cancel_sent
                        && state
                            .cancel_at
                            .is_some_and(|at| at.elapsed() >= FORCE_CANCEL_AFTER)
                })
        };
        if force_cancel {
            match sge::force_cancel_job(&host, &job).await {
                Ok(()) => {
                    if let Some(state) = self.tracking.lock().await.get_mut(&run.id) {
                        state.force_cancel_sent = true;
                    }
                }
                Err(error) => {
                    eprintln!("orx up: SGE run {}: force cancel failed: {error}", run.id);
                }
            }
        }

        let cancel_requested = self
            .tracking
            .lock()
            .await
            .get(&run.id)
            .is_some_and(|state| state.cancel_at.is_some());
        (
            run.id.clone(),
            observation_for_stage(&job_state.stage, job_state.message, cancel_requested),
        )
    }

    async fn observe_gone(&self, run_id: &str, host: &str, job: &str) -> Observation {
        let (polls, cancel_requested, finished_probe) = {
            let mut tracking = self.tracking.lock().await;
            let state = tracking.entry(run_id.to_owned()).or_default();
            state.gone_polls += 1;

            let finished = state
                .accounting
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
                .then(|| state.accounting.take())
                .flatten();
            if state.accounting.is_none() && should_probe_accounting(state.gone_polls) {
                let host = host.to_owned();
                let job = job.to_owned();
                state.accounting = Some(tokio::spawn(async move {
                    sge::probe_accounting(&host, &job).await
                }));
            }
            (state.gone_polls, state.cancel_at.is_some(), finished)
        };

        if let Some(task) = finished_probe {
            match task.await {
                Ok(Ok(Some(record))) => {
                    if let Some(state) = self.tracking.lock().await.get_mut(run_id) {
                        state.gone_polls = 0;
                        state.no_accounting = 0;
                    }
                    let job = sge::map_acct_record(&record);
                    return observation_for_stage(&job.stage, job.message, cancel_requested);
                }
                Ok(Ok(None)) => {
                    if let Some(state) = self.tracking.lock().await.get_mut(run_id) {
                        state.no_accounting += 1;
                    }
                }
                Ok(Err(error)) => {
                    eprintln!("orx up: SGE run {run_id}: accounting probe failed: {error}");
                }
                Err(error) => {
                    eprintln!("orx up: SGE run {run_id}: accounting task failed: {error}");
                }
            }
        }

        let no_accounting = self
            .tracking
            .lock()
            .await
            .get(run_id)
            .map_or(0, |state| state.no_accounting);
        if polls >= GONE_LIMIT || (no_accounting >= 2 && polls >= ACCOUNTED_GONE_LIMIT) {
            return Observation::Lost {
                reason: if no_accounting >= 2 {
                    "SGE no longer lists this job and its accounting file has no record.".into()
                } else {
                    "SGE no longer lists this job and has not reported an exit status.".into()
                },
            };
        }

        Observation::Unreconciled {
            detail: "SGE no longer lists this job; waiting for scheduler accounting.".into(),
        }
    }

    async fn log_length(&self, run: &WatchedRun) -> Option<u64> {
        let (host, _, dir) = Self::location(run).ok()?;
        if host != self.host {
            return None;
        }
        let probe = ByteRange {
            start: u64::MAX - 1,
            end: u64::MAX,
        };
        match sge::read_log_page(&host, &dir, LogFile::Log, &probe, None)
            .await
            .ok()?
        {
            LogPage::Data { len, .. } => len,
            LogPage::Reset { info } => info.map(|info| info.len),
        }
    }
}

#[async_trait]
impl Backend for Sge {
    async fn launch(&self, intent: &RunIntent, fence: &Fence<'_>) -> Result<Handle, LaunchError> {
        let options: LaunchOptions = serde_json::from_value(intent.launch.options.clone())
            .map_err(|error| LaunchError::Rejected {
                reason: format!("Invalid SGE launch options: {error}"),
            })?;
        let host = intent
            .launch
            .target
            .as_deref()
            .ok_or_else(|| LaunchError::Rejected {
                reason: "The SGE launch intent has no login host.".into(),
            })?;
        if host != self.host {
            return Err(LaunchError::Rejected {
                reason: format!(
                    "The SGE launch intent names host {host}, but this adapter is for {}.",
                    self.host
                ),
            });
        }

        let work_dir = sge::resolve_user_work_dir(host, &options.work_dir)
            .await
            .map_err(blocked_launch)?;
        sge::ensure_work_dir(host, &work_dir)
            .await
            .map_err(blocked_launch)?;
        if fence.cancelled() {
            return Err(LaunchError::Interrupted {
                detail: "The SGE run was cancelled before source staging.".into(),
            });
        }

        let metadata = BackendDescriptor::parse(&intent.run.backend_json).map_err(|error| {
            LaunchError::Rejected {
                reason: error.to_string(),
            }
        })?;
        let (source_path, source_digest) = match (
            metadata.source_path.as_deref(),
            metadata.source_digest.as_deref(),
        ) {
            (Some(path), Some(digest)) => (path, digest),
            _ => {
                return Err(LaunchError::Rejected {
                    reason: "The SGE launch is missing its immutable source snapshot.".into(),
                })
            }
        };
        let dir = crate::jobs::ssh::stage_source_under(
            &sge::login(host),
            Some(&work_dir),
            &intent.run.id,
            std::path::Path::new(source_path),
            source_digest,
            None,
        )
        .await
        .map_err(blocked_launch)?;
        if fence.cancelled() {
            return Err(LaunchError::Interrupted {
                detail: "The SGE run was cancelled before qsub.".into(),
            });
        }

        let mut env =
            crate::config::launch_env(&intent.run).map_err(|error| LaunchError::Rejected {
                reason: error.to_string(),
            })?;
        env.insert("ORX_RUN_ID".into(), intent.run.id.clone());
        env.insert(
            "ORX_NOTIFY_FILE".into(),
            format!("{}/notify", dir.trim_end_matches('/')),
        );
        env.insert(
            crate::compute::TENSORBOARD_LOGDIR.into(),
            format!("{}/tensorboard", dir.trim_end_matches('/')),
        );
        if let Ok(token) = crate::jobs::huggingface::resolve_token() {
            env.entry("HF_TOKEN".into()).or_insert(token);
        }
        let env = sge::default_cache_env(&env, &work_dir);
        let job = sge::run_job(&sge::SgeJobSpec {
            host: host.into(),
            run_id: intent.run.id.clone(),
            dir: dir.clone(),
            command: intent.run.command.clone(),
            env,
            resources: options.resources,
            scc_project: Some(options.scc_project),
            pe: Some((options.parallel_environment, options.slots)),
            time_limit_secs: Some(options.timeout_secs),
        })
        .await
        .map_err(|error| LaunchError::Interrupted {
            detail: format!("SGE submission outcome is uncertain: {error}"),
        })?;

        Ok(Handle::Sge {
            host: host.into(),
            dir,
            job,
        })
    }

    async fn recover(&self, intent: &RunIntent) -> Recovery {
        let descriptor = match BackendDescriptor::parse(&intent.run.backend_json) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                return Recovery::Unknown {
                    detail: error.to_string(),
                }
            }
        };
        if descriptor.kind == "sge_job" {
            return match descriptor.job_id.as_deref() {
                Some(_) => Recovery::Found(Handle::Legacy {
                    descriptor: Box::new(descriptor),
                }),
                None => Recovery::Unknown {
                    detail: "The legacy SGE run has no recorded job ID.".into(),
                },
            };
        }
        if intent.launch.kind != "sge_job" {
            return Recovery::Unknown {
                detail: "The launch intent is not an SGE run.".into(),
            };
        }

        let options: LaunchOptions = match serde_json::from_value(intent.launch.options.clone()) {
            Ok(options) => options,
            Err(error) => {
                return Recovery::Unknown {
                    detail: format!("Invalid SGE launch options: {error}"),
                }
            }
        };
        let work_dir = match sge::resolve_user_work_dir(&self.host, &options.work_dir).await {
            Ok(work_dir) => work_dir,
            Err(error) => return blocked_recovery(error),
        };
        let dir = sge::run_dir(&work_dir, &intent.run.id);
        match sge::recover_job_id(&self.host, &dir, &intent.run.id).await {
            Ok(Some(job)) => Recovery::Found(Handle::Sge {
                host: self.host.clone(),
                dir,
                job,
            }),
            Ok(None) => Recovery::Unknown {
                detail: "SGE has not confirmed whether the submission created a job; it will not be resubmitted automatically.".into(),
            },
            Err(error) => blocked_recovery(error),
        }
    }

    async fn observe(&self, runs: &[WatchedRun], _budget: Duration) -> Vec<(String, Observation)> {
        let mut observations = join_all(runs.iter().map(|run| self.observe_one(run))).await;
        let log_lengths = join_all(runs.iter().map(|run| self.log_length(run))).await;
        observations.extend(
            runs.iter()
                .zip(log_lengths)
                .filter_map(|(run, len)| len.map(|len| (run.id.clone(), Observation::Log { len }))),
        );
        observations
    }

    async fn cancel(&self, run: &WatchedRun) -> CancelOutcome {
        let (host, job, _) = match Self::location(run) {
            Ok(location) => location,
            Err(error) => {
                return CancelOutcome::Undelivered {
                    detail: error.to_string(),
                }
            }
        };
        match sge::cancel_job(&host, &job).await {
            Ok(()) => {
                let mut tracking = self.tracking.lock().await;
                let state = tracking.entry(run.id.clone()).or_default();
                state.cancel_at.get_or_insert_with(Instant::now);
                CancelOutcome::Pending
            }
            Err(error) => CancelOutcome::Undelivered {
                detail: error.to_string(),
            },
        }
    }

    async fn unwatch(&self, run: &WatchedRun) {
        if let Some(state) = self.tracking.lock().await.remove(&run.id) {
            if let Some(task) = state.accounting {
                task.abort();
            }
        }
    }

    async fn configure_signals(
        &self,
        run: &WatchedRun,
        config: &orx_signals::Config,
    ) -> Result<()> {
        let path = self
            .data_dir
            .join("run-signals")
            .join(format!("{}.json", run.id));
        super::local::signals::configure(&path, config)?;
        Ok(())
    }

    async fn signals(
        &self,
        run: &WatchedRun,
        terminal: bool,
        _previous: Option<&orx_signals::Snapshot>,
    ) -> Result<Option<(orx_signals::Snapshot, Option<(i64, i64)>)>> {
        let log = crate::store::log_path(&self.data_dir, &run.id);
        let signal_path = self
            .data_dir
            .join("run-signals")
            .join(format!("{}.json", run.id));
        let run_id = run.id.clone();
        let now = crate::store::now_ms();
        let snapshot = tokio::task::spawn_blocking(move || {
            super::local::signals::scan(&log, &signal_path, &run_id, terminal, now, None)
        })
        .await??;
        Ok(snapshot.map(|snapshot| (snapshot, None)))
    }

    async fn read_log(
        &self,
        run: &WatchedRun,
        file: LogFile,
        range: ByteRange,
        ident: Option<&FileIdent>,
    ) -> Result<LogPage> {
        let (host, _, dir) = Self::location(run)?;
        sge::read_log_page(&host, &dir, file, &range, ident).await
    }
}

fn contact_for_error(error: &crate::error::Error, cause: String) -> Contact {
    let since = crate::store::now_ms();
    if error
        .downcast_ref::<crate::jobs::ssh::MasterRequired>()
        .is_some()
        || crate::jobs::ssh::is_second_factor_failure(&cause)
    {
        Contact::NeedsAuth { since, cause }
    } else {
        Contact::Unreachable { since, cause }
    }
}

fn blocked_launch(error: crate::error::Error) -> LaunchError {
    let cause = error.to_string();
    if cause.starts_with("The SGE work directory")
        || cause.contains("is not writable")
        || cause.contains("Could not create ")
    {
        return LaunchError::Rejected { reason: cause };
    }
    LaunchError::Blocked {
        contact: contact_for_error(&error, cause),
    }
}

fn blocked_recovery(error: crate::error::Error) -> Recovery {
    let cause = error.to_string();
    Recovery::Blocked {
        contact: contact_for_error(&error, cause),
    }
}

fn observation_for_stage(
    stage: &str,
    message: Option<String>,
    cancel_requested: bool,
) -> Observation {
    match stage {
        "SCHEDULING" => Observation::Queued { detail: message },
        "BLOCKED" => Observation::Queued {
            detail: Some(message.unwrap_or_else(|| {
                "Grid Engine has parked this job in an error state (Eqw).".into()
            })),
        },
        "RUNNING" => Observation::Running { started_at: None },
        "COMPLETED" => Observation::Exited {
            started_at: None,
            finished_at: Some(crate::store::now_ms()),
            code: Some(0),
            signal: None,
        },
        "CANCELED" => Observation::Cancelled {
            started_at: None,
            finished_at: Some(crate::store::now_ms()),
            code: None,
            signal: None,
        },
        "ERROR" if cancel_requested => Observation::Cancelled {
            started_at: None,
            finished_at: Some(crate::store::now_ms()),
            code: None,
            signal: None,
        },
        "ERROR" => Observation::Failed {
            started_at: None,
            finished_at: Some(crate::store::now_ms()),
            reason: message.unwrap_or_else(|| "SGE reported that the job failed.".into()),
        },
        _ => Observation::Unreconciled {
            detail: message
                .unwrap_or_else(|| format!("SGE returned an unknown job state: {stage}")),
        },
    }
}

fn should_probe_accounting(gone_polls: u32) -> bool {
    matches!(gone_polls, 4 | 12 | 36) || (gone_polls > 36 && (gone_polls - 36).is_multiple_of(24))
}
