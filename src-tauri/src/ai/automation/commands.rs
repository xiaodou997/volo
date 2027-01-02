use std::path::{Path, PathBuf};

use chrono::Utc;
use tauri::{AppHandle, Manager};

use crate::ai::tools::ToolRegistry;
use crate::ai::workflow::commands::{history, storage as workflows};
use crate::ai::workflow::{WorkflowExecutionStatus, WorkflowStepStatus};
use crate::core::capability::{capability_meta, RiskLevel};
use crate::core::permission::{enforce_background, PermissionEngine};
use crate::error::{Result, VoloError};

use super::{dispatch::blocking, preflight, storage, WorkflowAutomation};

fn normalize_background_resource(
    capability: &str,
    resource: Option<String>,
) -> Result<Option<String>> {
    let resource = resource.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });

    if capability == "fs.read" {
        let path = resource.as_deref().ok_or_else(|| {
            VoloError::Other(
                "Background fs.read grant requires an exact filesystem resource".to_string(),
            )
        })?;
        let resolved = crate::api::fs::canonicalize_creation_plugin_path(path)?;
        return Ok(Some(resolved.to_string_lossy().into_owned()));
    }

    if matches!(capability, "fs.write" | "shell.open") {
        let value = resource.as_deref().ok_or_else(|| {
            VoloError::Other(format!(
                "Background {} grant requires an exact resource",
                capability
            ))
        })?;
        return Ok(Some(ToolRegistry::expand_tilde(value)));
    }

    if let Some(tool_name) = capability.strip_prefix("mcp.call:") {
        let resource = resource.unwrap_or_else(|| tool_name.to_string());
        if resource != tool_name {
            return Err(VoloError::Other(format!(
                "MCP background grant resource must match capability tool '{}'",
                tool_name
            )));
        }
        return Ok(Some(resource));
    }

    Ok(resource)
}

#[tauri::command]
pub async fn automation_list(app: AppHandle) -> Result<Vec<storage::EditorRecord>> {
    let dir = storage::automations_dir(&app)?;
    blocking(move || storage::list_for_editor(&dir)).await
}

#[tauri::command]
pub async fn automation_attempts(
    app: AppHandle,
    automation_id: Option<String>,
    before: Option<String>,
    unknown_only: bool,
) -> Result<storage::AttemptPage> {
    let dir = storage::automations_dir(&app)?;
    blocking(move || {
        storage::list_attempts(
            &dir,
            automation_id.as_deref(),
            before.as_deref(),
            unknown_only,
        )
    })
    .await
}

// Local evidence only. Keep arbitrary tool errors, step arguments and paths
// out of this projection; never turn a file result into a scheduler outcome.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptAudit {
    attempt_id: String,
    started_at: String,
    duration_ms: u64,
    status: WorkflowExecutionStatus,
    completed_steps: usize,
    interrupted_step: Option<WorkflowStepStatus>,
}

fn read_audit(
    plans: &Path,
    runs: &Path,
    automation_id: &str,
    attempt_id: &str,
) -> Result<Option<AttemptAudit>> {
    let Ok(id) = uuid::Uuid::parse_str(attempt_id) else {
        return Ok(None);
    };
    if id.to_string() != attempt_id {
        return Ok(None);
    }
    let Some(target) = storage::audit_target(plans, automation_id, id)? else {
        return Ok(None);
    };
    let Some(run) = history::read_attempt(runs, id)? else {
        return Ok(None);
    };
    // A lost terminal write may leave an indeterminate row even when the
    // local audit survived. Never show contradictory known outcomes.
    let agrees = matches!(
        (target.status.as_str(), run.status),
        ("indeterminate", _)
            | ("completed", WorkflowExecutionStatus::Completed)
            | ("failed", WorkflowExecutionStatus::Failed)
            | ("cancelled", WorkflowExecutionStatus::Stopped)
    );
    if !agrees
        || run.automation_id.as_deref() != Some(automation_id)
        || run.workflow_id != target.workflow_id
        || run.scheduled_for.as_deref() != Some(target.planned.as_str())
        || run.retry_attempt != (target.attempt > 0).then_some(target.attempt)
        || chrono::DateTime::parse_from_rfc3339(&run.started_at).is_err()
    {
        return Ok(None);
    }
    let completed_steps = run
        .steps
        .iter()
        .take_while(|s| s.status == WorkflowStepStatus::Completed)
        .count();
    Ok(Some(AttemptAudit {
        attempt_id: id.to_string(),
        started_at: run.started_at,
        duration_ms: run.duration_ms,
        status: run.status,
        completed_steps,
        interrupted_step: run.steps.get(completed_steps).map(|s| s.status),
    }))
}

#[tauri::command]
pub async fn automation_attempt_audit(
    app: AppHandle,
    automation_id: String,
    attempt_id: String,
) -> Result<Option<AttemptAudit>> {
    blocking(move || {
        read_audit(
            &storage::automations_dir(&app)?,
            &history::workflow_runs_dir(&app)?,
            &automation_id,
            &attempt_id,
        )
    })
    .await
    .map_err(|_| VoloError::Other("无法读取本地运行详情".into()))
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod audit_tests;

#[tauri::command]
pub async fn automation_cancel_pending(
    app: AppHandle,
    automation_id: String,
    attempt_id: String,
) -> Result<bool> {
    let dir = storage::automations_dir(&app)?;
    blocking(move || storage::cancel_pending(&dir, &automation_id, &attempt_id)).await
}

/// 保存 renderer 可编辑的 Automation definition。
/// `nextRunAt` 由后端根据旧记录和当前时间计算，renderer 无法直接覆盖。
#[tauri::command]
pub async fn automation_save(
    app: AppHandle,
    automation: WorkflowAutomation,
    expected: Option<storage::EditTarget>,
) -> Result<storage::EditorRecord> {
    save_schedule(
        storage::automations_dir(&app)?,
        workflows::workflows_dir(&app)?,
        automation,
        expected,
    )
    .await
}

async fn save_schedule(
    dir: PathBuf,
    definitions: PathBuf,
    automation: WorkflowAutomation,
    expected: Option<storage::EditTarget>,
) -> Result<storage::EditorRecord> {
    blocking(move || {
        // A missing definition must not trap an enabled schedule. Only an
        // existing, unchanged reference can be kept without resolving it.
        let retaining = expected.as_ref().is_some_and(|old| {
            old.id == automation.id && old.workflow_id == automation.workflow_id
        });
        if automation.enabled || !retaining {
            // A point-in-time check, not a lock across files and SQLite.
            // Execution still loads the latest definition and checks grants.
            let workflow = workflows::load_workflow(&definitions, &automation.workflow_id)?;
            if automation.enabled {
                workflow.for_run()?;
            }
        }
        storage::save_if_unchanged(&dir, automation, expected.as_ref(), Utc::now())
    })
    .await
}

#[tauri::command]
pub async fn automation_delete(
    app: AppHandle,
    expected: storage::EditTarget,
) -> Result<storage::EditTarget> {
    let dir = storage::automations_dir(&app)?;
    blocking(move || {
        storage::delete_if_unchanged(&dir, &expected)?;
        Ok(expected)
    })
    .await
}

#[tauri::command]
pub async fn automation_request_stop(
    app: AppHandle,
    automation_id: String,
    attempt_id: String,
) -> Result<bool> {
    let dir = storage::automations_dir(&app)?;
    blocking(move || storage::request_stop(&dir, &automation_id, &attempt_id)).await
}

// 仅判空，不改写编号。预检、审批和调度必须指向完全相同的已保存定义。
fn permission_workflow_id(id: &str) -> Result<&str> {
    if id.trim().is_empty() {
        return Err(VoloError::Other("workflow_id cannot be empty".to_string()));
    }
    Ok(id)
}

// 校验已保存定义和解析文件路径放在同一次阻塞任务内，不在这里发起审批。
fn prepare_approval(
    definitions: &Path,
    workflow_id: &str,
    capability: &str,
    resource: Option<String>,
) -> Result<(String, Option<String>)> {
    workflows::load_workflow(definitions, workflow_id)?.for_run()?;

    let capability = capability.trim();
    if capability.is_empty() {
        return Err(VoloError::Other("capability cannot be empty".to_string()));
    }

    let meta = capability_meta(capability);
    if meta.id == "unknown" {
        return Err(VoloError::Other(format!(
            "Unknown capability '{}' cannot be pre-granted for background execution",
            capability
        )));
    }
    if meta.risk == RiskLevel::Low {
        return Err(VoloError::Other(format!(
            "Low-risk capability '{}' does not require a background Always grant",
            capability
        )));
    }

    let resource = normalize_background_resource(capability, resource)?;
    Ok((capability.to_owned(), resource))
}

/// 为已保存 Workflow 主动发起一次标准后台权限审批。
///
/// 不直接写授权表：Medium / High / Critical 仍走现有 permission-request UI。
/// 审批完成后再做 background 裁决，因此只有 Always 能满足无人值守执行。
#[tauri::command]
pub async fn permission_request_workflow_always(
    app: AppHandle,
    workflow_id: String,
    capability: String,
    resource: Option<String>,
) -> Result<()> {
    let principal =
        crate::ai::workflow::commands::workflow_principal(permission_workflow_id(&workflow_id)?);
    let definitions = workflows::workflows_dir(&app)?;
    let (capability, resource) =
        blocking(move || prepare_approval(&definitions, &workflow_id, &capability, resource))
            .await?;
    let engine = app.state::<PermissionEngine>();
    engine
        .request_persistent_approval(&app, &principal, &capability, resource.as_deref())
        .await?;

    // Once / Session 仍不具备后台语义；必须最终存在匹配的 Always grant。
    enforce_background(&engine, &principal, &capability, resource.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn broken_bindings_allow_repair_and_pause_but_not_activation_or_grants() {
        let root = std::env::temp_dir().join(format!("volo-binding-{}", uuid::Uuid::new_v4()));
        let dir = root.join("automations");
        let definitions = root.join("workflows");
        let save = |job, old| save_schedule(dir.clone(), definitions.clone(), job, old);
        let mut job: WorkflowAutomation = serde_json::from_value(serde_json::json!({
            "id":"job","workflowId":"wf","enabled":true,
            "trigger":{"type":"interval","everyMinutes":15}
        }))
        .unwrap();
        let definition = |body: &str| {
            serde_json::from_value(serde_json::json!({
                "id":"wf","name":"Draft","steps":[
                    {"id":"show","type":"tool","name":"notification_show","args":{"body":body}}
                ]
            }))
            .unwrap()
        };
        workflows::save_workflow(&definitions, &definition("${input}")).unwrap();
        let old = save(job.clone(), None).await.unwrap().target();
        workflows::save_workflow(&definitions, &definition("${previous}")).unwrap();
        assert!(save(job.clone(), Some(old.clone())).await.is_err());
        assert!(prepare_approval(&definitions, "wf", "clipboard.read", None).is_err());
        job.enabled = false;
        let paused = save(job.clone(), Some(old)).await.unwrap();
        job.enabled = true;
        assert!(save(job.clone(), Some(paused.target())).await.is_err());
        workflows::save_workflow(&definitions, &definition("fixed")).unwrap();
        assert!(save(job, Some(paused.target())).await.is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn only_disabled_edits_can_retain_an_unavailable_exact_reference() {
        let root = std::env::temp_dir().join(format!("volo-edit-{}", uuid::Uuid::new_v4()));
        let dir = root.join("automations");
        let definitions = root.join("workflows");
        let save = |job, old| save_schedule(dir.clone(), definitions.clone(), job, old);
        let workflow = |id| {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": "test", "steps": [{"type":"tool", "id":"a", "name":"fs_read"}]
            }))
            .unwrap()
        };
        let mut job: WorkflowAutomation = serde_json::from_value(serde_json::json!({
            "id":"job", "workflowId":" a ", "enabled":true,
            "trigger":{"type":"daily", "hour":9, "minute":30}
        }))
        .unwrap();
        workflows::save_workflow(&definitions, &workflow("a")).unwrap();
        assert!(save(job.clone(), None).await.is_err());
        workflows::save_workflow(&definitions, &workflow(" a ")).unwrap();
        let old = save(job.clone(), None).await.unwrap().target();
        workflows::delete_workflow(&definitions, " a ").unwrap();
        assert!(save(job.clone(), Some(old.clone())).await.is_err());
        job.enabled = false;
        assert!(save(job.clone(), None).await.is_err());
        let paused = save(job.clone(), Some(old)).await.unwrap();
        assert_eq!(paused.record.automation, job);
        assert!(paused.record.next_run_at.is_none());
        job.workflow_id = "b".into();
        let mut forged = paused.target();
        forged.workflow_id = "b".into();
        assert!(save(job.clone(), Some(forged)).await.is_err());
        assert!(save(job.clone(), Some(paused.target())).await.is_err());
        job.workflow_id = "a".into();
        job.enabled = true;
        assert_eq!(
            save(job.clone(), Some(paused.target()))
                .await
                .unwrap()
                .record
                .automation,
            job
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workflow_permission_lookup_preserves_the_saved_id() {
        assert!(permission_workflow_id(" \t").is_err());
        for id in ["daily", " daily", "daily ", "　日报　"] {
            assert_eq!(permission_workflow_id(id).unwrap(), id);
        }
    }

    #[tokio::test]
    async fn approval_preparation_uses_the_exact_current_definition() {
        let dir = std::env::temp_dir().join(format!("volo-approval-{}", uuid::Uuid::new_v4()));
        let workflow = serde_json::from_value(serde_json::json!({
            "id":" job ", "name":"Test",
            "steps":[{"type":"tool","id":"a","name":"clipboard_read"}]
        }))
        .unwrap();
        workflows::save_workflow(&dir, &workflow).unwrap();
        let prepare = |id: &'static str, capability: &'static str| {
            let path = dir.clone();
            blocking(move || prepare_approval(&path, id, capability, None))
        };
        assert!(prepare("job", "clipboard.read").await.is_err());
        assert!(prepare(" job ", "notification.show").await.is_err());
        assert!(prepare(" job ", "unknown").await.is_err());
        assert_eq!(
            prepare(" job ", " clipboard.read ").await.unwrap(),
            ("clipboard.read".to_owned(), None)
        );
        workflows::delete_workflow(&dir, " job ").unwrap();
        assert!(prepare(" job ", "clipboard.read").await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_fs_read_requires_a_resource_and_canonicalizes_it() {
        assert!(normalize_background_resource("fs.read", None).is_err());

        let dir = std::env::temp_dir().join(format!(
            "volo-background-fs-grant-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("input.txt");
        std::fs::write(&file, "hello").unwrap();

        let normalized =
            normalize_background_resource("fs.read", Some(file.to_string_lossy().into_owned()))
                .unwrap()
                .unwrap();
        assert_eq!(
            std::path::PathBuf::from(normalized),
            std::fs::canonicalize(&file).unwrap()
        );

        let normalized_dir =
            normalize_background_resource("fs.read", Some(dir.to_string_lossy().into_owned()))
                .unwrap()
                .unwrap();
        assert_eq!(
            std::path::PathBuf::from(normalized_dir),
            std::fs::canonicalize(&dir).unwrap()
        );

        let missing = dir.join("future.txt");
        let normalized_missing =
            normalize_background_resource("fs.read", Some(missing.to_string_lossy().into_owned()))
                .unwrap()
                .unwrap();
        assert_eq!(
            std::path::PathBuf::from(normalized_missing),
            std::fs::canonicalize(&dir).unwrap().join("future.txt")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_filesystem_background_resource_stays_optional() {
        assert_eq!(
            normalize_background_resource("clipboard.read", None).unwrap(),
            None
        );
    }

    #[test]
    fn resource_bound_grants_normalize_like_runtime_execution() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(
            normalize_background_resource("fs.write", Some("~/Documents/output.txt".to_string()),)
                .unwrap(),
            Some(
                home.join("Documents/output.txt")
                    .to_string_lossy()
                    .into_owned()
            )
        );

        assert_eq!(
            normalize_background_resource(
                "shell.open",
                Some("https://example.com/path".to_string()),
            )
            .unwrap(),
            Some("https://example.com/path".to_string())
        );
    }

    #[test]
    fn mcp_background_resource_defaults_to_exact_tool_and_rejects_mismatch() {
        let capability = "mcp.call:mcp__server__tool";
        assert_eq!(
            normalize_background_resource(capability, None).unwrap(),
            Some("mcp__server__tool".to_string())
        );
        assert!(
            normalize_background_resource(capability, Some("mcp__other__tool".to_string()),)
                .is_err()
        );
    }
}

#[tauri::command]
pub async fn automation_permission_preflight(
    app: AppHandle,
    workflow_id: String,
) -> Result<preflight::AutomationPermissionPreflight> {
    // 预检也会解析本地资源路径，不能只把读取定义移出界面线程。
    blocking(move || {
        let workflow_id = permission_workflow_id(&workflow_id)?;
        let workflow = crate::ai::workflow::commands::load_saved_workflow(&app, workflow_id)?;
        workflow.for_run()?;
        preflight::analyze(&app, &workflow)
    })
    .await
}
