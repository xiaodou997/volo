import { computed, ref, shallowRef } from 'vue';
import type { AutomationRecord, WorkflowAutomation } from './model';

interface AutomationStore {
  list(): Promise<AutomationRecord[]>;
  save(automation: WorkflowAutomation, expected: WorkflowAutomation | null): Promise<AutomationRecord>;
  remove(id: string): Promise<void>;
}

export function canSaveAutomation(
  listed: boolean,
  draft: Pick<WorkflowAutomation, 'id' | 'workflowId' | 'enabled'>,
  original: WorkflowAutomation | null,
) {
  return listed || (!draft.enabled && !!original &&
    original.id === draft.id && original.workflowId === draft.workflowId);
}

function definition({ id, workflowId, enabled, trigger, retryPolicy }: AutomationRecord): WorkflowAutomation {
  return { id, workflowId, enabled, trigger, ...(retryPolicy ? { retryPolicy } : {}) };
}

function matchesDraft(saved: AutomationRecord, draft: WorkflowAutomation) {
  const a = saved.trigger;
  const b = draft.trigger;
  return saved.id === draft.id && saved.workflowId === draft.workflowId &&
    saved.enabled === draft.enabled &&
    saved.retryPolicy?.maxRetries === draft.retryPolicy?.maxRetries &&
    saved.retryPolicy?.backoffMinutes === draft.retryPolicy?.backoffMinutes &&
    (b.type === 'daily'
      ? a?.type === 'daily' && a.hour === b.hour && a.minute === b.minute
      : a?.type === 'interval' && a.everyMinutes === b.everyMinutes);
}

export function useAutomationRecords(
  store: AutomationStore,
  errorText: (value: unknown) => string,
) {
  const records = shallowRef<AutomationRecord[]>([]);
  const selectedAutomationId = ref('');
  const selectedRecord = computed(
    () => records.value.find((record) => record.id === selectedAutomationId.value) ?? null,
  );
  // Refreshing the overview must never rebase an open draft on another
  // editor's changes. Only explicit loads and acknowledged saves do that.
  const original = shallowRef<WorkflowAutomation | null>(null);
  function beginDraft(record: AutomationRecord | null) {
    original.value = record && definition(record);
  }
  const overviewError = ref('');
  const status = ref('');
  const busy = ref(false);

  // Keep the acknowledged write and its subsequent read in separate error
  // domains. Retrying this read never repeats a write or reloads the draft.
  async function readList() {
    overviewError.value = '';
    try {
      records.value = await store.list();
      if (!selectedRecord.value) selectedAutomationId.value = '';
    } catch (error) {
      overviewError.value = errorText(error) || '读取调度状态失败';
    }
  }

  async function refreshOverview() {
    if (busy.value) return;
    busy.value = true;
    try {
      await readList();
    } finally {
      busy.value = false;
    }
  }

  async function saveRecord(automation: WorkflowAutomation) {
    if (busy.value) return;
    busy.value = true;
    status.value = '';
    try {
      const previousId = selectedAutomationId.value;
      const expected = original.value?.id === automation.id ? original.value : null;
      const saved = await store.save(automation, expected);
      if (!saved || !matchesDraft(saved, automation)) {
        throw new Error('保存回执不匹配，请刷新并核对计划。');
      }
      beginDraft(saved);
      records.value = [...records.value.filter((item) => item.id !== saved.id), saved];
      selectedAutomationId.value = saved.id;
      status.value = previousId && previousId !== saved.id
        ? `已另存为 ${saved.id}`
        : `已保存 ${saved.id}`;
      await readList();
    } finally {
      busy.value = false;
    }
  }

  async function deleteRecord(resetDraft: () => void) {
    const record = selectedRecord.value;
    if (busy.value || !record) return;
    busy.value = true;
    status.value = '';
    try {
      await store.remove(record.id);
      records.value = records.value.filter((item) => item.id !== record.id);
      selectedAutomationId.value = '';
      beginDraft(null);
      resetDraft();
      status.value = `已删除 ${record.id}`;
      await readList();
    } finally {
      busy.value = false;
    }
  }

  return {
    records, selectedAutomationId, selectedRecord, overviewError, status, busy,
    original, beginDraft, refreshOverview, saveRecord, deleteRecord,
  };
}
