export type PermissionPreflightStatus =
  | 'ready'
  | 'missing'
  | 'runtime'
  | 'invalid'
  | 'unsupported';

export interface PermissionPreflightRequirement {
  stepId: string;
  toolName: string;
  capability: string;
  resource?: string;
  risk: 'low' | 'medium' | 'high' | 'critical';
  description: string;
  status: PermissionPreflightStatus;
  note?: string;
}

export interface AutomationPermissionPreflight {
  workflowId: string;
  ready: boolean;
  fullyVerified: boolean;
  readyCount: number;
  missingCount: number;
  runtimeCount: number;
  blockerCount: number;
  requirements: PermissionPreflightRequirement[];
}

export interface IntervalAutomationTrigger {
  type: 'interval';
  everyMinutes: number;
}

export interface DailyAutomationTrigger {
  type: 'daily';
  hour: number;
  minute: number;
}

export type AutomationTrigger = IntervalAutomationTrigger | DailyAutomationTrigger;

export interface AutomationRetryPolicy {
  maxRetries: number;
  backoffMinutes: number;
}

export interface AutomationRetryState {
  attempt: number;
  retryAt: string;
}

export interface WorkflowAutomation {
  id: string;
  workflowId: string;
  enabled: boolean;
  trigger: AutomationTrigger;
  retryPolicy?: AutomationRetryPolicy;
}

export interface AutomationRecord extends WorkflowAutomation {
  revision: string;
  nextRunAt?: string;
  retryState?: AutomationRetryState;
}

export type AutomationTarget = Pick<AutomationRecord, 'id' | 'workflowId' | 'revision'>;

function validateAutomationIdentity(id: string, workflowId: string) {
  if (!id.trim()) {
    throw new Error('Automation id 不能为空');
  }
  if (id.trim() !== id) {
    throw new Error('Automation id 不能包含首尾空白');
  }
  if (!workflowId.trim()) {
    throw new Error('请选择一个已保存的 Workflow');
  }
}

export function buildRetryPolicy(
  maxRetries: number,
  backoffMinutes: number,
): AutomationRetryPolicy {
  if (!Number.isInteger(maxRetries) || maxRetries < 1 || maxRetries > 10) {
    throw new Error('最大重试次数必须是 1 到 10 之间的整数');
  }
  if (!Number.isInteger(backoffMinutes) || backoffMinutes < 1 || backoffMinutes > 1440) {
    throw new Error('重试间隔必须是 1 到 1440 分钟之间的整数');
  }
  return { maxRetries, backoffMinutes };
}

export function buildIntervalAutomation(
  id: string,
  workflowId: string,
  everyMinutes: number,
  enabled: boolean,
  retryPolicy?: AutomationRetryPolicy,
): WorkflowAutomation {
  validateAutomationIdentity(id, workflowId);
  if (!Number.isInteger(everyMinutes) || everyMinutes < 1 || everyMinutes > 525_600) {
    throw new Error('运行间隔必须是 1 到 525600 分钟之间的整数');
  }

  return {
    id,
    workflowId,
    enabled,
    trigger: {
      type: 'interval',
      everyMinutes,
    },
    ...(retryPolicy ? { retryPolicy } : {}),
  };
}

export function buildDailyAutomation(
  id: string,
  workflowId: string,
  hour: number,
  minute: number,
  enabled: boolean,
  retryPolicy?: AutomationRetryPolicy,
): WorkflowAutomation {
  validateAutomationIdentity(id, workflowId);
  if (
    !Number.isInteger(hour) ||
    !Number.isInteger(minute) ||
    hour < 0 ||
    hour > 23 ||
    minute < 0 ||
    minute > 59
  ) {
    throw new Error('每日运行时间必须是有效的 HH:mm');
  }

  return {
    id,
    workflowId,
    enabled,
    trigger: {
      type: 'daily',
      hour,
      minute,
    },
    ...(retryPolicy ? { retryPolicy } : {}),
  };
}

export function parseDailyTime(value: string): { hour: number; minute: number } {
  const match = /^(\d{2}):(\d{2})$/.exec(value);
  if (!match) {
    throw new Error('每日运行时间必须是有效的 HH:mm');
  }
  const hour = Number(match[1]);
  const minute = Number(match[2]);
  if (hour > 23 || minute > 59) {
    throw new Error('每日运行时间必须是有效的 HH:mm');
  }
  return { hour, minute };
}

export function formatDailyTime(hour: number, minute: number): string {
  return `${String(hour).padStart(2, '0')}:${String(minute).padStart(2, '0')}`;
}

export function formatAutomationNextRun(value?: string): string {
  if (!value) return '—';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return date.toLocaleString(undefined, {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });
}

export function automationTriggerLabel(record: WorkflowAutomation): string {
  if (record.trigger.type === 'daily') {
    return `每天 ${formatDailyTime(record.trigger.hour, record.trigger.minute)}`;
  }

  const minutes = record.trigger.everyMinutes;
  if (minutes < 60) return `每 ${minutes} 分钟`;
  if (minutes % 1440 === 0) return `每 ${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `每 ${minutes / 60} 小时`;
  return `每 ${minutes} 分钟`;
}


export function automationRetryLabel(record: AutomationRecord): string {
  if (record.retryState) {
    return `第 ${record.retryState.attempt} 次重试 · ${formatAutomationNextRun(record.retryState.retryAt)}`;
  }
  if (record.retryPolicy) {
    return `失败后最多重试 ${record.retryPolicy.maxRetries} 次 · 间隔 ${record.retryPolicy.backoffMinutes} 分钟`;
  }
  return '不重试';
}

export interface AutomationAttempt {
  id: string;
  automationId: string;
  workflowId: string;
  scheduledFor: string;
  dueAt: string;
  attempt: number;
  status: 'pending' | 'running' | 'completed' | 'failed' | 'indeterminate' | 'cancelled';
  stopRequested?: boolean;
  workflowChanged?: boolean;
}

export interface AutomationAttemptPage {
  items: AutomationAttempt[];
  nextBefore: string | null;
  hasUnknown: boolean;
}

export function attemptLabel(
  { status, attempt, stopRequested, workflowChanged }: Pick<AutomationAttempt, 'status' | 'attempt' | 'stopRequested' | 'workflowChanged'>,
): string {
  switch (status) {
    case 'pending': return attempt > 0 ? '等待重试' : '排队中';
    case 'running': return stopRequested ? '已请求停止' : '已开始';
    case 'completed': return '执行完成';
    case 'failed': return '执行失败';
    case 'cancelled':
      if (workflowChanged) return '已跳过重试';
      return stopRequested ? '已停止' : '已取消';
    case 'indeterminate': return '结果待核实';
    default: return '未知状态';
  }
}

export function formatAttemptTime(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return '时间未知';
  return date.toLocaleString('zh-CN', {
    year: 'numeric', month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false,
  });
}
