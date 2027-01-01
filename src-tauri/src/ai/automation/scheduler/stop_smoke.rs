//! Stop a real workflow between steps using a second SQLite connection.
//! Only external calls are simulated. No sleep-based race assumptions.
use super::*;
use crate::ai::automation::storage::{
    admit_next, finish_attempt, list_attempts, request_stop, save_automation, scan_due, start_next,
};
use crate::ai::automation::{AutomationRetryPolicy, AutomationTrigger, WorkflowAutomation};
use crate::ai::tool_executor::ToolExecutor;
use crate::ai::workflow::commands::history;
use crate::ai::workflow::{execute_scheduled_workflow, WorkflowStep, WorkflowToolRunner};
use crate::error::Result;
use chrono::{Duration as ChronoDuration, TimeZone};
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

struct PausedTool {
    calls: AtomicUsize,
    entered: Notify,
    release: Notify,
    mode: &'static str,
}

impl ToolExecutor for PausedTool {
    fn execute<'a>(
        &'a self,
        _: &'a str,
        _: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.notify_one();
                self.release.notified().await;
                match self.mode {
                    "failed" => return Err(VoloError::Other("rejected".into())),
                    "lost" => return Err(VoloError::OutcomeUnknown("lost".into())),
                    _ => {}
                }
            }
            Ok(json!("private-step-output"))
        })
    }
}

#[tokio::test]
async fn stop_waits_for_the_admitted_step_and_preserves_its_outcome() {
    use WorkflowExecutionStatus::*;
    for (mode, expected, calls) in [
        ("normal", Completed, 2),
        ("before", Stopped, 0),
        ("during", Stopped, 1),
        ("last", Completed, 1),
        ("failed", Failed, 1),
        ("lost", Indeterminate, 1),
        ("gate_error", Indeterminate, 0),
    ] {
        let dir = std::env::temp_dir().join(format!("volo-stop-{}", uuid::Uuid::new_v4()));
        let now = Utc.with_ymd_and_hms(2026, 9, 18, 12, 15, 0).unwrap();
        let workflow = Workflow {
            id: "wf".into(),
            name: "stop".into(),
            steps: ["first", "second"]
                .into_iter()
                .take(if mode == "last" { 1 } else { 2 })
                .map(|id| WorkflowStep::Tool {
                    id: id.into(),
                    name: "fs_read".into(),
                    args: json!({}),
                })
                .collect(),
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
        save_automation(&dir, job, now - ChronoDuration::minutes(15)).unwrap();
        scan_due(&dir, now, 4).unwrap();
        let (claim, gate) = admit_next(&dir, || now).unwrap().unwrap();
        let gate = Arc::new(gate);
        let tool = PausedTool {
            calls: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
            mode,
        };
        let runner = WorkflowToolRunner::new(&tool);
        let id = &claim.occurrence_id;
        if mode == "before" {
            assert!(request_stop(&dir, "job", id).unwrap());
        }
        let run = execute_scheduled_workflow(&workflow, Value::Null, &runner, || async {
            if mode == "gate_error" {
                return Err(VoloError::Other("fixture".into()));
            }
            check_stop(&gate).await
        });
        let stop = async {
            if mode != "before" && mode != "gate_error" {
                tool.entered.notified().await;
                if mode != "normal" {
                    assert!(request_stop(&dir, "job", id).unwrap());
                }
                tool.release.notify_one();
            }
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, stop) })
                .await
                .unwrap();
        drop(gate);
        let execution = result.unwrap();
        assert_eq!(tool.calls.load(Ordering::SeqCst), calls, "{mode}");
        assert_eq!(execution.status, expected, "{mode}");
        assert_eq!(execution.steps.len(), calls);
        assert!(execution.output.is_none());
        assert!(execution.steps.iter().all(|step| step.output.is_none()));
        let audit = history::build_record_with_context(
            &workflow,
            &execution,
            &WorkflowRunContext::automation("job", now, None),
            now,
            now,
            0,
        );
        assert!(!serde_json::to_string(&audit)
            .unwrap()
            .contains("private-step-output"));
        let runs = dir.join("runs");
        history::record_run(&runs, &audit).unwrap();
        assert_eq!(history::list_runs(&runs, None).unwrap(), vec![audit]);
        let outcome = attempt_outcome(&workflow, &execution);
        assert!(finish_attempt(&dir, &claim, outcome, now)
            .unwrap()
            .is_none());
        assert!(!request_stop(&dir, "job", id).unwrap());
        let page = serde_json::to_value(list_attempts(&dir, None, None, false).unwrap()).unwrap();
        let row = &page["items"][0];
        let status = match expected {
            Stopped => "cancelled",
            Completed => "completed",
            Failed => "failed",
            Indeterminate => "indeterminate",
        };
        assert_eq!(row["status"], status);
        assert_eq!(
            row.get("stopRequested").is_some(),
            !matches!(mode, "normal" | "gate_error")
        );
        assert_eq!(
            scan_due(&dir, now + ChronoDuration::minutes(1), 4).unwrap(),
            0
        );
        let regular = now + ChronoDuration::minutes(15);
        assert_eq!(scan_due(&dir, regular, 4).unwrap(), 1);
        assert!(start_next(&dir, || regular)
            .unwrap()
            .unwrap()
            .retry_attempt
            .is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
