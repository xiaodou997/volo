import { ref, shallowRef, watch, type Ref } from 'vue';
import type { AutomationPermissionPreflight } from './model';

export function useAutomationPreflight(
  workflowId: Ref<string>,
  permissionRevision: () => number,
  check: (id: string) => Promise<AutomationPermissionPreflight>,
  errorText: (value: unknown) => string,
) {
  const preflight = shallowRef<AutomationPermissionPreflight | null>(null);
  const preflightBusy = ref(false);
  const preflightError = ref('');
  const request = ref(0);

  watch(
    [workflowId, permissionRevision, request],
    async ([id], _, onCleanup) => {
      preflight.value = null;
      preflightError.value = '';
      preflightBusy.value = !!id;
      if (!id) return;

      // The same workflow can be selected again or its grants can change
      // before IPC completes. Only the latest check owns the card.
      let current = true;
      onCleanup(() => { current = false; });
      try {
        const result = await check(id);
        if (!current) return;
        if (result.workflowId !== id) {
          throw new Error('预检结果与当前工作流不符，请重新检查。');
        }
        preflight.value = result;
      } catch (error) {
        if (current) preflightError.value = errorText(error) || '权限预检失败';
      } finally {
        if (current) preflightBusy.value = false;
      }
    },
    { immediate: true, flush: 'sync' },
  );

  function refreshPreflight() {
    request.value++;
  }

  return { preflight, preflightBusy, preflightError, refreshPreflight };
}
