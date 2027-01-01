import { computed, ref, shallowRef } from 'vue';
import type { AutomationRecord, WorkflowAutomation } from './model';

interface AutomationStore {
  list(): Promise<AutomationRecord[]>;
  save(automation: WorkflowAutomation): Promise<AutomationRecord>;
  remove(id: string): Promise<void>;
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
      const saved = await store.save(automation);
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
      resetDraft();
      status.value = `已删除 ${record.id}`;
      await readList();
    } finally {
      busy.value = false;
    }
  }

  return {
    records, selectedAutomationId, selectedRecord, overviewError, status, busy,
    refreshOverview, saveRecord, deleteRecord,
  };
}
