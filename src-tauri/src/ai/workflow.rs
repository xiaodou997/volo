//! Workflow Core
//!
//! 前台与定时工作流共用顺序执行逻辑：
//! - step 按定义顺序逐个执行
//! - 首个失败立即终止（fail-fast）
//! - 调度、重试由调用方负责
//! - 具体 Tool / AI 执行通过 `WorkflowStepRunner` 注入，核心不依赖 ToolRegistry 或 LLM

mod bindings;
pub(crate) mod commands;
mod tool_runner;
pub use commands::workflow_run;
pub use tool_runner::WorkflowToolRunner;

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Result, VoloError};

/// 可持久化的 Workflow 定义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Workflow {
    pub id: String,
    pub name: String,
    pub steps: Vec<WorkflowStep>,
}

/// v1.11 预留两类 step：确定性 Tool 与 AI。
///
/// Workflow Core 本身不解释这两种 step，实际执行由 `WorkflowStepRunner` 决定。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowStep {
    Tool {
        id: String,
        name: String,
        #[serde(default = "default_tool_args")]
        args: Value,
    },
    Ai {
        id: String,
        prompt: String,
    },
}

impl WorkflowStep {
    pub fn id(&self) -> &str {
        match self {
            Self::Tool { id, .. } | Self::Ai { id, .. } => id,
        }
    }
}

fn default_tool_args() -> Value {
    json!({})
}

/// 顺序执行过程中提供给 step runner 的只读上下文。
///
/// 手动执行直接保留上一步的结果。定时执行通过编号借用已有结果。
#[derive(Debug, Clone)]
pub struct WorkflowContext {
    input: Value,
    previous: Option<Previous>,
    outputs: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
enum Previous {
    Value(Value),
    Step(String),
}

// Context equality reflects the values visible to a runner, not which
// step produced the previous value.
impl PartialEq for WorkflowContext {
    fn eq(&self, other: &Self) -> bool {
        self.input == other.input
            && self.previous_output() == other.previous_output()
            && self.outputs == other.outputs
    }
}

impl WorkflowContext {
    fn new(input: Value) -> Self {
        Self {
            input,
            previous: None,
            outputs: BTreeMap::new(),
        }
    }

    pub fn input(&self) -> &Value {
        &self.input
    }

    pub fn previous_output(&self) -> Option<&Value> {
        match self.previous.as_ref()? {
            Previous::Value(value) => Some(value),
            Previous::Step(id) => self.output(id),
        }
    }

    pub fn output(&self, step_id: &str) -> Option<&Value> {
        self.outputs.get(step_id)
    }

    pub fn outputs(&self) -> &BTreeMap<String, Value> {
        &self.outputs
    }

    fn record(&mut self, step_id: &str, output: Value) {
        self.previous = Some(Previous::Value(output.clone()));
        self.outputs.insert(step_id.to_string(), output);
    }

    fn record_for_schedule(&mut self, step_id: &str, output: Value) {
        self.previous = Some(Previous::Step(step_id.to_owned()));
        self.outputs.insert(step_id.to_owned(), output);
    }
}

/// Workflow step 的执行适配器。
///
/// Tool 和 AI 步骤共享只读上下文，测试可注入模拟 runner。
pub trait WorkflowStepRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        step: &'a WorkflowStep,
        context: &'a WorkflowContext,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowExecutionStatus {
    Completed,
    /// At least one step was skipped; completed steps were not rolled back.
    Stopped,
    Failed,
    /// An external side effect may have happened; do not retry this occurrence.
    Indeterminate,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStepStatus {
    Completed,
    Failed,
    Indeterminate,
}

/// 手动执行保留成功步骤的 output。定时执行只返回状态和错误，不携带输出内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepExecution {
    pub step_id: String,
    pub status: WorkflowStepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 一次 Workflow 执行结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowExecution {
    pub workflow_id: String,
    pub status: WorkflowExecutionStatus,
    /// An acknowledged operation inside the failed step, not a prior step.
    /// Keep the retry decision intact across a round trip, independent of text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) failed_after_effect: bool,
    pub steps: Vec<WorkflowStepExecution>,
    /// 仅手动执行完整成功时暴露最后一步输出，避免把部分结果误认为最终结果。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl WorkflowExecution {
    /// Retries start at step one. Only completed, known read-only builtins
    /// can be repeated. AI calls may be billable; plugin and MCP tools are
    /// opaque even when their names look like reads. Use the definition that
    /// actually ran, never a reloaded (possibly edited) workflow.
    pub(crate) fn can_retry(&self, workflow: &Workflow) -> bool {
        self.status == WorkflowExecutionStatus::Failed
            && !self.failed_after_effect
            && self.workflow_id == workflow.id
            && self.steps.iter().enumerate().all(|(index, result)| {
                result.status != WorkflowStepStatus::Completed
                    || matches!(workflow.steps.get(index),
                        Some(WorkflowStep::Tool { id, name, .. })
                            if *id == result.step_id
                                && matches!(name.as_str(), "fs_read" | "clipboard_read" | "skill_load"))
            })
    }
}

/// 验证 Workflow 的最小结构约束。
pub fn validate_workflow(workflow: &Workflow) -> Result<()> {
    // Keep incomplete drafts readable and editable.
    check_definition(workflow, false)
}

/// Proof for this exact immutable definition, checked before any tool setup.
pub(crate) struct CheckedWorkflow<'a>(&'a Workflow);

impl Workflow {
    pub(crate) fn for_run(&self) -> Result<CheckedWorkflow<'_>> {
        check_definition(self, true)?;
        Ok(CheckedWorkflow(self))
    }
}

fn check_definition(workflow: &Workflow, for_run: bool) -> Result<()> {
    if workflow.id.trim().is_empty() {
        return Err(VoloError::Other("workflow id 不能为空".to_string()));
    }
    if workflow.name.trim().is_empty() {
        return Err(VoloError::Other("workflow name 不能为空".to_string()));
    }
    if workflow.steps.is_empty() {
        return Err(VoloError::Other("workflow 至少需要一个 step".to_string()));
    }

    let mut ids = HashSet::new();
    for step in &workflow.steps {
        let id = step.id();
        if id.trim().is_empty() {
            return Err(VoloError::Other("workflow step id 不能为空".to_string()));
        }
        if id.trim() != id {
            return Err(VoloError::Other(format!(
                "workflow step id 不能包含首尾空白: {}",
                id
            )));
        }
        if for_run {
            if let WorkflowStep::Tool { args, .. } = step {
                bindings::check(args, &ids, ids.len() + 1)?;
            }
        }
        if !ids.insert(id) {
            return Err(VoloError::Other(format!("workflow step id 重复: {}", id)));
        }

        match step {
            WorkflowStep::Tool { name, .. } if name.trim().is_empty() => {
                return Err(VoloError::Other(format!(
                    "workflow tool step {} 缺少 tool name",
                    id
                )));
            }
            WorkflowStep::Ai { prompt, .. } if prompt.trim().is_empty() => {
                return Err(VoloError::Other(format!(
                    "workflow ai step {} 缺少 prompt",
                    id
                )));
            }
            _ => {}
        }
    }

    Ok(())
}

/// 按定义顺序执行 Workflow；首个 step 失败后立即终止。
///
/// 结构或引用校验失败返回 `Err`；step 的运行时失败则返回 `Ok(WorkflowExecution)`，其中
/// status=failed，并保留此前成功步骤以及失败步骤的信息，方便后续 UI 展示 timeline。
pub async fn execute_workflow(
    workflow: &Workflow,
    input: Value,
    runner: &dyn WorkflowStepRunner,
) -> Result<WorkflowExecution> {
    workflow.for_run()?.manual(input, runner).await
}

#[derive(Clone, Copy)]
enum OutputPolicy {
    Full,
    AuditOnly,
}

impl CheckedWorkflow<'_> {
    async fn manual(
        self,
        input: Value,
        runner: &dyn WorkflowStepRunner,
    ) -> Result<WorkflowExecution> {
        execute_steps(self, input, runner, OutputPolicy::Full, || {
            std::future::ready(Ok(false))
        })
        .await
    }

    /// Scheduled callers need only status, errors and retry evidence.
    async fn scheduled<F: Future<Output = Result<bool>>>(
        self,
        input: Value,
        runner: &dyn WorkflowStepRunner,
        should_stop: impl Fn() -> F,
    ) -> Result<WorkflowExecution> {
        execute_steps(self, input, runner, OutputPolicy::AuditOnly, should_stop).await
    }
}

#[cfg(test)]
pub(crate) async fn execute_scheduled_workflow<F: Future<Output = Result<bool>>>(
    workflow: &Workflow,
    input: Value,
    runner: &dyn WorkflowStepRunner,
    should_stop: impl Fn() -> F,
) -> Result<WorkflowExecution> {
    workflow
        .for_run()?
        .scheduled(input, runner, should_stop)
        .await
}

/// The last successful gate read admits exactly one step. Never abort an
/// admitted call: its result, including an unknown effect, takes precedence.
async fn execute_steps<F: Future<Output = Result<bool>>>(
    CheckedWorkflow(workflow): CheckedWorkflow<'_>,
    input: Value,
    runner: &dyn WorkflowStepRunner,
    outputs: OutputPolicy,
    should_stop: impl Fn() -> F,
) -> Result<WorkflowExecution> {
    let mut context = WorkflowContext::new(input);
    let mut steps = Vec::with_capacity(workflow.steps.len());

    for step in &workflow.steps {
        let gate = should_stop().await;
        if !matches!(gate, Ok(false)) {
            // Missing state must not admit a new effect or trigger a replay.
            let (status, error) = match gate {
                Ok(_) => (WorkflowExecutionStatus::Stopped, None),
                Err(_) => (
                    WorkflowExecutionStatus::Indeterminate,
                    Some("未能核实停止请求，后续步骤未执行，请核实已有操作。".into()),
                ),
            };
            return Ok(WorkflowExecution {
                workflow_id: workflow.id.clone(),
                status,
                failed_after_effect: false,
                steps,
                output: None,
                error,
            });
        }
        match runner.run(step, &context).await {
            Ok(output) => {
                let output = match outputs {
                    OutputPolicy::Full => {
                        context.record(step.id(), output.clone());
                        Some(output)
                    }
                    OutputPolicy::AuditOnly => {
                        if steps.len() + 1 < workflow.steps.len() {
                            context.record_for_schedule(step.id(), output);
                        }
                        None
                    }
                };
                steps.push(WorkflowStepExecution {
                    step_id: step.id().to_string(),
                    status: WorkflowStepStatus::Completed,
                    output,
                    error: None,
                });
            }
            Err(error) => {
                let indeterminate = matches!(&error, VoloError::OutcomeUnknown(_));
                let failed_after_effect = matches!(&error, VoloError::FailedAfterEffect(_));
                let error = error.to_string();
                steps.push(WorkflowStepExecution {
                    step_id: step.id().to_string(),
                    status: if indeterminate {
                        WorkflowStepStatus::Indeterminate
                    } else {
                        WorkflowStepStatus::Failed
                    },
                    output: None,
                    error: Some(error.clone()),
                });
                return Ok(WorkflowExecution {
                    workflow_id: workflow.id.clone(),
                    failed_after_effect,
                    status: if indeterminate {
                        WorkflowExecutionStatus::Indeterminate
                    } else {
                        WorkflowExecutionStatus::Failed
                    },
                    steps,
                    output: None,
                    error: Some(error),
                });
            }
        }
    }

    Ok(WorkflowExecution {
        workflow_id: workflow.id.clone(),
        status: WorkflowExecutionStatus::Completed,
        failed_after_effect: false,
        steps,
        output: match outputs {
            OutputPolicy::Full => context.previous_output().cloned(),
            OutputPolicy::AuditOnly => None,
        },
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq)]
    struct SeenStep {
        id: String,
        input: Value,
        previous: Option<Value>,
        completed_ids: Vec<String>,
    }

    struct RecordingRunner {
        seen: Mutex<Vec<SeenStep>>,
        fail_on: Option<String>,
    }

    impl RecordingRunner {
        fn new(fail_on: Option<&str>) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                fail_on: fail_on.map(str::to_string),
            }
        }
    }

    impl WorkflowStepRunner for RecordingRunner {
        fn run<'a>(
            &'a self,
            step: &'a WorkflowStep,
            context: &'a WorkflowContext,
        ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(SeenStep {
                    id: step.id().to_string(),
                    input: context.input().clone(),
                    previous: context.previous_output().cloned(),
                    completed_ids: context.outputs().keys().cloned().collect(),
                });

                if self.fail_on.as_deref() == Some(step.id()) {
                    return Err(VoloError::Other(format!("{} failed", step.id())));
                }
                Ok(Value::String(step.id().to_string()))
            })
        }
    }

    fn tool_step(id: &str) -> WorkflowStep {
        WorkflowStep::Tool {
            id: id.to_string(),
            name: "clipboard_read".to_string(),
            args: json!({}),
        }
    }

    fn workflow(step_ids: &[&str]) -> Workflow {
        Workflow {
            id: "wf-test".to_string(),
            name: "Test Workflow".to_string(),
            steps: step_ids.iter().map(|id| tool_step(id)).collect(),
        }
    }

    #[test]
    fn previous_output_borrows_the_latest_value_even_when_null() {
        let mut context = WorkflowContext::new(Value::Null);
        assert!(context.previous_output().is_none());
        context.record_for_schedule("z", Value::Null);
        context.record_for_schedule("a", Value::Null);
        assert_eq!(context.previous_output(), Some(&Value::Null));
        assert!(std::ptr::eq(
            context.previous_output().unwrap(),
            context.output("a").unwrap()
        ));

        let mut reversed = WorkflowContext::new(Value::Null);
        reversed.record("a", Value::Null);
        reversed.record("z", Value::Null);
        assert_eq!(context, reversed);
    }

    #[test]
    fn workflow_definition_round_trips_and_defaults_tool_args() {
        let parsed: Workflow = serde_json::from_value(json!({
            "id": "demo",
            "name": "Demo",
            "steps": [
                { "type": "tool", "id": "read", "name": "clipboard_read" },
                { "type": "ai", "id": "summary", "prompt": "总结上一步内容" }
            ]
        }))
        .unwrap();

        match &parsed.steps[0] {
            WorkflowStep::Tool { args, .. } => assert_eq!(args, &json!({})),
            _ => panic!("expected tool step"),
        }
        let encoded = serde_json::to_value(&parsed).unwrap();
        assert_eq!(encoded["steps"][0]["type"], "tool");
        assert_eq!(encoded["steps"][1]["type"], "ai");
    }

    #[test]
    fn validation_rejects_empty_and_duplicate_steps() {
        let empty = Workflow {
            id: "empty".to_string(),
            name: "Empty".to_string(),
            steps: vec![],
        };
        assert!(validate_workflow(&empty)
            .unwrap_err()
            .to_string()
            .contains("至少需要一个 step"));

        let duplicate = workflow(&["same", "same"]);
        assert!(validate_workflow(&duplicate)
            .unwrap_err()
            .to_string()
            .contains("step id 重复"));
    }

    #[tokio::test]
    async fn executor_runs_steps_in_order_with_context() {
        let workflow = workflow(&["first", "second", "third"]);
        let runner = RecordingRunner::new(None);
        let input = json!({ "source": "manual" });

        let execution = execute_workflow(&workflow, input.clone(), &runner)
            .await
            .unwrap();

        assert_eq!(execution.status, WorkflowExecutionStatus::Completed);
        assert!(!execution.can_retry(&workflow));
        assert_eq!(execution.steps.len(), 3);
        assert_eq!(execution.output, Some(Value::String("third".to_string())));
        assert!(execution.error.is_none());

        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].input, input);
        assert_eq!(seen[0].previous, None);
        assert!(seen[0].completed_ids.is_empty());
        assert_eq!(seen[1].previous, Some(Value::String("first".to_string())));
        assert_eq!(seen[1].completed_ids, vec!["first"]);
        assert_eq!(seen[2].previous, Some(Value::String("second".to_string())));
        assert_eq!(seen[2].completed_ids, vec!["first", "second"]);
    }

    #[tokio::test]
    async fn invalid_references_never_admit_an_earlier_effect() {
        for reference in [
            "${steps.missing}",
            "${steps.}",
            "${steps.current}",
            "${steps.later}",
            "${previous}",
        ] {
            let first = reference == "${previous}";
            let mut wf = workflow(&["notify", "current", "later"]);
            if let WorkflowStep::Tool { name, .. } = &mut wf.steps[0] {
                *name = "notification_show".into();
            }
            let index = if first { 0 } else { 1 };
            if let WorkflowStep::Tool { args, .. } = &mut wf.steps[index] {
                *args = json!({"nested":[{"body":reference, "secret":"private-content"}]});
            }
            validate_workflow(&wf).unwrap(); // Still editable.
            let runner = RecordingRunner::new(None);
            let manual = execute_workflow(&wf, Value::Null, &runner)
                .await
                .unwrap_err();
            let scheduled = execute_scheduled_workflow(&wf, Value::Null, &runner, || {
                std::future::ready(Ok(false))
            })
            .await
            .unwrap_err();
            assert!(runner.seen.lock().unwrap().is_empty());
            assert_eq!(manual.to_string(), scheduled.to_string());
            assert!(manual.to_string().contains(&format!("第 {} 步", index + 1)));
            assert!(!manual.to_string().contains("private-content"));
        }
    }

    #[tokio::test]
    async fn binding_checks_ignore_keys_prompts_literals_and_runtime_values() {
        let wf: Workflow = serde_json::from_value(json!({
            "id":"valid","name":"test","steps":[
                {"id":"a.b","type":"ai","prompt":"${steps.absent}"},
                {"id":"use","type":"tool","name":"test","args":{
                    "${steps.absent}":["prefix ${steps.absent}", "${steps.a.b}", "${previous}", "${input}"]
                }},
                {"id":"again","type":"tool","name":"test","args":"${steps.a.b}"}
            ]
        })).unwrap();
        let runner = RecordingRunner::new(None);
        let run = execute_workflow(&wf, json!("${steps.absent}"), &runner)
            .await
            .unwrap();
        assert_eq!(run.status, WorkflowExecutionStatus::Completed);
        assert_eq!(runner.seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn executor_is_fail_fast_and_preserves_partial_timeline() {
        let workflow = workflow(&["first", "broken", "never"]);
        let runner = RecordingRunner::new(Some("broken"));

        let execution = execute_workflow(&workflow, Value::Null, &runner)
            .await
            .unwrap();

        assert_eq!(execution.status, WorkflowExecutionStatus::Failed);
        assert!(execution.can_retry(&workflow));
        assert_eq!(execution.steps.len(), 2);
        assert_eq!(execution.steps[0].status, WorkflowStepStatus::Completed);
        assert_eq!(execution.steps[1].status, WorkflowStepStatus::Failed);
        assert!(execution.steps[1]
            .error
            .as_deref()
            .unwrap()
            .contains("broken failed"));
        assert!(execution.output.is_none());
        assert!(execution
            .error
            .as_deref()
            .unwrap()
            .contains("broken failed"));

        let seen = runner.seen.lock().unwrap();
        assert_eq!(
            seen.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["first", "broken"]
        );
    }
    #[tokio::test]
    async fn unknown_side_effect_stops_workflow_and_disables_retry() {
        struct UnknownRunner(Mutex<Vec<String>>);
        impl WorkflowStepRunner for UnknownRunner {
            fn run<'a>(
                &'a self,
                step: &'a WorkflowStep,
                _: &'a WorkflowContext,
            ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
                Box::pin(async move {
                    self.0.lock().unwrap().push(step.id().to_owned());
                    if step.id() == "notify" {
                        Err(VoloError::OutcomeUnknown("callback timed out".into()))
                    } else {
                        Ok(Value::Null)
                    }
                })
            }
        }

        let runner = UnknownRunner(Mutex::new(vec![]));
        let workflow = workflow(&["prepare", "notify", "never"]);
        let execution = execute_workflow(&workflow, Value::Null, &runner)
            .await
            .unwrap();
        assert_eq!(execution.status, WorkflowExecutionStatus::Indeterminate);
        assert_eq!(execution.steps[0].status, WorkflowStepStatus::Completed);
        assert_eq!(execution.steps[1].status, WorkflowStepStatus::Indeterminate);
        assert_eq!(*runner.0.lock().unwrap(), vec!["prepare", "notify"]);
        assert!(execution.output.is_none());
        assert!(!execution.can_retry(&workflow));
        assert!(execution.error.unwrap().contains("不要自动重试"));
    }

    #[tokio::test]
    async fn retry_checks_only_completed_steps_and_defaults_to_no_replay() {
        let mut wf = workflow(&["first", "middle", "read", "broken", "never"]);
        // The failed step and unexecuted tail are not part of the prefix.
        for index in [3, 4] {
            wf.steps[index] = WorkflowStep::Ai {
                id: wf.steps[index].id().into(),
                prompt: "unused".into(),
            };
        }
        for (name, eligible) in [
            ("fs_read", true),
            ("clipboard_read", true),
            ("skill_load", true),
            ("notification_show", false),
            ("fs_write", false),
            ("clipboard_write", false),
            ("shell_open", false),
            ("mcp__server__fs_read", false),
            ("plugin__demo__tool__clipboard_read", false),
            ("future_tool", false),
            ("AI", false),
        ] {
            wf.steps[1] = if name == "AI" {
                WorkflowStep::Ai {
                    id: "middle".into(),
                    prompt: "mock".into(),
                }
            } else {
                WorkflowStep::Tool {
                    id: "middle".into(),
                    name: name.into(),
                    args: json!({}),
                }
            };
            let runner = RecordingRunner::new(Some("broken"));
            let run = execute_workflow(&wf, Value::Null, &runner).await.unwrap();
            assert_eq!(run.can_retry(&wf), eligible, "{name}");
        }
    }

    #[test]
    fn workflow_status_wire_values_keep_legacy_and_indeterminate_distinct() {
        for (wire, status) in [
            ("completed", WorkflowExecutionStatus::Completed),
            ("stopped", WorkflowExecutionStatus::Stopped),
            ("failed", WorkflowExecutionStatus::Failed),
            ("indeterminate", WorkflowExecutionStatus::Indeterminate),
        ] {
            assert_eq!(
                serde_json::from_value::<WorkflowExecutionStatus>(json!(wire)).unwrap(),
                status
            );
            assert_eq!(serde_json::to_value(status).unwrap(), json!(wire));
        }
    }
}
