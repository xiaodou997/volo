import { computed, onScopeDispose, ref, shallowRef } from 'vue';
import type { WorkflowDefinition } from './model';

interface LibraryStore {
  list(): Promise<WorkflowDefinition[]>;
  save(workflow: WorkflowDefinition): Promise<WorkflowDefinition>;
  remove(id: string): Promise<string>;
}

// Back unmounts the editor, not the desktop command. Share only the in-flight
// write in this webview. No library, draft, or selection survives navigation.
const pending = shallowRef<Promise<string> | null>(null);

export function pendingWorkflowWrite() {
  return pending.value;
}

// Rust orders UTF-8 strings by scalar value, not locale or UTF-16 code unit.
function compareText(a: string, b: string): number {
  let offset = 0;
  for (const char of a) {
    const difference = char.codePointAt(0)! - (b.codePointAt(offset) ?? -1);
    if (difference) return difference;
    offset += char.length;
  }
  return offset - b.length;
}

function upsert(rows: WorkflowDefinition[], saved: WorkflowDefinition) {
  const next = rows.filter(item => item.id !== saved.id);
  const name = saved.name.toLowerCase();
  const index = next.findIndex(item =>
    (compareText(item.name.toLowerCase(), name) || compareText(item.id, saved.id)) > 0,
  );
  next.splice(index < 0 ? next.length : index, 0, saved);
  return next;
}

export function useWorkflowLibrary(
  store: LibraryStore,
  errorText: (error: unknown) => string,
) {
  const savedWorkflows = shallowRef<WorkflowDefinition[]>([]);
  const selectedWorkflowId = ref('');
  const selected = computed(() =>
    savedWorkflows.value.find(item => item.id === selectedWorkflowId.value),
  );
  const reading = ref(false);
  const storageBusy = computed(() => pending.value !== null);
  const storageStatus = ref('');
  const storageError = ref('');
  const listError = ref('');
  let revision = 0;
  let disposed = false;
  onScopeDispose(() => { disposed = true; });

  async function refreshWorkflows() {
    if (reading.value || disposed) return;
    reading.value = true;
    listError.value = '';
    try {
      while (!disposed) {
        // On remount, take a new snapshot only after the old command settles.
        // Its result is never a reason to load a definition into this draft.
        const previous = pending.value;
        if (previous) {
          const failure = await previous;
          if (disposed) return;
          if (failure) storageError.value = failure;
          if (pending.value) continue;
        }
        const before = revision;
        try {
          const snapshot = await store.list();
          if (disposed || before !== revision) continue;
          savedWorkflows.value = snapshot;
          if (!selected.value) selectedWorkflowId.value = '';
        } catch (error) {
          if (disposed || before !== revision) continue;
          listError.value = errorText(error) || '无法读取工作流列表';
        }
        break;
      }
    } finally {
      reading.value = false;
    }
  }

  async function write(apply: () => Promise<void>) {
    if (disposed || pending.value) return false;
    storageError.value = '';
    storageStatus.value = '';
    // Settle the shared barrier on either outcome. Invalidate an overlapping
    // snapshot, but never re-list after an ordinary acknowledged mutation.
    revision++;
    const work = apply().then(() => '', error => errorText(error) || '写入未确认，请刷新列表核对');
    pending.value = work;
    try {
      const failure = await work;
      if (disposed) return false;
      storageError.value = failure;
      return !failure;
    } finally {
      pending.value = null;
    }
  }

  function saveDefinition(workflow: WorkflowDefinition) {
    return write(async () => {
      const previous = selectedWorkflowId.value;
      const saved = await store.save(workflow);
      if (!saved || saved.id !== workflow.id || saved.name !== workflow.name ||
          !Array.isArray(saved.steps) || saved.steps.length !== workflow.steps.length ||
          !saved.steps.length || saved.steps.some((step, i) =>
            !step || step.id !== workflow.steps[i].id || step.type !== workflow.steps[i].type)) {
        throw new Error('保存回执不匹配，请刷新列表核对');
      }
      if (disposed) return;
      savedWorkflows.value = upsert(savedWorkflows.value, saved);
      selectedWorkflowId.value = saved.id;
      storageStatus.value = previous && previous !== saved.id
        ? '已另存为 ' + saved.name
        : '已保存 ' + saved.name;
    });
  }

  function deleteDefinition(workflow: WorkflowDefinition) {
    return write(async () => {
      if (await store.remove(workflow.id) !== workflow.id) {
        throw new Error('删除回执不匹配，请刷新列表核对');
      }
      if (disposed) return;
      savedWorkflows.value = savedWorkflows.value.filter(item => item.id !== workflow.id);
      selectedWorkflowId.value = '';
      storageStatus.value = '已删除 ' + workflow.name + '，编辑区内容已保留';
    });
  }

  return {
    savedWorkflows, selectedWorkflowId, selected, reading, storageBusy, storageStatus,
    storageError, listError, refreshWorkflows, saveDefinition, deleteDefinition,
  };
}
