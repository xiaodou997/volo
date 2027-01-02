import { onScopeDispose, ref, shallowRef } from 'vue';
import type { WorkflowRunRecord } from './model';

export function useRunHistory(
  load: () => Promise<WorkflowRunRecord[]>,
  errorText: (value: unknown) => string,
) {
  const historyOpen = ref(false);
  const runHistory = shallowRef<WorkflowRunRecord[]>([]);
  const historyBusy = ref(false);
  const historyError = ref('');
  let queued = false;
  let disposed = false;
  onScopeDispose(() => {
    disposed = true;
    closeRunHistory();
  });

  function openRunHistory() {
    if (disposed || historyOpen.value) return;
    historyOpen.value = true;
    return refreshRunHistory();
  }

  function closeRunHistory() {
    if (!historyOpen.value) return;
    historyOpen.value = false;
    // A desktop read already in flight stays busy. Reopening before it
    // settles queues a fresh read instead of reusing its result.
    queued = false;
    runHistory.value = [];
    historyError.value = '';
  }

  async function refreshRunHistory() {
    if (!historyOpen.value) return;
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
          if (!queued && historyOpen.value) runHistory.value = records;
        } catch (error) {
          if (!queued && historyOpen.value) {
            runHistory.value = [];
            historyError.value = errorText(error) || '读取运行记录失败';
          }
        }
      } while (queued && historyOpen.value);
    } finally {
      historyBusy.value = false;
    }
  }

  return {
    historyOpen, runHistory, historyBusy, historyError,
    openRunHistory, closeRunHistory, refreshRunHistory,
  };
}
