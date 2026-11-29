//! What actually gets enqueued through `notify`'s outbox: T6's two Slack
//! events (a run submitted, a run's agent-driven outcome synthesized).
//!
//! `notify.rs` owns the transport (drain loop + Slack HTTP), agnostic of what
//! any particular feature wants to say. This module owns the message
//! building and the "should this even be enqueued" gate for those two
//! specific events, so every launcher and the chat turn-completion hook call
//! one small helper each instead of duplicating payload shape or the
//! config-gating check.
//!
//! **Enqueue-gated, not drain-gated**: both helpers check
//! `telemetry::slack_event_settings()` and `config::slack_can_post()`
//! *before* calling `Store::enqueue_notification`, rather than always
//! enqueueing and letting the drain loop (which skips every pass while no
//! webhook is saved) sit on the rows until one is. Two reasons: a "job submitted" or "run synthesized"
//! notification is time-sensitive — sending it stale, days later, the moment
//! someone finally configures a webhook would be confusing rather than
//! useful — and gating here also keeps `notifications_outbox` from
//! accumulating dead rows for every run on every machine that has never
//! turned Slack on at all.

use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::error::Result;
use crate::jobs::BackendDescriptor;
use crate::local::model::{LocalExperiment, LocalProject};
use crate::store::{RunWakeup, Store, StoredRun};
use crate::workspace_state::{ExperimentView, Pane};

static UP_PORT: OnceLock<u16> = OnceLock::new();

/// Recorded once by `orx up` right after it binds its port
/// (`commands::up::run`), so a deep link can be built from any launcher or
/// chat-turn call site without threading the port through each one. Unset
/// when a run is launched by a bare CLI invocation with no `orx up` running
/// (e.g. `orx exp run` outside the dashboard) — the notification still goes
/// out, just without a deep link.
pub fn set_up_port(port: u16) {
    let _ = UP_PORT.set(port);
}

/// Mirrors `ui/src/workspaceState.ts`'s `taskLocation()` exactly (path shape
/// and `encodeURIComponent`-equivalent escaping via `urlencoding`), pointed
/// at the run's experiment. `chat_session_id` is the run's own launching
/// session when known, else the wake-up's — falling back to `"new"` matches
/// what the dashboard itself does for a run with no session in hand.
fn deep_link(
    project_id: &str,
    experiment_id: &str,
    run_id: &str,
    chat_session_id: Option<&str>,
) -> Option<String> {
    let port = UP_PORT.get()?;
    let session = chat_session_id.unwrap_or("new");
    let pane = Pane::Experiment {
        experiment_id: experiment_id.to_string(),
        view: ExperimentView::Overview,
        run_id: Some(run_id.to_string()),
    };
    let pane_json = serde_json::to_string(&pane).ok()?;
    Some(format!(
        "http://127.0.0.1:{port}/projects/{}/tasks/{}?pane={}",
        urlencoding::encode(project_id),
        urlencoding::encode(session),
        urlencoding::encode(&pane_json),
    ))
}

/// Same run numbering the dashboard shows (`DetailDrawer.tsx`'s `runNumber`):
/// `list_runs_by_experiment` returns newest-first, so the oldest run is #1.
fn run_ordinal(store: &Store, experiment_id: &str, run_id: &str) -> Result<usize> {
    let runs = store.list_runs_by_experiment(experiment_id)?;
    let len = runs.len();
    Ok(match runs.iter().position(|r| r.id == run_id) {
        Some(idx) => len - idx,
        None => len,
    })
}

fn header_line(
    project_name: &str,
    experiment_title: &str,
    ordinal: usize,
    job_label: Option<&str>,
) -> String {
    match job_label {
        Some(label) => {
            format!("[{project_name}] {experiment_title} \u{b7} Run {ordinal} \u{b7} {label}")
        }
        None => format!("[{project_name}] {experiment_title} \u{b7} Run {ordinal}"),
    }
}

/// The least a stalled run waits between Slack pings. Each stall trigger
/// already fires once per episode, but a job whose log ticks just past the
/// silence threshold, or an SSH session that keeps dropping, starts a new
/// episode every time — and a restarted supervisor forgets the old one.
const RUN_STALLED_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

/// Slack's `mrkdwn` section text tops out well under this; a wake-up's
/// closing reply is already capped at `SPAWN_REPORT_LIMIT` (4000 chars) by
/// `chat::spawn_outcome`, which alone can still overflow Slack's ~3000-char
/// block limit, so this is a second, defensive cap on the rendered block
/// only — the fuller `text` fallback field has a much higher limit and is
/// left untruncated.
fn slack_block_text(text: &str) -> String {
    const LIMIT: usize = 2900;
    if text.chars().count() <= LIMIT {
        return text.to_string();
    }
    let mut cut = text.chars().take(LIMIT).collect::<String>();
    // A cut inside a code block would leave it open and swallow the rest.
    if cut.matches("```").count() % 2 == 1 {
        cut.push_str("\n```");
    }
    cut + "\u{2026} (truncated)"
}

/// Slack refuses a whole message whose `header` block is longer than this,
/// and a long experiment title is enough to get there.
const SLACK_HEADER_LIMIT: usize = 150;

fn payload(header: &str, details: &str) -> Value {
    // Too long for a header block: show its start there and the whole line at
    // the top of the body, so nothing is lost and the message is still sent.
    let (block_header, body) = if header.chars().count() <= SLACK_HEADER_LIMIT {
        (header.to_string(), details.to_string())
    } else {
        let shown: String = header.chars().take(SLACK_HEADER_LIMIT - 1).collect();
        (format!("{shown}\u{2026}"), format!("{header}\n\n{details}"))
    };
    json!({
        "text": format!("{header}\n\n{details}"),
        "blocks": [
            {
                "type": "header",
                "text": { "type": "plain_text", "text": block_header, "emoji": true },
            },
            {
                "type": "section",
                "text": { "type": "mrkdwn", "text": slack_block_text(&body) },
            },
        ],
    })
}

/// Picks one event's toggle out of a `SlackEventSettings`.
pub type SlackEvent = fn(&crate::telemetry::SlackEventSettings) -> bool;

/// Whether `event` goes to Slack for this project: something can post, and
/// the event is on both globally and for the project.
pub fn project_event_enabled(store: &Store, project_id: &str, event: SlackEvent) -> Result<bool> {
    Ok(crate::config::slack_can_post()
        && event(&crate::telemetry::slack_event_settings())
        && event(&store.project_slack(project_id)?.events))
}

/// The channel this project's messages go to when it overrides the global one.
fn project_channel(store: &Store, project_id: &str) -> Result<Option<String>> {
    Ok(store.project_slack(project_id)?.channel_id)
}

/// What the drain loop should do with a queued message, by its project's
/// Slack settings at send time.
#[derive(Debug, PartialEq, Eq)]
pub enum Routing {
    /// The project has muted this event since (or before) it was queued.
    Skip,
    /// Send it, to `channel` instead of the payload's own when given.
    Send { channel: Option<String> },
}

/// Apply a run message's project settings when it is *sent*, not only when
/// it is queued. A detached `orx supervise` outlives the `orx up` that
/// started it, so after an update it keeps queueing with the code it started
/// with — which, for a message about a project's runs, predates that
/// project's overrides. The drain runs in the current `orx up`, so it has
/// the last word. Messages that name no run (digests, thread replies) were
/// routed by the process that queued them and are left alone.
pub fn route_at_send(
    store: &Store,
    kind: &str,
    run_id: Option<&str>,
    payload: &Value,
) -> Result<Routing> {
    let event: Option<SlackEvent> = match kind {
        "job_submitted" => Some(|events| events.job_submitted),
        "run_synthesized" => Some(|events| events.run_synthesized),
        "run_stalled" => Some(|events| events.run_stalled),
        _ => None,
    };
    let Some(run) = run_id.map(|id| store.get_run(id)).transpose()?.flatten() else {
        return Ok(Routing::Send { channel: None });
    };
    let project = store.project_slack(&run.project_id)?;
    if event.is_some_and(|event| !event(&project.events)) {
        return Ok(Routing::Skip);
    }
    let channel = match payload.get("channel") {
        Some(_) => None,
        None => project.channel_id,
    };
    Ok(Routing::Send { channel })
}

/// The finished payload, sent to the project's channel when it has one. The
/// bot provider honors a payload's `channel`; a webhook ignores it.
fn routed(mut payload: Value, channel: Option<String>) -> String {
    if let Some(channel) = channel {
        payload["channel"] = json!(channel);
    }
    payload.to_string()
}

/// Enqueue the "a run was submitted" notification, right after the launcher
/// has upserted the run row with its final backend descriptor. A no-op
/// (`Ok(())`, nothing enqueued) unless `job_submitted` is on, globally and
/// for the project, and a webhook or bot is saved — see the module doc for why that's checked here
/// rather than left to the drain loop.
pub fn enqueue_job_submitted(
    store: &Store,
    project: &LocalProject,
    experiment: &LocalExperiment,
    run: &StoredRun,
    descriptor: &BackendDescriptor,
) -> Result<()> {
    if !project_event_enabled(store, &project.id, |events| events.job_submitted)? {
        return Ok(());
    }
    let ordinal = run_ordinal(store, &experiment.id, &run.id)?;
    let header = header_line(
        &project.name,
        &format!("Launching experiment run: {}", experiment.display_name()),
        ordinal,
        descriptor.job_label().as_deref(),
    );
    let mut details = vec![format!(
        "Command: `{}`",
        crate::slack_format::escape(&run.command)
    )];
    if let Some(link) = deep_link(
        &project.id,
        &experiment.id,
        &run.id,
        run.chat_session_id.as_deref(),
    ) {
        details.push(format!("<{link}|Open in orx>"));
    }
    store.enqueue_session_notification(
        "job_submitted",
        Some(&run.id),
        run.chat_session_id.as_deref(),
        &routed(
            payload(&header, &details.join("\n")),
            project_channel(store, &project.id)?,
        ),
    )?;
    Ok(())
}

/// Enqueue the "a run's agent-driven outcome was synthesized" notification —
/// called only from the wake-up turn's own completion hook
/// (`local::chat::mod`), never for an ordinary chat turn or a failed one. A
/// no-op unless `run_synthesized` is on (globally and for the project) and
/// a webhook or bot is saved.
pub fn enqueue_run_synthesized(
    store: &Store,
    wakeup: &RunWakeup,
    project: &LocalProject,
    experiment: &LocalExperiment,
    outcome_text: Option<&str>,
    description_changed: bool,
) -> Result<()> {
    if !project_event_enabled(store, &project.id, |events| events.run_synthesized)? {
        return Ok(());
    }
    let run = &wakeup.run;
    let ordinal = run_ordinal(store, &experiment.id, &run.id)?;
    let job_label = BackendDescriptor::parse(&run.backend_json)
        .ok()
        .and_then(|d| d.job_label());
    let header = header_line(
        &project.name,
        experiment.display_name(),
        ordinal,
        job_label.as_deref(),
    );
    let mut details = vec![format!("Status: *{}*", run.status)];
    if description_changed {
        details.push("The experiment's description changed during this turn.".to_string());
    }
    if let Some(text) = outcome_text {
        // The agent wrote Markdown; Slack needs mrkdwn.
        details.push(crate::slack_format::from_markdown(text));
    }
    if let Some(link) = deep_link(
        &project.id,
        &experiment.id,
        &run.id,
        Some(&wakeup.chat_session_id),
    ) {
        details.push(format!("<{link}|Open in orx>"));
    }
    store.enqueue_session_notification(
        "run_synthesized",
        Some(&run.id),
        Some(&wakeup.chat_session_id),
        &routed(
            payload(&header, &details.join("\n\n")),
            project_channel(store, &project.id)?,
        ),
    )?;
    Ok(())
}

/// Enqueue the "a run looks stuck" notification. Called from the supervisor
/// loop itself (not a launcher, and not the wake-up turn hook), the moment
/// one of its stall triggers first fires for a given episode — a parked
/// (Eqw) job, a stalled SSH session to the cluster, or a job gone quiet
/// while still marked running. Unlike `enqueue_run_synthesized`, this never
/// waits on the run reaching a terminal state, because a stuck run may not.
/// A no-op unless `run_stalled` is on (globally and for the project) and a
/// webhook or bot is saved,
/// and also while this run's previous stall ping is younger than
/// `RUN_STALLED_MIN_INTERVAL`.
pub fn enqueue_run_stalled(
    store: &Store,
    project: &LocalProject,
    experiment: &LocalExperiment,
    run: &StoredRun,
    descriptor: &BackendDescriptor,
    reason: &str,
) -> Result<()> {
    if !project_event_enabled(store, &project.id, |events| events.run_stalled)? {
        return Ok(());
    }
    if let Some(last) = store.last_run_notification_at("run_stalled", &run.id)? {
        if crate::store::now_ms() - last < RUN_STALLED_MIN_INTERVAL.as_millis() as i64 {
            return Ok(());
        }
    }
    let ordinal = run_ordinal(store, &experiment.id, &run.id)?;
    let header = header_line(
        &project.name,
        experiment.display_name(),
        ordinal,
        descriptor.job_label().as_deref(),
    );
    let mut details = vec![reason.to_string()];
    if let Some(link) = deep_link(
        &project.id,
        &experiment.id,
        &run.id,
        run.chat_session_id.as_deref(),
    ) {
        details.push(format!("<{link}|Open in orx>"));
    }
    store.enqueue_session_notification(
        "run_stalled",
        Some(&run.id),
        run.chat_session_id.as_deref(),
        &routed(
            payload(&header, &details.join("\n\n")),
            project_channel(store, &project.id)?,
        ),
    )?;
    Ok(())
}

/// Enqueue one project's digest. `kind` is the outbox tag (`digest_daily` /
/// `digest_weekly`), `title` the header after the project name, `text` the
/// model's Slack-mrkdwn body. Gated by the caller (`local::chat::digest`),
/// which checks the per-digest toggle before spending a model call at all.
pub fn enqueue_digest(
    store: &Store,
    project: &LocalProject,
    kind: &str,
    title: &str,
    text: &str,
) -> Result<String> {
    let header = format!("[{}] {title}", project.name);
    store.enqueue_notification(
        kind,
        None,
        &routed(
            payload(&header, text.trim()),
            project_channel(store, &project.id)?,
        ),
    )
}

/// Enqueue a message into the Slack thread `item` came from — the agent's
/// answer to it, or word that it could not be delivered. Only the bot can
/// post into a thread, so this is a no-op without one.
pub fn enqueue_slack_reply(
    store: &Store,
    item: &crate::store::SlackInboxItem,
    text: &str,
) -> Result<()> {
    if crate::config::slack_app().poster().is_none() {
        return Ok(());
    }
    // An agent's answer is Markdown; orx's own notices are plain sentences, which pass through.
    let text = crate::slack_format::from_markdown(text);
    let payload = json!({
        "text": text,
        "blocks": [{
            "type": "section",
            "text": { "type": "mrkdwn", "text": slack_block_text(&text) },
        }],
        "channel": item.channel,
        "thread_ts": item.thread_ts,
    });
    store.enqueue_session_notification(
        "slack_reply",
        None,
        Some(&item.chat_session_id),
        &payload.to_string(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Points `config_dir()` at a fresh temp directory for the duration of
    /// `f`, serialized through `telemetry::XDG_CONFIG_HOME_TEST_LOCK` — see
    /// that static's doc comment: both `slack_webhook_url()` and
    /// `slack_event_settings()` bottom out in `config_dir()`, so any test
    /// that touches them must hold this lock, not a module-local one.
    fn with_isolated_config_dir<T>(f: impl FnOnce() -> T) -> T {
        let _lock = crate::telemetry::XDG_CONFIG_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("XDG_CONFIG_HOME").ok();
        let dir =
            std::env::temp_dir().join(format!("orx-notify-events-config-{}", uuid::Uuid::new_v4()));
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let result = f();
        match saved {
            Some(val) => std::env::set_var("XDG_CONFIG_HOME", val),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn store_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("orx-notify-events-{name}-{}", uuid::Uuid::new_v4()))
    }

    fn project() -> LocalProject {
        LocalProject {
            id: "proj_1".into(),
            name: "My Project".into(),
            slug: "my-project".into(),
            github_owner: String::new(),
            github_repo: String::new(),
            github_sync_enabled: true,
            baseline_branch: "main".into(),
            repo_path: "/tmp/proj".into(),
            run_command: None,
            paper_id: None,
            icon: None,
            proposal: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn experiment() -> LocalExperiment {
        LocalExperiment {
            id: "exp_1".into(),
            project_id: "proj_1".into(),
            parent_experiment_id: None,
            slug: "baseline".into(),
            branch_name: "orx/baseline".into(),
            title: Some("Baseline".into()),
            description: None,
            run_command: "echo hi".into(),
            agent_status: "idle".into(),
            created_at: 1,
            updated_at: 1,
            chat_session_id: None,
            archived: false,
        }
    }

    fn descriptor() -> BackendDescriptor {
        BackendDescriptor {
            cancellation_accepted: false,
            monitoring_error: None,
            rental_lease: None,
            kind: "sge_job".into(),
            namespace: Some("login1".into()),
            job_id: Some("12345".into()),
            flavor: None,
            image: None,
            url: None,
            context: None,
            manifest: None,
            resources: None,
            ssh_host: None,
            ssh_port: None,
            ssh_user: None,
            timeout_secs: None,
            source_digest: None,
            source_path: None,
            source_size: None,
            cpus_per_task: None,
            mem: None,
            run_dir: None,
            remote_root: None,
            ssh_container: None,
            unknown: Default::default(),
        }
    }

    fn run() -> StoredRun {
        StoredRun {
            id: "run_1".into(),
            experiment_id: "exp_1".into(),
            project_id: "proj_1".into(),
            status: "starting".into(),
            backend_json: descriptor().to_json(),
            command: "python train.py".into(),
            created_at: 1,
            updated_at: 1,
            ended_at: None,
            exit_code: None,
            commit_sha: None,
            result_markdown: None,
            cancel_requested: false,
            cancel_reason: None,
            chat_session_id: None,
        }
    }

    #[test]
    fn job_submitted_is_a_no_op_without_a_webhook() {
        with_isolated_config_dir(|| {
            let dir = store_dir("job-submitted-unconfigured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            enqueue_job_submitted(&store, &project(), &experiment(), &r, &descriptor()).unwrap();
            assert_eq!(store.list_pending_notifications(10).unwrap().len(), 0);
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn job_submitted_enqueues_once_a_webhook_is_configured() {
        with_isolated_config_dir(|| {
            crate::config::set_slack_webhook_url("https://hooks.slack.com/services/T0/B0/xyz")
                .unwrap();
            let dir = store_dir("job-submitted-configured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            enqueue_job_submitted(&store, &project(), &experiment(), &r, &descriptor()).unwrap();
            let pending = store.list_pending_notifications(10).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].kind, "job_submitted");
            let payload: Value = serde_json::from_str(&pending[0].payload_json).unwrap();
            assert_eq!(
                payload["text"].as_str().unwrap(),
                "[My Project] Launching experiment run: Baseline \u{b7} Run 1 \u{b7} SGE 12345 @ login1\n\nCommand: `python train.py`"
            );
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn run_synthesized_is_a_no_op_without_a_webhook() {
        with_isolated_config_dir(|| {
            let dir = store_dir("run-synthesized-unconfigured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            let wakeup = RunWakeup {
                run: r,
                chat_session_id: "chat_A".into(),
                state: "delivered".into(),
            };
            enqueue_run_synthesized(
                &store,
                &wakeup,
                &project(),
                &experiment(),
                Some("All done."),
                false,
            )
            .unwrap();
            assert_eq!(store.list_pending_notifications(10).unwrap().len(), 0);
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn run_synthesized_enqueues_once_a_webhook_is_configured() {
        with_isolated_config_dir(|| {
            crate::config::set_slack_webhook_url("https://hooks.slack.com/services/T0/B0/xyz")
                .unwrap();
            let dir = store_dir("run-synthesized-configured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            let wakeup = RunWakeup {
                run: r,
                chat_session_id: "chat_A".into(),
                state: "delivered".into(),
            };
            enqueue_run_synthesized(
                &store,
                &wakeup,
                &project(),
                &experiment(),
                Some("**All done.** See [the log](https://x.test/l) & `a<b`"),
                true,
            )
            .unwrap();
            let pending = store.list_pending_notifications(10).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].kind, "run_synthesized");
            let payload: Value = serde_json::from_str(&pending[0].payload_json).unwrap();
            let text = payload["text"].as_str().unwrap();
            assert!(
                text.contains("*All done.* See <https://x.test/l|the log> &amp; `a&lt;b`"),
                "{text}"
            );
            assert!(text.contains("description changed"));
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn run_stalled_is_a_no_op_without_a_webhook() {
        with_isolated_config_dir(|| {
            let dir = store_dir("run-stalled-unconfigured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            enqueue_run_stalled(
                &store,
                &project(),
                &experiment(),
                &r,
                &descriptor(),
                "stuck",
            )
            .unwrap();
            assert_eq!(store.list_pending_notifications(10).unwrap().len(), 0);
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn run_stalled_names_the_experiment_and_the_job_id() {
        with_isolated_config_dir(|| {
            crate::config::set_slack_webhook_url("https://hooks.slack.com/services/T0/B0/xyz")
                .unwrap();
            let dir = store_dir("run-stalled-configured");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            enqueue_run_stalled(
                &store,
                &project(),
                &experiment(),
                &r,
                &descriptor(),
                "Grid Engine parked this job in an error state (Eqw).",
            )
            .unwrap();
            let pending = store.list_pending_notifications(10).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].kind, "run_stalled");
            let payload: Value = serde_json::from_str(&pending[0].payload_json).unwrap();
            let text = payload["text"].as_str().unwrap();
            assert!(text.contains("Baseline"), "{text}");
            assert!(text.contains("SGE 12345 @ login1"), "{text}");
            assert!(text.contains("Eqw"), "{text}");
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn run_stalled_pings_a_run_at_most_once_per_interval() {
        with_isolated_config_dir(|| {
            crate::config::set_slack_webhook_url("https://hooks.slack.com/services/T0/B0/xyz")
                .unwrap();
            let dir = store_dir("run-stalled-throttled");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            let mut other = run();
            other.id = "run_2".into();
            store.upsert_run(&other).unwrap();

            let stall = |run: &StoredRun, reason: &str| {
                enqueue_run_stalled(
                    &store,
                    &project(),
                    &experiment(),
                    run,
                    &descriptor(),
                    reason,
                )
                .unwrap()
            };
            stall(&r, "No new job output.");
            stall(&r, "orx lost its SSH session.");
            stall(&other, "No new job output.");
            assert_eq!(store.list_pending_notifications(10).unwrap().len(), 2);

            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn a_project_can_mute_an_event_and_send_to_its_own_channel() {
        with_isolated_config_dir(|| {
            crate::config::set_slack_webhook_url("https://hooks.slack.com/services/T0/B0/xyz")
                .unwrap();
            let dir = store_dir("project-overrides");
            let store = Store::open_at(dir.clone()).unwrap();
            let r = run();
            store.upsert_run(&r).unwrap();
            let mut settings = crate::store::ProjectSlack {
                channel_id: Some("C0PROJECT01".into()),
                ..Default::default()
            };
            settings.events.job_submitted = false;
            store.set_project_slack("proj_1", &settings).unwrap();

            enqueue_job_submitted(&store, &project(), &experiment(), &r, &descriptor()).unwrap();
            assert!(store.list_pending_notifications(10).unwrap().is_empty());

            enqueue_run_stalled(
                &store,
                &project(),
                &experiment(),
                &r,
                &descriptor(),
                "stuck",
            )
            .unwrap();
            let pending = store.list_pending_notifications(10).unwrap();
            assert_eq!(pending.len(), 1);
            let payload: Value = serde_json::from_str(&pending[0].payload_json).unwrap();
            assert_eq!(payload["channel"], "C0PROJECT01");

            // Another project keeps the global channel.
            let mut other = project();
            other.id = "proj_2".into();
            enqueue_digest(&store, &other, "digest_daily", "Daily", "text").unwrap();
            let pending = store.list_pending_notifications(10).unwrap();
            let payload: Value = serde_json::from_str(&pending[1].payload_json).unwrap();
            assert!(payload.get("channel").is_none());
            drop(store);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn a_header_too_long_for_slack_moves_into_the_body_instead_of_failing() {
        let short = payload("[P] Baseline \u{b7} Run 1", "details");
        assert_eq!(
            short["blocks"][0]["text"]["text"],
            "[P] Baseline \u{b7} Run 1"
        );
        assert_eq!(short["blocks"][1]["text"]["text"], "details");

        let long_header = format!("[P] Launching experiment run: {}", "x".repeat(200));
        let long = payload(&long_header, "details");
        let shown = long["blocks"][0]["text"]["text"].as_str().unwrap();
        assert_eq!(shown.chars().count(), SLACK_HEADER_LIMIT);
        assert!(shown.ends_with('\u{2026}'));
        assert_eq!(
            long["blocks"][1]["text"]["text"],
            format!("{long_header}\n\ndetails")
        );
        assert_eq!(long["text"], format!("{long_header}\n\ndetails"));

        // Counted in characters, not bytes: 150 multi-byte characters fit.
        let wide = "\u{e9}".repeat(SLACK_HEADER_LIMIT);
        assert_eq!(payload(&wide, "d")["blocks"][0]["text"]["text"], wide);

        // A cut that lands inside a code block closes it.
        let table = format!("```\n{}", "row\n".repeat(1000));
        let cut = slack_block_text(&table);
        assert_eq!(cut.matches("```").count() % 2, 0, "{cut}");
    }

    #[test]
    fn the_drain_routes_a_message_an_older_process_queued() {
        let dir = store_dir("route-at-send");
        let store = Store::open_at(dir.clone()).unwrap();
        let r = run();
        store.upsert_run(&r).unwrap();
        let queued = json!({ "text": "stuck" });
        let route = |kind: &str, run_id: Option<&str>, payload: &Value| {
            route_at_send(&store, kind, run_id, payload).unwrap()
        };

        // No override: nothing changes.
        assert_eq!(
            route("run_stalled", Some("run_1"), &queued),
            Routing::Send { channel: None }
        );

        let mut settings = crate::store::ProjectSlack {
            channel_id: Some("C0PROJECT01".into()),
            ..Default::default()
        };
        settings.events.job_submitted = false;
        store.set_project_slack("proj_1", &settings).unwrap();

        assert_eq!(
            route("run_stalled", Some("run_1"), &queued),
            Routing::Send {
                channel: Some("C0PROJECT01".into())
            }
        );
        assert_eq!(
            route("job_submitted", Some("run_1"), &queued),
            Routing::Skip
        );
        // Already routed when queued: left as it is.
        assert_eq!(
            route(
                "run_stalled",
                Some("run_1"),
                &json!({ "text": "x", "channel": "C0ELSEWHERE" })
            ),
            Routing::Send { channel: None }
        );
        // Not about a run: left alone.
        assert_eq!(
            route("digest_daily", None, &queued),
            Routing::Send { channel: None }
        );
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_ordinal_numbers_the_oldest_run_first() {
        let dir = store_dir("ordinal");
        let store = Store::open_at(dir.clone()).unwrap();
        let mut r1 = run();
        r1.id = "run_1".into();
        r1.created_at = 1;
        store.upsert_run(&r1).unwrap();
        let mut r2 = run();
        r2.id = "run_2".into();
        r2.created_at = 2;
        store.upsert_run(&r2).unwrap();

        assert_eq!(run_ordinal(&store, "exp_1", "run_1").unwrap(), 1);
        assert_eq!(run_ordinal(&store, "exp_1", "run_2").unwrap(), 2);

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }
}
