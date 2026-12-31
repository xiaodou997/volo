import { onScopeDispose, ref, shallowRef } from 'vue';
import type { WorkflowRunRecord } from './model';

export function useRunHistory(
  load: () => Promise<WorkflowRunRecord[]>,
  errorText: (value: unknown) => string,
) {
  const runHistory = shallowRef<WorkflowRunRecord[]>([]);
  const historyBusy = ref(false);
  const historyError = ref('');
  let queued = false;
  let disposed = false;
  onScopeDispose(() => { disposed = true; });

  async function refreshRunHistory() {
    if (disposed) return;
    if (historyBusy.value) {
      // Opening the tab or finishing a run can invalidate an in-flight read.
      // Collapse a burst into one trailing read, not parallel directory scans.
      queued = true;
      return;
    }

    historyBusy.value = true;
    historyError.value = '';
    try {
      do {
        queued = false;
        try {
          const records = await load();
          if (!queued && !disposed) runHistory.value = records;
        } catch (error) {
          if (!queued && !disposed) historyError.value = errorText(error) || '读取运行记录失败';
        }
      } while (queued && !disposed);
    } finally {
      historyBusy.value = false;
    }
  }

  return { runHistory, historyBusy, historyError, refreshRunHistory };
}
