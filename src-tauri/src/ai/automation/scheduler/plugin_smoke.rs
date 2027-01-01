//! Real QuickJS, workflow runner and SQLite attempts. Only the host is simulated.
use super::*;
use crate::ai::automation::{
    storage::{finish_attempt, save_automation, scan_due, start_next},
    AutomationRetryPolicy, AutomationTrigger, WorkflowAutomation,
};
use crate::ai::plugin_headless::{execute_source_with_test_host, HeadlessHost};
use crate::ai::tool_executor::ToolExecutor;
use crate::ai::workflow::{commands::history, execute_workflow, WorkflowStep, WorkflowToolRunner};
use crate::error::Result;
use chrono::TimeZone;
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Default)]
struct Host(AtomicUsize);

impl HeadlessHost for Host {
    fn call(&self, method: &str, args: Value) -> Result<Value> {
        match method {
            "db.get" => return Ok(Value::Null),
            "db.remove" if args["id"] == "deny" => {
                return Err(VoloError::PermissionDenied("denied".into()));
            }
            "db.put" | "db.remove" | "clipboard.writeText" | "notification.show" => (),
            _ => panic!("unexpected host method: {method}"),
        }
        self.0.fetch_add(1, Ordering::SeqCst);
        if args["text"] == "lost" {
            return Err(VoloError::OutcomeUnknown("lost receipt".into()));
        }
        Ok(Value::Null)
    }
}

struct Plugin {
    source: String,
    host: Arc<Host>,
}

impl ToolExecutor for Plugin {
    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(execute_source_with_test_host(
            &self.source,
            args,
            Duration::from_secs(2),
            self.host.clone(),
        ))
    }
}

#[tokio::test]
async fn failed_plugin_with_an_acknowledged_write_skips_only_the_retry() {
    let dir = std::env::temp_dir().join(format!("volo-plugin-{}", uuid::Uuid::new_v4()));
    let at = |minute| Utc.with_ymd_and_hms(2026, 9, 18, 12, minute, 0).unwrap();
    let workflow = Workflow {
        id: "wf".into(),
        name: "Plugin".into(),
        steps: vec![WorkflowStep::Tool {
            id: "first".into(),
            name: "plugin__fixture__tool__notify".into(),
            args: json!({}),
        }],
    };
    let plugin = Plugin {
        source: r#"rubick.tool.onInvoke(async () => {
          await rubick.notification.show("private");
          throw Error("private");
        });"#
            .into(),
        host: Arc::default(),
    };
    let runner = WorkflowToolRunner::new(&plugin);
    save_automation(
        &dir,
        WorkflowAutomation {
            id: "job".into(),
            workflow_id: workflow.id.clone(),
            enabled: true,
            trigger: AutomationTrigger::Interval { every_minutes: 15 },
            retry_policy: Some(AutomationRetryPolicy {
                max_retries: 1,
                backoff_minutes: 1,
            }),
        },
        at(0),
    )
    .unwrap();
    for minute in [15, 16, 30] {
        let now = at(minute);
        scan_due(&dir, now, 4).unwrap();
        let claim = start_next(&dir, || now).unwrap();
        if minute == 16 {
            assert!(claim.is_none());
            continue;
        }
        let claim = claim.unwrap();
        assert_eq!(claim.scheduled_for, now);
        assert!(claim.retry_attempt.is_none());
        let run = execute_workflow(&workflow, Value::Null, &runner)
            .await
            .unwrap();
        let encoded = serde_json::to_value(&run).unwrap();
        let restored = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            attempt_outcome(&workflow, &restored),
            AttemptOutcome::FailedNoReplay
        );
        let audit = history::build_record_with_context(
            &workflow,
            &run,
            &WorkflowRunContext::automation("job", now, None),
            now,
            now,
            0,
        );
        assert_eq!(audit.status, WorkflowExecutionStatus::Failed);
        assert!(!audit.retry_blocked_by_prior_step);
        assert!(audit.steps[0]
            .error
            .as_ref()
            .unwrap()
            .contains("不自动重试"));
        assert!(!serde_json::to_string(&audit).unwrap().contains("private"));
        assert!(
            finish_attempt(&dir, &claim, attempt_outcome(&workflow, &run), now)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(plugin.host.0.load(Ordering::SeqCst), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn host_receipts_survive_later_errors_and_only_unknown_overrides_success() {
    for body in [
        "await rubick.db.put('k', 1); await rubick.db.get('k'); throw Error('fail')",
        "await rubick.storage.set('k', 1); return 1n",
        "await rubick.db.remove('k'); await rubick.db.remove('deny')",
        "await rubick.clipboard.writeText('k'); return new Promise(() => {})",
    ] {
        let source = format!("rubick.tool.onInvoke(async () => {{ {body} }});");
        let result = run_script(&source, 1).await;
        assert!(
            matches!(result, Err(VoloError::FailedAfterEffect(_))),
            "{body}"
        );
    }
    let initialization = "rubick.notification.show('test'); throw Error('before register')";
    assert!(matches!(
        run_script(initialization, 1).await,
        Err(VoloError::FailedAfterEffect(_))
    ));
    let unknown = r#"rubick.tool.onInvoke(async () => {
        await rubick.db.put("k", 1);
        try { await rubick.clipboard.writeText("lost") } catch (_) {}
        try { await rubick.notification.show("blocked") } catch (_) {}
        return true;
    });"#;
    assert!(matches!(
        run_script(unknown, 2).await,
        Err(VoloError::OutcomeUnknown(_))
    ));
    let handled = r#"rubick.tool.onInvoke(async () => {
        await rubick.storage.remove("k");
        try { await rubick.db.remove("deny") } catch (_) {}
        return true;
    });"#;
    assert_eq!(run_script(handled, 1).await.unwrap(), json!(true));
    for body in [
        "await rubick.db.remove('deny')",
        "await rubick.db.get('k'); throw Error('read')",
        "throw Error('插件已提交部分操作，随后执行失败。为避免重复，本次不自动重试。')",
    ] {
        let source = format!("rubick.tool.onInvoke(async () => {{ {body} }});");
        assert!(matches!(
            run_script(&source, 0).await,
            Err(VoloError::Other(_))
        ));
    }
}

async fn run_script(source: &str, writes: usize) -> Result<Value> {
    let host = Arc::new(Host::default());
    let result =
        execute_source_with_test_host(source, json!({}), Duration::from_secs(2), host.clone())
            .await;
    assert_eq!(host.0.load(Ordering::SeqCst), writes, "{source}");
    result
}
