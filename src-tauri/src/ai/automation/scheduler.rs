//! Automation 后台调度循环。
//!
//! 调度语义：
//! - 每 15 秒检查一次 due Automations；
//! - SQLite 原子写入 durable pending attempt 并推进 nextRunAt；
//! - OS 进程锁保障唯一 scheduler，重启后 pending 恢复、running 标记 indeterminate；
//! - 唤醒时领取一个原到期 occurrence，跳过中间 missed slots；
//! - 扫描不等待长任务；最多 4 个异步执行槽从持久化队列领取任务，同一 Automation 不重叠；
//! - 仅在先前步骤均为内置只读操作、失败步骤也未报告已提交操作时，才按策略重试明确失败；
//! - 缺失 Workflow 不会阻断 scheduler，下一周期仍会继续尝试。

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tauri::AppHandle;
use tokio::time::MissedTickBehavior;

use crate::ai::workflow::commands::{
    history::WorkflowRunContext, load_saved_workflow, run_workflow_background,
};
use crate::ai::workflow::{CheckedWorkflow, Workflow, WorkflowExecution, WorkflowExecutionStatus};
use crate::error::VoloError;

use super::dispatch::{blocking, Dispatcher, MAX_WORKERS};
use super::storage::{
    automations_dir, recover_interrupted, try_scheduler_lock, AttemptOutcome, DueAutomation,
    StopGate,
};

const SCHEDULER_TICK: Duration = Duration::from_secs(15);

/// 在 Tauri runtime 上启动单个 scheduler loop。
pub(crate) fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tracing::info!(
            tick_seconds = SCHEDULER_TICK.as_secs(),
            max_concurrent = MAX_WORKERS,
            "Automation scheduler started"
        );

        // Ownership is acquired before recovery and retained for the entire
        // loop. Do not mark another live process's running attempts unknown.
        let (dir, _owner) = loop {
            let handle = app.clone();
            let acquired = blocking(move || {
                let dir = automations_dir(&handle)?;
                let owner = try_scheduler_lock(&dir)?;
                let interrupted = recover_interrupted(&dir)?;
                if interrupted > 0 {
                    tracing::warn!(
                        interrupted,
                        "interrupted automation attempts need reconciliation"
                    );
                }
                Ok((dir, owner))
            })
            .await;
            match acquired {
                Ok(owner) => break owner,
                Err(error) => tracing::warn!("automation ownership/recovery failed: {error}"),
            }
            tokio::time::sleep(SCHEDULER_TICK).await;
        };
        let mut dispatcher = Dispatcher::default();
        let mut ticks = tokio::time::interval(SCHEDULER_TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let handle = app.clone();
            if let Err(error) = dispatcher
                .scan(&dir, Utc::now, move |claim, gate| {
                    execute_claim(handle.clone(), claim, gate)
                })
                .await
            {
                tracing::warn!("automation scheduler scan failed: {error}");
            }
        }
    });
}

fn attempt_outcome(workflow: &Workflow, execution: &WorkflowExecution) -> AttemptOutcome {
    match execution.status {
        WorkflowExecutionStatus::Completed => AttemptOutcome::Completed,
        WorkflowExecutionStatus::Stopped => AttemptOutcome::Stopped,
        WorkflowExecutionStatus::Indeterminate => AttemptOutcome::Indeterminate,
        WorkflowExecutionStatus::Failed if execution.can_retry(workflow) => AttemptOutcome::Failed,
        WorkflowExecutionStatus::Failed => AttemptOutcome::FailedNoReplay,
    }
}

fn check_stop(
    gate: &Arc<StopGate>,
) -> impl std::future::Future<Output = crate::error::Result<bool>> {
    let gate = Arc::clone(gate);
    blocking(move || gate.requested())
}

/// The same in-memory definition is checked and executed. Never reopen the
/// file between the comparison and MCP, AI or tool setup.
struct PreparedWorkflow {
    workflow: Workflow,
    digest: Option<[u8; 32]>,
}

impl PreparedWorkflow {
    fn check(claim: &DueAutomation, workflow: Workflow) -> Result<Self, AttemptOutcome> {
        use sha2::{Digest, Sha256};

        let expected = claim.retry_digest.as_deref();
        let needs_retry = claim
            .automation
            .retry_policy
            .as_ref()
            .is_some_and(|policy| claim.retry_attempt.unwrap_or(0) < policy.max_retries);
        if expected.is_none() && !needs_retry {
            return Ok(Self {
                workflow,
                digest: None,
            });
        }

        // Stream the parsed steps into the digest on the loader thread. Ignore
        // the display title; scope the comparison to this plan and occurrence.
        let mut hash = Sha256::new();
        hash.update(b"volo:retry-steps:v1");
        serde_json::to_writer(
            &mut hash,
            &(
                &claim.generation,
                claim.scheduled_for,
                &workflow.id,
                &workflow.steps,
            ),
        )
        .map_err(|_| AttemptOutcome::FailedNoReplay)?;
        let digest: [u8; 32] = hash.finalize().into();
        if expected.is_some_and(|old| old != digest) {
            return Err(AttemptOutcome::WorkflowChanged);
        }
        Ok(Self {
            workflow,
            digest: Some(digest),
        })
    }

    // Compare retry identity first. An edited retry is still a skipped
    // retry; a broken definition cannot improve by replaying this occurrence.
    fn for_run(&self) -> Result<CheckedWorkflow<'_>, AttemptOutcome> {
        self.workflow.for_run().map_err(|error| {
            tracing::warn!(workflow_id = %self.workflow.id, %error, "invalid workflow definition");
            AttemptOutcome::FailedNoReplay
        })
    }

    fn bind(&self, outcome: AttemptOutcome) -> AttemptOutcome {
        match (outcome, self.digest) {
            (AttemptOutcome::Failed, Some(digest)) => AttemptOutcome::FailedOn(digest),
            _ => outcome,
        }
    }
}

pub(super) fn run_context(claim: &DueAutomation) -> WorkflowRunContext {
    let mut context = WorkflowRunContext::automation(
        claim.automation.id.clone(),
        claim.scheduled_for,
        claim.retry_attempt,
    );
    // Only canonical journal IDs can name a file. An unrecognised legacy ID
    // still gets a normal, unlinked audit, never a guessed association.
    context.attempt_id = uuid::Uuid::parse_str(&claim.occurrence_id)
        .ok()
        .filter(|id| id.to_string() == claim.occurrence_id);
    context
}

async fn execute_claim(app: AppHandle, claim: DueAutomation, gate: StopGate) -> AttemptOutcome {
    let run_context = run_context(&claim);
    let automation_id = claim.automation.id.clone();
    let workflow_id = claim.automation.workflow_id.clone();
    let scheduled_for = claim.scheduled_for;
    let retry_attempt = claim.retry_attempt;

    let handle = app.clone();
    let load = tokio::task::spawn_blocking(move || {
        let workflow = load_saved_workflow(&handle, &claim.automation.workflow_id)
            .map_err(|error| {
                tracing::warn!(automation_id = %claim.automation.id, %error, "workflow load failed");
                AttemptOutcome::Failed
            })?;
        PreparedWorkflow::check(&claim, workflow)
    });
    let prepared = match load.await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(outcome)) => {
            tracing::warn!(%automation_id, %workflow_id, %scheduled_for, ?retry_attempt, ?outcome,
                "automation skipped before workflow setup");
            return outcome;
        }
        // Losing the worker is not a normal file error or a retry signal.
        Err(error) => {
            tracing::warn!(%automation_id, %workflow_id, %error, "workflow loader interrupted");
            return AttemptOutcome::Indeterminate;
        }
    };

    let checked = match prepared.for_run() {
        Ok(checked) => checked,
        Err(outcome) => return outcome,
    };
    let gate = Arc::new(gate);
    let workflow = &prepared.workflow;
    let run = run_workflow_background(app, checked, None, run_context, || check_stop(&gate)).await;
    let outcome = match run {
        Ok(execution) => {
            let outcome = attempt_outcome(workflow, &execution);
            tracing::info!(
                automation_id = %automation_id,
                workflow_id = %workflow_id,
                scheduled_for = %scheduled_for,
                retry_attempt = ?retry_attempt,
                outcome = ?outcome,
                "automation workflow run finished"
            );
            outcome
        }
        Err(error) => {
            tracing::warn!(
                automation_id = %automation_id,
                workflow_id = %workflow_id,
                scheduled_for = %scheduled_for,
                retry_attempt = ?retry_attempt,
                "automation workflow run failed before execution completed: {}",
                error
            );
            match error {
                VoloError::OutcomeUnknown(_) => AttemptOutcome::Indeterminate,
                VoloError::FailedAfterEffect(_) => AttemptOutcome::FailedNoReplay,
                _ => AttemptOutcome::Failed,
            }
        }
    };
    prepared.bind(outcome)
}

#[cfg(test)]
mod mcp_smoke;
#[cfg(test)]
mod plugin_smoke;
#[cfg(test)]
mod stop_smoke;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;

    use chrono::{DateTime, Duration as ChronoDuration, TimeZone};
    use serde_json::{json, Value};

    use crate::ai::automation::storage::{
        finish_attempt, list_automations, save_automation, scan_due, start_next,
    };
    use crate::ai::automation::{AutomationTrigger, WorkflowAutomation};
    use crate::ai::tool_executor::ToolExecutor;
    use crate::ai::workflow::commands::{history, storage as workflow_storage};
    use crate::ai::workflow::{
        execute_scheduled_workflow, execute_workflow, WorkflowStep, WorkflowToolRunner,
    };
    use crate::error::Result;

    struct SmokeToolExecutor;

    impl ToolExecutor for SmokeToolExecutor {
        fn execute<'a>(
            &'a self,
            name: &'a str,
            args: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
            Box::pin(async move {
                if name == "reject" {
                    return Err(VoloError::Other("rejected".into()));
                }
                Ok(json!({
                    "tool": name,
                    "args": args,
                    "source": "scheduler-smoke"
                }))
            })
        }
    }

    fn test_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "volo-automation-scheduler-smoke-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 18, hour, minute, 0)
            .single()
            .unwrap()
    }

    #[test]
    fn scheduler_tick_is_shorter_than_minimum_user_interval() {
        assert!(SCHEDULER_TICK < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn unusable_ai_answers_stop_the_workflow_without_repeating_the_request() {
        use crate::ai::automation::AutomationRetryPolicy;
        use crate::ai::llm::fixture;
        use AttemptOutcome::{Completed, Failed, FailedNoReplay, Indeterminate};

        let workflow = Workflow {
            id: "wf".into(),
            name: "Summary".into(),
            steps: vec![
                WorkflowStep::Ai {
                    id: "ask".into(),
                    prompt: "private-prompt".into(),
                },
                WorkflowStep::Tool {
                    id: "notify".into(),
                    name: "notification_show".into(),
                    args: json!({}),
                },
            ],
        };
        for (status, body, expected) in [
            (
                "200 OK",
                r#"{"choices":[{"message":{"content":" "}}]}"#,
                FailedNoReplay,
            ),
            (
                "200 OK",
                r#"{"choices":[{"message":{"refusal":"private-refusal"}}]}"#,
                FailedNoReplay,
            ),
            (
                "200 OK",
                r#"{"choices":[{"message":{"tool_calls":[{}],"content":"private-text"}}]}"#,
                FailedNoReplay,
            ),
            (
                "200 OK",
                r#"{"choices":[{"finish_reason":"length","message":{"content":"private-text"}}]}"#,
                FailedNoReplay,
            ),
            (
                "200 OK",
                r#"{"choices":[{"message":{"content":"private-text"}}],"error":"private-error"}"#,
                Indeterminate,
            ),
            ("429 Too Many Requests", "private-error", Failed),
            (
                "200 OK",
                r#"{"choices":[{"message":{"content":"private-text"}}]}"#,
                Completed,
            ),
        ] {
            let dir = test_root();
            let job = WorkflowAutomation {
                id: "job".into(),
                workflow_id: workflow.id.clone(),
                enabled: true,
                trigger: AutomationTrigger::Interval { every_minutes: 15 },
                retry_policy: Some(AutomationRetryPolicy {
                    max_retries: 1,
                    backoff_minutes: 1,
                }),
            };
            save_automation(&dir, job, at(12, 0)).unwrap();
            let now = at(12, 15);
            scan_due(&dir, now, 4).unwrap();
            let claim = start_next(&dir, || now).unwrap().unwrap();
            let (backend, server) = fixture::completion(status, body).await;
            let runner = WorkflowToolRunner::with_backend_timeout(
                &SmokeToolExecutor,
                &backend,
                Duration::from_secs(60),
            );
            let (execution, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    execute_scheduled_workflow(&workflow, Value::Null, &runner, || {
                        std::future::ready(Ok(false))
                    }),
                    server
                )
            })
            .await
            .unwrap();
            let run = execution.unwrap();
            let outcome = attempt_outcome(&workflow, &run);
            assert_eq!(outcome, expected, "{body}");
            assert_eq!(run.steps.len(), if expected == Completed { 2 } else { 1 });
            assert!(run.output.is_none() && run.steps.iter().all(|s| s.output.is_none()));
            let audit = history::build_record_with_context(
                &workflow,
                &run,
                &WorkflowRunContext::automation("job", now, None),
                now,
                now,
                0,
            );
            assert!(!audit.retry_blocked_by_prior_step);
            assert!(!serde_json::to_string(&audit).unwrap().contains("private-"));
            if expected == FailedNoReplay {
                assert_eq!(audit.status, WorkflowExecutionStatus::Failed);
                let detail = audit.error.unwrap();
                assert!(detail.contains("后台 AI") && detail.contains("不自动重试"));
            }
            let retry = expected == Failed;
            assert_eq!(
                finish_attempt(&dir, &claim, outcome, now)
                    .unwrap()
                    .is_some(),
                retry
            );
            assert_eq!(scan_due(&dir, at(12, 16), 4).unwrap(), usize::from(retry));
            scan_due(&dir, at(12, 30), 4).unwrap();
            let next = start_next(&dir, || at(12, 30)).unwrap().unwrap();
            assert_eq!(next.scheduled_for, at(12, 30));
            assert!(next.retry_attempt.is_none());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn invalid_binding_fails_this_occurrence_without_retrying() {
        use crate::ai::automation::{storage::list_attempts, AutomationRetryPolicy};

        let dir = test_root();
        let job = WorkflowAutomation {
            id: "job".into(),
            workflow_id: "wf".into(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 15 },
            retry_policy: Some(AutomationRetryPolicy {
                max_retries: 2,
                backoff_minutes: 1,
            }),
        };
        save_automation(&dir, job, at(12, 0)).unwrap();
        let definition = |body: &str| {
            serde_json::from_value(json!({
                "id":"wf", "name":"draft","steps":[
                    {"id":"send","type":"tool","name":"mcp__demo__post"},
                    {"id":"copy","type":"tool","name":"notification_show","args":{"body":body}}
                ]
            }))
            .unwrap()
        };
        let now = at(12, 15);
        scan_due(&dir, now, 4).unwrap();
        let claim = start_next(&dir, || now).unwrap().unwrap();
        let prepared = PreparedWorkflow::check(&claim, definition("${steps.copy}")).unwrap();
        let Err(outcome) = prepared.for_run() else {
            panic!("invalid workflow admitted")
        };
        assert_eq!(outcome, AttemptOutcome::FailedNoReplay);
        assert!(finish_attempt(&dir, &claim, outcome, now)
            .unwrap()
            .is_none());
        let page = serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
        assert_eq!(page["items"][0]["status"], "failed");
        assert_eq!(scan_due(&dir, at(12, 16), 4).unwrap(), 0);
        scan_due(&dir, at(12, 30), 4).unwrap();
        let next = start_next(&dir, || at(12, 30)).unwrap().unwrap();
        assert!(next.retry_attempt.is_none());
        let repaired = PreparedWorkflow::check(&next, definition("${steps.send}")).unwrap();
        assert!(repaired.for_run().is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retry_checks_the_loaded_steps_even_if_the_file_changes_before_finish() {
        use crate::ai::automation::{storage::list_attempts, AutomationRetryPolicy};

        let root = test_root();
        let workflows = root.join("workflows");
        let dir = root.join("automations");
        let mut workflow = Workflow {
            id: "recipe".into(),
            name: "First".into(),
            steps: vec![
                WorkflowStep::Tool {
                    id: "read".into(),
                    name: "reject".into(),
                    args: json!({"nested": {"path": "private-input"}}),
                },
                WorkflowStep::Ai {
                    id: "ask".into(),
                    prompt: "private-prompt".into(),
                },
            ],
        };
        workflow_storage::save_workflow(&workflows, &workflow).unwrap();
        save_automation(
            &dir,
            WorkflowAutomation {
                id: "job".into(),
                workflow_id: workflow.id.clone(),
                enabled: true,
                trigger: AutomationTrigger::Interval { every_minutes: 15 },
                retry_policy: Some(AutomationRetryPolicy {
                    max_retries: 2,
                    backoff_minutes: 1,
                }),
            },
            at(12, 0),
        )
        .unwrap();
        let due = |minute| {
            let now = at(12, minute);
            scan_due(&dir, now, 4).unwrap();
            start_next(&dir, || now).unwrap().unwrap()
        };
        let load = |claim: &DueAutomation| {
            let saved =
                workflow_storage::load_workflow(&workflows, &claim.automation.workflow_id).unwrap();
            PreparedWorkflow::check(claim, saved)
        };
        let first = due(15);
        let prepared = load(&first).unwrap();
        let runner = WorkflowToolRunner::new(&SmokeToolExecutor);
        let run = execute_scheduled_workflow(&prepared.workflow, Value::Null, &runner, || async {
            Ok(false)
        })
        .await
        .unwrap();
        let outcome = prepared.bind(attempt_outcome(&prepared.workflow, &run));
        assert!(matches!(outcome, AttemptOutcome::FailedOn(_)));
        for terminal in [
            AttemptOutcome::Indeterminate,
            AttemptOutcome::FailedNoReplay,
            AttemptOutcome::Stopped,
            AttemptOutcome::Completed,
        ] {
            assert_eq!(prepared.bind(terminal), terminal);
        }
        // Replace the recipe before committing the failure. Bind the loaded
        // copy, not the newly saved file or the next attempt's first read.
        let mut changed = workflow.clone();
        changed.steps = vec![WorkflowStep::Tool {
            id: "send".into(),
            name: "notification_show".into(),
            args: json!({}),
        }];
        workflow_storage::save_workflow(&workflows, &changed).unwrap();
        finish_attempt(&dir, &first, outcome, at(12, 15)).unwrap();
        let retry = due(16);
        assert!(matches!(load(&retry), Err(AttemptOutcome::WorkflowChanged)));
        workflow.name = "Renamed".into();
        workflow_storage::save_workflow(&workflows, &workflow).unwrap();
        let renamed = load(&retry).unwrap();
        assert_eq!(renamed.digest, prepared.digest);

        // A temporary load failure must carry the binding to the final retry.
        workflow_storage::delete_workflow(&workflows, &workflow.id).unwrap();
        finish_attempt(&dir, &retry, AttemptOutcome::Failed, at(12, 16)).unwrap();
        workflow_storage::save_workflow(&workflows, &changed).unwrap();
        let last = due(17);
        assert_eq!(last.retry_attempt, Some(2));
        assert_eq!(last.scheduled_for, first.scheduled_for);
        assert!(PreparedWorkflow::check(&last, workflow.clone()).is_ok());
        for index in 0..3 {
            let mut other = workflow.clone();
            match index {
                0 => other.steps.reverse(),
                1 => {
                    if let WorkflowStep::Ai { prompt, .. } = &mut other.steps[1] {
                        prompt.push('!');
                    }
                }
                _ => {
                    if let WorkflowStep::Tool { args, .. } = &mut other.steps[0] {
                        args["nested"]["path"] = json!("different");
                    }
                }
            }
            assert!(matches!(
                PreparedWorkflow::check(&last, other),
                Err(AttemptOutcome::WorkflowChanged)
            ));
        }
        let Err(skipped) = load(&last) else {
            panic!("replacement must not run")
        };
        assert_eq!(skipped, AttemptOutcome::WorkflowChanged);
        assert!(finish_attempt(&dir, &last, skipped, at(12, 17))
            .unwrap()
            .is_none());
        let page = serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
        assert_eq!(page["items"][0]["status"], "cancelled");
        assert_eq!(page["items"][0]["workflowChanged"], true);
        for private in ["private-input", "private-prompt", "digest", "Digest"] {
            assert!(!page.to_string().contains(private));
        }
        let next = due(30);
        assert_eq!(next.retry_attempt, None);
        assert_eq!(load(&next).unwrap().workflow, changed);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn partial_file_write_never_replays_but_open_failure_remains_retryable() {
        use crate::ai::automation::{storage::list_attempts, AutomationRetryPolicy};
        use crate::ai::tools::write_opened_file;
        use AttemptOutcome::{Completed, Failed, Indeterminate};

        // A bounded slice accepts the first n bytes, then write_all reports
        // WriteZero. None means no file was opened in the first place.
        struct Export(Option<usize>);
        impl ToolExecutor for Export {
            fn execute<'a>(
                &'a self,
                name: &'a str,
                args: Value,
            ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
                Box::pin(async move {
                    assert_eq!(name, "fs_write");
                    let content = args["content"].as_str().unwrap();
                    let mut bytes = [0u8; 32];
                    let opened = self
                        .0
                        .map(|n| &mut bytes[..n])
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound));
                    let result = write_opened_file(opened, content);
                    if let Some(capacity) = self.0 {
                        let n = capacity.min(content.len());
                        assert_eq!(&bytes[..n], &content.as_bytes()[..n]);
                    }
                    if let Ok(value) = &result {
                        assert_eq!(value, &json!(format!("写入 {} 字节", content.len())));
                    }
                    result
                })
            }
        }

        let workflow = Workflow {
            id: "wf".into(),
            name: "Export".into(),
            steps: vec![WorkflowStep::Tool {
                id: "save".into(),
                name: "fs_write".into(),
                args: json!({"path":"private-path", "content":"报告-private-payload"}),
            }],
        };
        for (capacity, expected) in [
            (None, Failed),
            (Some(0), Indeterminate),
            (Some(4), Indeterminate),
            (Some(32), Completed),
        ] {
            let dir = test_root();
            let job = WorkflowAutomation {
                id: "job".into(),
                workflow_id: workflow.id.clone(),
                enabled: true,
                trigger: AutomationTrigger::Interval { every_minutes: 15 },
                retry_policy: Some(AutomationRetryPolicy {
                    max_retries: 1,
                    backoff_minutes: 1,
                }),
            };
            save_automation(&dir, job, at(12, 0)).unwrap();
            let now = at(12, 15);
            scan_due(&dir, now, 4).unwrap();
            let claim = start_next(&dir, || now).unwrap().unwrap();
            let writer = Export(capacity);
            let runner = WorkflowToolRunner::new(&writer);
            let run = execute_scheduled_workflow(&workflow, Value::Null, &runner, || {
                std::future::ready(Ok(false))
            })
            .await
            .unwrap();
            let outcome = attempt_outcome(&workflow, &run);
            assert_eq!(outcome, expected);
            assert!(!serde_json::to_string(&run).unwrap().contains("private-"));
            let retry = expected == Failed;
            assert_eq!(
                finish_attempt(&dir, &claim, outcome, now)
                    .unwrap()
                    .is_some(),
                retry
            );
            let page =
                serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
            assert_eq!(page["hasUnknown"], expected == Indeterminate);
            let due = at(12, 16);
            scan_due(&dir, due, 4).unwrap();
            let next = start_next(&dir, || due).unwrap();
            assert_eq!(next.is_some(), retry);
            if let Some(next) = next {
                assert_eq!(next.retry_attempt, Some(1));
                finish_attempt(&dir, &next, Completed, due).unwrap();
            }
            scan_due(&dir, at(12, 30), 4).unwrap();
            let next = start_next(&dir, || at(12, 30)).unwrap().unwrap();
            assert_eq!(next.scheduled_for, at(12, 30));
            assert!(next.retry_attempt.is_none());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn failure_after_an_effect_stays_failed_but_never_replays_the_prefix() {
        use crate::ai::automation::{storage::list_attempts, AutomationRetryPolicy};

        let tool = |name: &str| WorkflowStep::Tool {
            id: name.into(),
            name: name.into(),
            args: json!({}),
        };
        for (prefix, retry) in [
            (None, true),
            (Some("fs_read"), true),
            (Some("notification_show"), false),
        ] {
            let dir = test_root();
            let workflow = Workflow {
                id: "wf".into(),
                name: "Retry guard".into(),
                steps: prefix.into_iter().chain(["reject"]).map(tool).collect(),
            };
            let job = WorkflowAutomation {
                id: "job".into(),
                workflow_id: workflow.id.clone(),
                enabled: true,
                trigger: AutomationTrigger::Interval { every_minutes: 15 },
                retry_policy: Some(AutomationRetryPolicy {
                    max_retries: 1,
                    backoff_minutes: 1,
                }),
            };
            save_automation(&dir, job, at(12, 0)).unwrap();
            let now = at(12, 15);
            scan_due(&dir, now, 4).unwrap();
            let claim = start_next(&dir, || now).unwrap().unwrap();
            let runner = WorkflowToolRunner::new(&SmokeToolExecutor);
            let execution = execute_scheduled_workflow(&workflow, Value::Null, &runner, || {
                std::future::ready(Ok(false))
            })
            .await
            .unwrap();
            assert!(execution.steps.iter().all(|s| s.output.is_none()));
            let outcome = attempt_outcome(&workflow, &execution);
            assert_eq!(
                finish_attempt(&dir, &claim, outcome, now)
                    .unwrap()
                    .is_some(),
                retry
            );
            let page =
                serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
            let items = page["items"].as_array().unwrap();
            assert_eq!(items.len(), 1 + usize::from(retry));
            let failed = items
                .iter()
                .find(|row| row["id"] == claim.occurrence_id)
                .unwrap();
            assert_eq!(failed["status"], "failed");
            if retry {
                assert_eq!(items[0]["status"], "pending");
                assert_eq!(items[0]["attempt"], 1);
            }
            assert_eq!(page["hasUnknown"], false);

            let record = history::build_record_with_context(
                &workflow,
                &execution,
                &WorkflowRunContext::automation("job", now, None),
                now,
                now,
                0,
            );
            let encoded = serde_json::to_value(record).unwrap();
            assert_eq!(encoded.get("retryBlockedByPriorStep").is_some(), !retry);
            assert!(encoded["steps"][0].get("output").is_none());
            assert!(
                !history::build_record(&workflow, &execution, now, now, 0)
                    .retry_blocked_by_prior_step
            );

            assert_eq!(scan_due(&dir, at(12, 16), 4).unwrap(), usize::from(retry));
            // Even when the optional retry isn't taken, the next slot is independent.
            scan_due(&dir, at(12, 30), 4).unwrap();
            let next = start_next(&dir, || at(12, 30)).unwrap().unwrap();
            assert_eq!(next.scheduled_for, at(12, 30));
            assert_eq!(next.retry_attempt, None);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn scheduled_workflow_smoke_claims_executes_tool_and_records_history() {
        let root = test_root();
        let automations_dir = root.join("automations");
        let workflows_dir = root.join("workflows");
        let runs_dir = root.join("workflow-runs");

        let workflow = Workflow {
            id: "scheduled-smoke".to_string(),
            name: "Scheduled Smoke".to_string(),
            steps: vec![WorkflowStep::Tool {
                id: "echo".to_string(),
                name: "smoke_echo".to_string(),
                args: json!({ "scheduled": true }),
            }],
        };
        workflow_storage::save_workflow(&workflows_dir, &workflow).unwrap();

        let automation = WorkflowAutomation {
            id: "scheduled-smoke-job".to_string(),
            workflow_id: workflow.id.clone(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 15 },
            retry_policy: None,
        };
        save_automation(&automations_dir, automation, at(12, 0)).unwrap();

        assert_eq!(scan_due(&automations_dir, at(12, 15), 4).unwrap(), 1);
        let claim = start_next(&automations_dir, || at(12, 15))
            .unwrap()
            .unwrap();
        assert_eq!(claim.automation.workflow_id, workflow.id);
        assert_eq!(claim.scheduled_for, at(12, 15));

        let persisted =
            workflow_storage::load_workflow(&workflows_dir, &claim.automation.workflow_id).unwrap();
        let executor = SmokeToolExecutor;
        let runner = WorkflowToolRunner::new(&executor);
        let execution = execute_workflow(&persisted, Value::Null, &runner)
            .await
            .unwrap();

        assert_eq!(execution.status, WorkflowExecutionStatus::Completed);
        assert_eq!(
            execution.output,
            Some(json!({
                "tool": "smoke_echo",
                "args": { "scheduled": true },
                "source": "scheduler-smoke"
            }))
        );

        let finished_at = claim.scheduled_for + ChronoDuration::milliseconds(5);
        let record = history::build_record_with_context(
            &persisted,
            &execution,
            &history::WorkflowRunContext::automation(
                claim.automation.id.clone(),
                claim.scheduled_for,
                claim.retry_attempt,
            ),
            claim.scheduled_for,
            finished_at,
            5,
        );
        history::record_run(&runs_dir, &record).unwrap();

        let runs = history::list_runs(&runs_dir, Some(&persisted.id)).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].workflow_id, persisted.id);
        assert_eq!(runs[0].source, history::WorkflowRunSource::Automation);
        assert_eq!(
            runs[0].automation_id.as_deref(),
            Some("scheduled-smoke-job")
        );
        assert_eq!(
            runs[0].scheduled_for.as_deref(),
            Some("2026-09-18T12:15:00.000Z")
        );
        assert_eq!(runs[0].retry_attempt, None);
        assert_eq!(runs[0].status, WorkflowExecutionStatus::Completed);
        assert_eq!(runs[0].steps.len(), 1);
        assert_eq!(runs[0].steps[0].step_id, "echo");

        finish_attempt(
            &automations_dir,
            &claim,
            attempt_outcome(&persisted, &execution),
            at(12, 15),
        )
        .unwrap();
        let records = list_automations(&automations_dir).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].parsed_next_run().unwrap(), Some(at(12, 30)));
        assert!(start_next(&automations_dir, || at(12, 15))
            .unwrap()
            .is_none());

        fs::remove_dir_all(root).unwrap();
    }
}
