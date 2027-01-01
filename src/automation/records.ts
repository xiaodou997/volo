import { computed, ref, shallowRef } from 'vue';
import type { AutomationRecord, AutomationTarget, WorkflowAutomation } from './model';

interface AutomationStore {
  list(): Promise<AutomationRecord[]>;
  save(automation: WorkflowAutomation, expected: AutomationTarget | null): Promise<AutomationRecord>;
  remove(expected: AutomationTarget): Promise<AutomationTarget>;
}

export function canSaveAutomation(
  listed: boolean,
  draft: Pick<WorkflowAutomation, 'id' | 'workflowId' | 'enabled'>,
  original: WorkflowAutomation | null,
) {
  return listed || (!draft.enabled && !!original &&
    original.id === draft.id && original.workflowId === draft.workflowId);
}

function target({ id, workflowId, revision }: AutomationRecord): AutomationTarget {
  if (typeof revision !== 'string' || !revision) throw new Error('缺少计划版本，请刷新并重新载入。');
  return { id, workflowId, revision };
}

function sameTarget(a: AutomationTarget, b: AutomationTarget) {
  return a.id === b.id && a.workflowId === b.workflowId && a.revision === b.revision;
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
  const original = shallowRef<AutomationRecord | null>(null);
  function beginDraft(record: AutomationRecord | null) {
    original.value = record;
  }
  const draftConflict = computed(() => !!original.value &&
    (!selectedRecord.value || !sameTarget(original.value, selectedRecord.value)));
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
      const expected = original.value?.id === automation.id ? target(original.value) : null;
      const saved = await store.save(automation, expected);
      if (!saved || !matchesDraft(saved, automation) || typeof saved.revision !== 'string' || !saved.revision) {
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
    const record = original.value;
    if (busy.value || !record) return;
    busy.value = true;
    status.value = '';
    try {
      if (draftConflict.value) throw new Error('计划已变更，请重新载入后再删除。');
      const expected = target(record);
      const removed = await store.remove(expected);
      if (!removed || !sameTarget(expected, removed)) {
        throw new Error('删除回执不匹配，请刷新并核对计划。');
      }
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
    original, draftConflict, beginDraft, refreshOverview, saveRecord, deleteRecord,
  };
}
