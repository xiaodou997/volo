use super::*;
use crate::ai::automation::{scheduler, storage::*, AutomationRetryPolicy, AutomationTrigger};
use crate::ai::workflow::{Workflow, WorkflowExecution, WorkflowStep, WorkflowStepExecution};
use chrono::{Duration, TimeZone};
use serde_json::json;
use std::fs;

fn fixture() -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("volo-audit-{}", uuid::Uuid::new_v4()));
    (root.join("plans"), root.join("runs"), root)
}

fn admit(dir: &Path, retry: bool) -> DueAutomation {
    let start = Utc.with_ymd_and_hms(2027, 1, 2, 12, 0, 0).unwrap();
    let due = start + Duration::minutes(15);
    save_automation(
        dir,
        WorkflowAutomation {
            id: "job".into(),
            workflow_id: "wf".into(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 15 },
            retry_policy: Some(AutomationRetryPolicy {
                max_retries: 1,
                backoff_minutes: 1,
            }),
        },
        start,
    )
    .unwrap();
    scan_due(dir, due, 4).unwrap();
    let claim = start_next(dir, || due).unwrap().unwrap();
    if !retry {
        return claim;
    }
    finish_attempt(dir, &claim, AttemptOutcome::Failed, due).unwrap();
    start_next(dir, || due + Duration::minutes(1))
        .unwrap()
        .unwrap()
}

fn audit(claim: &DueAutomation) -> history::WorkflowRunRecord {
    let wf = Workflow {
        id: "wf".into(),
        name: "Example".into(),
        steps: vec![WorkflowStep::Tool {
            id: "read".into(),
            name: "fs_read".into(),
            args: json!({}),
        }],
    };
    let run = WorkflowExecution {
        workflow_id: "wf".into(),
        status: WorkflowExecutionStatus::Completed,
        failed_after_effect: false,
        steps: vec![WorkflowStepExecution {
            step_id: "read".into(),
            status: WorkflowStepStatus::Completed,
            output: None,
            error: None,
        }],
        output: None,
        error: None,
    };
    let now = claim.scheduled_for + Duration::minutes(1);
    history::build_record_with_context(&wf, &run, &scheduler::run_context(claim), now, now, 7)
}

#[test]
fn exact_audit_survives_the_recent_cap_without_resolving_an_unknown_outcome() {
    let (plans, runs, root) = fixture();
    let claim = admit(&plans, false);
    let id = &claim.occurrence_id;
    let first = audit(&claim);
    history::record_run(&runs, &first).unwrap();
    assert!(read_audit(&plans, &runs, "job", id).unwrap().is_none()); // still running
    reconcile_abandoned(&plans, std::slice::from_ref(id)).unwrap();
    let unknown =
        || serde_json::to_value(list_attempts(&plans, Some("job"), None, true).unwrap()).unwrap();
    let before = unknown();
    assert_eq!(before["items"][0]["status"], "indeterminate");
    let mut later = first.clone();
    later.started_at = "2027-01-03T00:00:00.000Z".into();
    for n in 0..100 {
        later.id = format!("other-{n}");
        history::record_run(&runs, &later).unwrap();
    }
    let recent = history::list_runs(&runs, None).unwrap();
    assert_eq!(recent.len(), 100);
    assert!(!recent.contains(&first));
    let detail = read_audit(&plans, &runs, "job", id).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(detail).unwrap(),
        json!({
            "attemptId": id, "startedAt":first.started_at, "durationMs":7,
            "status":"completed", "completedSteps":1, "interruptedStep":null
        })
    );
    assert_eq!(unknown(), before);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_single_legacy_match_may_belong_to_a_recreated_plan() {
    for retry in [false, true] {
        let (plans, runs, root) = fixture();
        let a = admit(&plans, retry);
        reconcile_abandoned(&plans, std::slice::from_ref(&a.occurrence_id)).unwrap();
        delete_automation(&plans, "job").unwrap();
        let b = admit(&plans, retry); // controlled clock: same UTC slot
        assert_ne!(a.generation, b.generation);
        assert_ne!(a.occurrence_id, b.occurrence_id);
        assert_eq!(a.scheduled_for, b.scheduled_for);
        assert_eq!(a.retry_attempt, b.retry_attempt);
        finish_attempt(
            &plans,
            &b,
            AttemptOutcome::Completed,
            b.scheduled_for + Duration::minutes(1),
        )
        .unwrap();
        let exact = audit(&b);
        let mut legacy = exact.clone();
        legacy.id = "1798892160000-abcdef01".into();
        history::record_run(&runs, &legacy).unwrap();
        let read = |c: &DueAutomation| read_audit(&plans, &runs, "job", &c.occurrence_id).unwrap();
        assert_eq!(history::list_runs(&runs, None).unwrap(), vec![legacy]);
        assert!(read(&a).is_none() && read(&b).is_none());
        history::record_run(&runs, &exact).unwrap();
        assert!(read(&a).is_none());
        assert_eq!(read(&b).unwrap().attempt_id, b.occurrence_id);
        let page = serde_json::to_value(list_attempts(&plans, None, None, true).unwrap()).unwrap();
        assert_eq!(page["items"][0]["id"], a.occurrence_id);
        assert_eq!(page["items"][0]["status"], "indeterminate");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn reject_mismatched_or_unreadable_audits_and_project_only_safe_fields() {
    let (plans, runs, root) = fixture();
    let claim = admit(&plans, true);
    finish_attempt(
        &plans,
        &claim,
        AttemptOutcome::FailedNoReplay,
        claim.scheduled_for + Duration::minutes(1),
    )
    .unwrap();
    let id = &claim.occurrence_id;
    let mut run = audit(&claim);
    run.status = WorkflowExecutionStatus::Failed;
    run.steps[0].status = WorkflowStepStatus::Failed;
    run.error = Some("private text".into());
    run.steps[0].error = run.error.clone();
    history::record_run(&runs, &run).unwrap();
    let read = || read_audit(&plans, &runs, "job", id);
    let value = serde_json::to_value(read().unwrap().unwrap()).unwrap();
    assert_eq!(value["interruptedStep"], "failed");
    assert_eq!(value["completedSteps"], 0);
    assert!(!value.to_string().contains("private"));
    assert!(read_audit(&plans, &runs, "other", id).unwrap().is_none());
    assert!(read_audit(&plans, &runs, "job", "../other")
        .unwrap()
        .is_none());
    let path = runs.join(format!("{}.json", run.id));
    for (key, wrong) in [
        ("status", json!("completed")),
        ("source", json!("manual")),
        ("id", json!("other")),
        ("workflowId", json!("other")),
        ("automationId", json!("other")),
        ("retryAttempt", json!(2)),
        ("scheduledFor", json!("different")),
        ("startedAt", json!("bad")),
    ] {
        let mut v = serde_json::to_value(&run).unwrap();
        v[key] = wrong;
        fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(read().unwrap().is_none(), "{key}");
    }
    fs::write(&path, b"{").unwrap();
    assert!(read().is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_stopped_run_keeps_its_audit_after_deletion_and_read_never_creates_a_store() {
    let (plans, runs, root) = fixture();
    let claim = admit(&plans, false);
    let id = &claim.occurrence_id;
    let mut run = audit(&claim);
    run.status = WorkflowExecutionStatus::Stopped;
    run.steps.clear();
    history::record_run(&runs, &run).unwrap();
    assert!(request_stop(&plans, "job", id).unwrap());
    finish_attempt(&plans, &claim, AttemptOutcome::Stopped, claim.scheduled_for).unwrap();
    delete_automation(&plans, "job").unwrap();
    let detail = read_audit(&plans, &runs, "job", id).unwrap().unwrap();
    assert_eq!(detail.status, WorkflowExecutionStatus::Stopped);
    assert_eq!(detail.completed_steps, 0);
    assert!(detail.interrupted_step.is_none());
    let empty = root.join("absent");
    assert!(read_audit(&empty, &runs, "job", id).is_err());
    assert!(!empty.exists());
    fs::remove_dir_all(root).unwrap();
}
