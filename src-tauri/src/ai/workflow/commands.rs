use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::Value;
use tauri::{AppHandle, Manager};

use crate::ai::background_tools::BackgroundToolExecutor;
use crate::ai::llm::OpenAiBackend;
use crate::ai::mcp::McpRegistry;
use crate::ai::plugin_tools::{AgentToolExecutor, PluginToolState};
use crate::core::config::{Config, LlmConfig};
use crate::core::permission::PermissionEngine;
use crate::error::{Result, VoloError};
use crate::plugin::manager::PluginState;

use super::{
    execute_scheduled_workflow, execute_workflow, validate_workflow, Workflow, WorkflowExecution,
    WorkflowStep, WorkflowToolRunner,
};

#[path = "history.rs"]
pub(crate) mod history;
#[path = "storage.rs"]
pub(crate) mod storage;

const BACKGROUND_AI_STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Workflow 在 PermissionEngine 中使用独立 principal，避免复用 Agent 的持久授权。
pub(crate) fn workflow_principal(workflow_id: &str) -> String {
    format!("workflow:{}", workflow_id)
}

fn llm_config_for(app: &AppHandle, workflow: &Workflow) -> Result<Option<LlmConfig>> {
    let has_ai_step = workflow
        .steps
        .iter()
        .any(|step| matches!(step, WorkflowStep::Ai { .. }));
    if !has_ai_step {
        return Ok(None);
    }

    let llm = app.state::<Config>().get().llm;
    if llm.model.trim().is_empty() {
        return Err(VoloError::Other(
            "Workflow 包含 AI step，请先配置 LLM 模型".to_string(),
        ));
    }
    if llm.api_key.trim().is_empty() {
        return Err(VoloError::Other(
            "Workflow 包含 AI step，请先配置 LLM API Key".to_string(),
        ));
    }
    Ok(Some(llm))
}

async fn execute_and_record(
    runs_dir: impl FnOnce() -> Result<PathBuf>,
    workflow: &Workflow,
    run_context: history::WorkflowRunContext,
    execution: impl Future<Output = Result<WorkflowExecution>>,
) -> Result<WorkflowExecution> {
    let started_at = Utc::now();
    let started = Instant::now();
    let execution = execution.await?;
    let finished_at = Utc::now();
    let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let record = history::build_record_with_context(
        workflow,
        &execution,
        &run_context,
        started_at,
        finished_at,
        duration_ms,
    );

    // 等待写入，保证返回后能立即查到成功保存的记录。磁盘、路径和
    // 阻塞任务错误都不能把已执行的工作流改判为失败或触发重试。
    let run_id = record.id.clone();
    let audit_result = match runs_dir() {
        Ok(dir) => workflow_io(move || history::record_run(&dir, &record)).await,
        Err(error) => Err(error),
    };
    if let Err(error) = audit_result {
        tracing::warn!(
            workflow_id = %workflow.id,
            run_id = %run_id,
            "persist workflow run audit failed: {}",
            error
        );
    }

    Ok(execution)
}

/// 同步读取最新保存的定义，只在阻塞任务中调用。
pub(crate) fn load_saved_workflow(app: &AppHandle, workflow_id: &str) -> Result<Workflow> {
    storage::load_workflow(&storage::workflows_dir(app)?, workflow_id)
}

// Directory scans and synchronous file replacement must not block the
// webview thread or a Tokio executor. A failed join is not a retry signal.
async fn workflow_io<T: Send + 'static>(
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| VoloError::Other(format!("工作流存储任务未返回结果: {error}")))?
}

/// 列出已持久化的 Workflow 定义。
#[tauri::command]
pub async fn workflow_list(app: AppHandle) -> Result<Vec<storage::EditorRecord>> {
    let dir = storage::workflows_dir(&app)?;
    workflow_io(move || storage::list_for_editor(&dir)).await
}

async fn save_definition(
    dir: PathBuf,
    workflow: Workflow,
    expected_revision: Option<String>,
) -> Result<storage::EditorRecord> {
    workflow_io(move || storage::save_if_current(&dir, workflow, expected_revision.as_deref()))
        .await
}

/// 新建及另存只接受未占用的编号；更新必须提供加载时拿到的版本。
#[tauri::command]
pub async fn workflow_save(
    app: AppHandle,
    workflow: Workflow,
    expected_revision: Option<String>,
) -> Result<storage::EditorRecord> {
    save_definition(storage::workflows_dir(&app)?, workflow, expected_revision).await
}

async fn delete_definition(dir: PathBuf, id: String, expected_revision: String) -> Result<String> {
    workflow_io(move || {
        storage::delete_if_current(&dir, &id, &expected_revision)?;
        Ok(id)
    })
    .await
}

/// 删除确认时所指的确切版本，而不是该编号下的任意工作流。
#[tauri::command]
pub async fn workflow_delete(
    app: AppHandle,
    workflow_id: String,
    expected_revision: String,
) -> Result<String> {
    delete_definition(
        storage::workflows_dir(&app)?,
        workflow_id,
        expected_revision,
    )
    .await
}

/// 列出最近的 Workflow 执行审计记录；workflow_id 为空时返回所有 Workflow。
#[tauri::command]
pub async fn workflow_list_runs(
    app: AppHandle,
    workflow_id: Option<String>,
) -> Result<Vec<history::WorkflowRunRecord>> {
    let dir = history::workflow_runs_dir(&app)?;
    workflow_io(move || history::list_runs(&dir, workflow_id.as_deref())).await
}

// Only tool arguments support bindings. AI steps never receive a tool list.
fn step_tools(workflow: &Workflow) -> impl Iterator<Item = &str> {
    workflow.steps.iter().filter_map(|step| match step {
        WorkflowStep::Tool { name, .. } => Some(name.as_str()),
        WorkflowStep::Ai { .. } => None,
    })
}

async fn prepare_mcp(app: &AppHandle, mcp: &McpRegistry, workflow: &Workflow) {
    mcp.connect_for_tools(step_tools(workflow), || {
        app.state::<Config>().get().mcp_servers
    })
    .await;
}

/// 前台手动执行一个 Workflow。
#[tauri::command]
pub async fn workflow_run(
    app: AppHandle,
    workflow: Workflow,
    input: Option<Value>,
) -> Result<WorkflowExecution> {
    validate_workflow(&workflow)?;
    let llm_backend = llm_config_for(&app, &workflow)?
        .map(|llm| OpenAiBackend::new(llm.base_url, llm.model, llm.api_key));
    let principal = workflow_principal(&workflow.id);
    let mcp = app.state::<McpRegistry>();
    prepare_mcp(&app, &mcp, &workflow).await;

    let engine = app.state::<PermissionEngine>();
    let plugins = app.state::<PluginState>();
    let tool_state = app.state::<PluginToolState>();
    let executor = AgentToolExecutor {
        app: &app,
        engine: &engine,
        plugins: &plugins,
        tool_state: &tool_state,
        mcp: &mcp,
        principal: &principal,
    };

    let runner = match llm_backend.as_ref() {
        Some(backend) => WorkflowToolRunner::with_backend(&executor, backend),
        None => WorkflowToolRunner::new(&executor),
    };
    execute_and_record(
        || history::workflow_runs_dir(&app),
        &workflow,
        history::WorkflowRunContext::manual(),
        execute_workflow(&workflow, input.unwrap_or(Value::Null), &runner),
    )
    .await
}

/// Scheduler / Automation 的后台执行入口。
///
/// 与手动 Workflow 共用 LLM、MCP、step runner 与 History；仅 ToolExecutor 切换为
/// non-interactive background 模式，因此不会 emit 权限审批或 renderer plugin-tool-call。
pub(crate) async fn run_workflow_background<F: Future<Output = Result<bool>>>(
    app: AppHandle,
    workflow: &Workflow,
    input: Option<Value>,
    run_context: history::WorkflowRunContext,
    should_stop: impl Fn() -> F,
) -> Result<WorkflowExecution> {
    validate_workflow(workflow)?;
    let llm_backend = llm_config_for(&app, workflow)?
        .map(|llm| OpenAiBackend::for_automation(llm.base_url, llm.model, llm.api_key))
        .transpose()?;
    let principal = workflow_principal(&workflow.id);
    let mcp = app.state::<McpRegistry>();
    prepare_mcp(&app, &mcp, workflow).await;

    let engine = app.state::<PermissionEngine>();
    let executor = BackgroundToolExecutor {
        app: &app,
        engine: &engine,
        mcp: &mcp,
        principal: &principal,
    };

    let runner = match llm_backend.as_ref() {
        Some(backend) => {
            WorkflowToolRunner::with_backend_timeout(&executor, backend, BACKGROUND_AI_STEP_TIMEOUT)
        }
        None => WorkflowToolRunner::new(&executor),
    };
    execute_and_record(
        || history::workflow_runs_dir(&app),
        workflow,
        run_context,
        execute_scheduled_workflow(workflow, input.unwrap_or(Value::Null), &runner, should_stop),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_explicit_tool_steps_trigger_mcp_setup() {
        let mut workflow: Workflow = serde_json::from_value(serde_json::json!({
            "id":"local","name":"local","steps":[
                {"id":"a","type":"ai","prompt":"mcp__demo__read"},
                {"id":"b","type":"tool","name":"fs_read","args":{"path":"mcp__demo__read"}},
                {"id":"c","type":"tool","name":"plugin__demo__read"},
                {"id":"d","type":"tool","name":"mcp__bad__"},
                {"id":"e","type":"tool","name":"mcp____read"}
            ]
        }))
        .unwrap();
        McpRegistry::new()
            .connect_for_tools(step_tools(&workflow), || panic!("unexpected config read"))
            .await;
        workflow.steps.push(WorkflowStep::Tool {
            id: "f".into(),
            name: "mcp__demo__list__versions".into(),
            args: serde_json::json!({}),
        });
        let mut reads = 0;
        McpRegistry::new()
            .connect_for_tools(step_tools(&workflow), || {
                reads += 1;
                Default::default()
            })
            .await;
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn definition_receipts_match_storage_and_preserve_exact_ids() {
        let dir = std::env::temp_dir().join(format!("volo-receipt-{}", uuid::Uuid::new_v4()));
        let draft = serde_json::json!({
            "id": " A ", "name": "Daily", "editorOnly": true,
            "steps": [{"id": "read", "type": "tool", "name": "clipboard_read"}]
        });
        let saved = save_definition(dir.clone(), serde_json::from_value(draft).unwrap(), None)
            .await
            .unwrap();
        assert_eq!(saved.workflow, storage::load_workflow(&dir, " A ").unwrap());
        let payload = serde_json::to_value(&saved).unwrap();
        assert!(payload.get("editorOnly").is_none());
        assert_eq!(payload["steps"][0]["args"], serde_json::json!({}));

        let mut invalid = saved.workflow.clone();
        invalid.steps.clear();
        assert!(
            save_definition(dir.clone(), invalid, Some(saved.revision.clone()))
                .await
                .is_err()
        );
        assert!(
            delete_definition(dir.clone(), "A".into(), saved.revision.clone())
                .await
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(storage::list_for_editor(&dir).unwrap()).unwrap(),
            serde_json::json!([payload])
        );
        assert!(payload.get("_voloWriteId").is_none());
        assert_eq!(payload["revision"], saved.revision);
        assert_eq!(
            delete_definition(dir.clone(), " A ".into(), saved.revision.clone())
                .await
                .unwrap(),
            " A "
        );
        assert!(storage::list_for_editor(&dir).unwrap().is_empty());
        assert!(
            delete_definition(dir.clone(), " A ".into(), saved.revision.clone())
                .await
                .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn storage_work_leaves_the_current_thread_executor() {
        let caller = std::thread::current().id();
        let worker = workflow_io(|| Ok(std::thread::current().id()))
            .await
            .unwrap();
        assert_ne!(worker, caller);
    }

    #[test]
    fn audit_waits_for_the_blocking_pool_without_changing_the_outcome() {
        use crate::ai::workflow::WorkflowExecutionStatus::*;
        use std::future::ready;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let root = std::env::temp_dir().join(format!("volo-audit-{}", uuid::Uuid::new_v4()));
        let workflow: Workflow = serde_json::from_value(serde_json::json!({
            "id":"wf", "name":"Test", "steps":[{"id":"a","type":"tool","name":"fs_read"}]
        }))
        .unwrap();
        let mut outcome = WorkflowExecution {
            failed_after_effect: false,
            workflow_id: workflow.id.clone(),
            status: Completed,
            steps: vec![],
            output: Some(serde_json::json!("private-output")),
            error: None,
        };
        runtime.block_on(async {
            // Occupy the only blocking slot. The first poll must yield, not
            // write inline or return while a detached write is still pending.
            let (release, wait) = std::sync::mpsc::channel();
            let (entered, blocked) = tokio::sync::oneshot::channel();
            let hold = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(15)).unwrap();
            });
            blocked.await.unwrap();
            let mut run = std::pin::pin!(execute_and_record(
                || Ok(root.clone()),
                &workflow,
                history::WorkflowRunContext::automation("job", Utc::now(), Some(1)),
                ready(Ok(outcome.clone())),
            ));
            tokio::select! {
                biased;
                _ = &mut run => panic!("returned before the audit could run"),
                _ = ready(()) => {}
            }
            assert!(!root.exists());
            release.send(()).unwrap();
            hold.await.unwrap();
            assert_eq!(run.await.unwrap(), outcome);
            let rows = history::list_runs(&root, None).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].retry_attempt, Some(1));
            assert!(!serde_json::to_string(&rows)
                .unwrap()
                .contains("private-output"));

            let file = root.join("not-a-directory");
            std::fs::write(&file, "preserve").unwrap();
            for status in [Completed, Stopped, Failed, Indeterminate] {
                outcome.status = status;
                let result = execute_and_record(
                    || Ok(file.clone()),
                    &workflow,
                    history::WorkflowRunContext::manual(),
                    ready(Ok(outcome.clone())),
                )
                .await
                .unwrap();
                assert_eq!(result, outcome);
            }
            assert_eq!(std::fs::read_to_string(file).unwrap(), "preserve");
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workflow_principal_is_stable_and_isolated_from_agent() {
        assert_eq!(workflow_principal("daily-note"), "workflow:daily-note");
        assert_ne!(
            workflow_principal("daily-note"),
            crate::ai::tools::AGENT_PRINCIPAL
        );
        assert_ne!(workflow_principal("a"), workflow_principal("b"));
    }
}
