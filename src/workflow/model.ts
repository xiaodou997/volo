export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

export interface WorkflowToolStep {
  type: 'tool';
  id: string;
  name: string;
  args?: JsonValue;
}

export interface WorkflowAiStep {
  type: 'ai';
  id: string;
  prompt: string;
}

export type WorkflowStep = WorkflowToolStep | WorkflowAiStep;

export interface WorkflowDefinition {
  id: string;
  name: string;
  steps: WorkflowStep[];
}

export interface WorkflowOption {
  id: string;
  name: string;
}

export type WorkflowStepStatus = 'completed' | 'failed' | 'indeterminate';
export type WorkflowExecutionStatus = WorkflowStepStatus | 'stopped';
export type WorkflowRunSource = 'manual' | 'automation';

// Execution 是后端 IPC 返回的只读展示 DTO。output 对 UI 来说只需要格式化展示，
// 使用 unknown 可避免 Vue 模板对递归 JsonValue 做深层类型展开；Workflow 定义/Input
// 仍保持严格 JsonValue 约束。
export interface WorkflowStepExecution {
  stepId: string;
  status: WorkflowStepStatus;
  output?: unknown;
  error?: string;
}

export interface WorkflowExecution {
  workflowId: string;
  status: WorkflowExecutionStatus;
  failedAfterEffect?: boolean;
  steps: WorkflowStepExecution[];
  output?: unknown;
  error?: string;
}

// 持久化执行历史有意只包含审计元数据，不包含 input / step output / final output。
export interface WorkflowRunStepRecord {
  stepId: string;
  status: WorkflowStepStatus;
  error?: string;
}

export interface WorkflowRunRecord {
  id: string;
  workflowId: string;
  workflowName: string;
  source: WorkflowRunSource;
  automationId?: string;
  scheduledFor?: string;
  retryAttempt?: number;
  retryBlockedByPriorStep?: boolean;
  startedAt: string;
  finishedAt: string;
  durationMs: number;
  status: WorkflowExecutionStatus;
  steps: WorkflowRunStepRecord[];
  error?: string;
}

export const DEFAULT_WORKFLOW: WorkflowDefinition = {
  id: 'clipboard-notify',
  name: 'Clipboard Notify',
  steps: [
    {
      type: 'tool',
      id: 'read',
      name: 'clipboard_read',
      args: {},
    },
    {
      type: 'tool',
      id: 'notify',
      name: 'notification_show',
      args: {
        title: 'Volo Workflow',
        body: '${steps.read}',
      },
    },
  ],
};

export const DEFAULT_WORKFLOW_TEXT = JSON.stringify(DEFAULT_WORKFLOW, null, 2);
export const DEFAULT_WORKFLOW_INPUT = '{}';

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

export function parseWorkflowDefinition(text: string): WorkflowDefinition {
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch (error) {
    throw new Error(`Workflow JSON 解析失败: ${error instanceof Error ? error.message : String(error)}`);
  }

  if (!isRecord(value) || typeof value.id !== 'string' || typeof value.name !== 'string' || !Array.isArray(value.steps)) {
    throw new Error('Workflow 必须包含字符串 id、name 和 steps 数组');
  }

  return value as unknown as WorkflowDefinition;
}

export function parseWorkflowInput(text: string): JsonValue {
  if (!text.trim()) return null;
  try {
    return JSON.parse(text) as JsonValue;
  } catch (error) {
    throw new Error(`Input JSON 解析失败: ${error instanceof Error ? error.message : String(error)}`);
  }
}

export function toWorkflowOptions(workflows: readonly WorkflowDefinition[]): WorkflowOption[] {
  return workflows.map(({ id, name }) => ({ id, name }));
}

export function formatWorkflowValue(value: unknown, maxChars = 1200): string {
  if (value === undefined) return '';

  let rendered: string;
  if (typeof value === 'string') {
    rendered = value;
  } else {
    rendered = JSON.stringify(value, null, 2) ?? String(value);
  }

  if (rendered.length <= maxChars) return rendered;
  return `${rendered.slice(0, maxChars)}…`;
}

export function formatWorkflowRunDuration(durationMs: number): string {
  if (durationMs < 1000) return `${durationMs} ms`;
  if (durationMs < 60_000) {
    const seconds = Math.round(durationMs / 100) / 10;
    return `${seconds} s`;
  }

  const minutes = Math.floor(durationMs / 60_000);
  const seconds = Math.floor((durationMs % 60_000) / 1000);
  return seconds > 0 ? `${minutes}m ${seconds}s` : `${minutes}m`;
}

export function workflowStatusLabel(status: WorkflowExecutionStatus): string {
  switch (status) {
    case 'completed': return '完成';
    case 'stopped': return '已停止';
    case 'failed': return '失败';
    case 'indeterminate': return '结果未知';
  }
}

export function workflowRunFailedStep(run: WorkflowRunRecord): WorkflowRunStepRecord | null {
  return run.steps.find((step) => step.status !== 'completed') ?? null;
}

export function workflowRunErrorText(run: WorkflowRunRecord): string {
  const error = workflowRunFailedStep(run)?.error || run.error;
  if (run.status === 'failed' && run.source === 'automation' && run.retryBlockedByPriorStep) {
    return `前面已有操作完成，为避免重复，本次不自动重试。${error || '执行失败'}`;
  }
  if (error) return error;
  return run.status === 'indeterminate' ? '执行结果未知，请先核实，不要自动重试' : run.status === 'failed' ? '执行失败' : '';
}

export function workflowStepLabel(workflow: WorkflowDefinition | null, stepId: string): string {
  const step = workflow?.steps.find((item) => item.id === stepId);
  if (!step) return stepId;
  return step.type === 'tool' ? `${stepId} · ${step.name}` : `${stepId} · AI`;
}
