<script setup lang="ts">
import { computed, onMounted, ref, shallowRef } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { formatAttemptTime, type AutomationAttempt } from '../automation/model';
import {
  formatWorkflowRunDuration, workflowStatusLabel,
  type WorkflowExecutionStatus, type WorkflowStepStatus,
} from '../workflow/model';

interface Audit {
  attemptId: string;
  startedAt: string;
  durationMs: number;
  status: WorkflowExecutionStatus;
  completedSteps: number;
  interruptedStep: WorkflowStepStatus | null;
}

// Mounted only for the expanded, keyed journal row. A late reply to a
// closed row cannot populate a new selection or overwrite a fresh page.
const props = defineProps<{ item: AutomationAttempt }>();
const detail = shallowRef<Audit | null>();
const failed = ref(false);
const stepSummary = computed(() => {
  if (!detail.value) return '';
  const { completedSteps, interruptedStep } = detail.value;
  if (interruptedStep) return `第 ${completedSteps + 1} 步${workflowStatusLabel(interruptedStep)}`;
  return completedSteps ? `已完成 ${completedSteps} 步` : '未记录已完成的步骤';
});

onMounted(async () => {
  const { id, automationId } = props.item;
  try {
    const result = await invoke<Audit | null>('automation_attempt_audit', { automationId, attemptId: id });
    if (result && result.attemptId !== id) failed.value = true;
    else detail.value = result;
  } catch {
    failed.value = true;
  }
});
</script>

<template>
  <div class="audit" role="status">
    <template v-if="detail">
      <strong>本地记录：{{ workflowStatusLabel(detail.status) }}</strong>
      <div>开始于 {{ formatAttemptTime(detail.startedAt) }}</div>
      <div>{{ stepSummary }} · 用时 {{ formatWorkflowRunDuration(detail.durationMs) }}</div>
      <div v-if="item.status === 'indeterminate'" class="caution">
        调度结果仍待核实。本地记录不能确认外部操作是否生效，请勿直接重跑。
      </div>
    </template>
    <div v-else-if="failed">未能读取本地详情，请收起后重试。</div>
    <div v-else-if="detail === null">没有与本次执行编号对应的本地详情。旧版记录无法精确关联。</div>
    <div v-else>正在读取本地详情…</div>
  </div>
</template>

<style scoped>
.audit { margin-top: 6px; padding: 8px 10px; border-radius: 8px; background: var(--bg-secondary); }
.audit strong { color: var(--text-primary); }
.caution { margin-top: 4px; color: var(--text-primary); }
</style>
