<script setup lang="ts">
import { computed, onUnmounted, ref, shallowRef, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import AutomationAudit from './AutomationAudit.vue';
import { attemptLabel, formatAttemptTime, type AutomationAttempt, type AutomationAttemptPage } from '../automation/model';

const props = defineProps<{ selectedId?: string }>();
const page = shallowRef<AutomationAttemptPage | null>(null);
const onlyCurrent = ref(Boolean(props.selectedId));
const unknownOnly = ref(false);
const filter = computed(() => onlyCurrent.value ? props.selectedId || null : null);
const cursors = ref<(string | null)[]>([null]);
const loading = ref(false);
const cancelling = ref(false);
defineExpose({ cancelling });
const notice = ref('');
const error = ref('');
const confirmId = ref('');
const expandedId = ref('');
const journal = ref<HTMLElement | null>(null);
let revision = 0;

async function read(path: (string | null)[] = [null], message = '') {
  const request = ++revision;
  confirmId.value = '';
  expandedId.value = '';
  notice.value = message;
  loading.value = true;
  error.value = '';
  try {
    const data = await invoke<AutomationAttemptPage>('automation_attempts', {
      automationId: filter.value, unknownOnly: unknownOnly.value, before: path[path.length - 1],
    });
    if (request !== revision) return;
    page.value = data;
    cursors.value = path;
    journal.value?.parentElement?.scrollTo?.({ top: 0 });
  } catch {
    if (request !== revision) return;
    page.value = null;
    error.value = '未能读取调度记录，请刷新重试。';
  } finally {
    if (request === revision) loading.value = false;
  }
}

watch(() => props.selectedId, id => {
  onlyCurrent.value = Boolean(id);
  unknownOnly.value = false;
  void read();
}, { immediate: true });
onUnmounted(() => { revision++; });

async function cancel(item: AutomationAttempt) {
  const running = item.status === 'running';
  if (cancelling.value || item.id !== confirmId.value || item.stopRequested) return;
  if (!running && item.status !== 'pending') return;
  const request = revision;
  cancelling.value = true;
  try {
    // Never reinterpret a stale "cancel queued" confirmation as a request
    // to stop a running workflow. They have different effects and guards.
    const changed = await invoke<boolean>(running ? 'automation_request_stop' : 'automation_cancel_pending', {
      automationId: item.automationId, attemptId: item.id,
    });
    if (request === revision) {
      const message = running
        ? (changed ? '已提交停止请求，请以执行记录中的最终状态为准。' : '任务状态已变化，未重复请求停止。')
        : (changed ? '已取消这一次，后续计划不变。' : '这次任务已不在队列，未执行取消。');
      await read(cursors.value, message);
    }
  } catch {
    if (request === revision) {
      confirmId.value = '';
      page.value = null;
      error.value = running ? '未收到停止请求的回执，请刷新核实状态。' : '未收到取消确认，请刷新核实状态。';
    }
  } finally {
    cancelling.value = false;
  }
}
</script>

<template>
  <section ref="journal" class="journal" aria-label="调度记录">
    <div class="tools">
      <button v-if="selectedId" :disabled="cancelling" :aria-pressed="onlyCurrent"
        @click="onlyCurrent = !onlyCurrent; read()">仅当前任务</button>
      <button :disabled="cancelling" :aria-pressed="unknownOnly"
        @click="unknownOnly = !unknownOnly; read()">仅待核实</button>
      <button class="refresh" :disabled="loading || cancelling" @click="read()">刷新记录</button>
    </div>
    <p class="scope">{{ filter || '全部任务' }} · 按入队顺序倒排 · 本地时间</p>
    <p v-if="notice" role="status">{{ notice }}</p>
    <p v-if="error" role="alert">{{ error }}</p>
    <p v-else-if="loading" role="status">正在读取记录…</p>
    <template v-else-if="page">
      <p v-if="page.hasUnknown" class="warning">有任务可能已经执行，但没有收到最终结果。请先核实，系统不会自动重试这一次。</p>
      <p v-if="!page.items.length" class="empty">{{ unknownOnly ? '没有需要核实的记录' : '还没有调度记录' }}</p>
      <div v-else class="entries">
        <article v-for="item in page.items" :key="item.id">
          <div class="line">
            <strong>{{ item.automationId }}</strong>
            <span :class="['badge', item.status]">{{ attemptLabel(item) }}</span>
          </div>
          <p>{{ item.workflowId }} · {{ item.attempt ? '第 ' + item.attempt + ' 次重试' : '正常调度' }}</p>
          <p v-if="item.attempt && item.scheduledFor === item.dueAt">旧记录未提供原计划时间</p>
          <p v-else><span>原计划</span> {{ formatAttemptTime(item.scheduledFor) }}</p>
          <p v-if="item.attempt"><span>重试到期</span> {{ formatAttemptTime(item.dueAt) }}</p>
          <p v-if="item.status === 'running'">{{ item.stopRequested ? '等待当前步骤返回。请刷新记录查看结果。' : '已领取，尚无最终结果。' }}</p>
          <p v-else-if="item.status === 'cancelled' && item.workflowChanged">工作流步骤已变更，本次重试未执行。下次按正常计划运行。</p>
          <p v-else-if="item.stopRequested && item.status === 'completed'">任务已执行完成，停止请求未能阻止本次执行。</p>
          <p v-else-if="item.stopRequested && item.status === 'failed'">本次执行失败，已收到停止请求，不自动重试。</p>
          <p v-else-if="item.stopRequested && item.status === 'cancelled'">未执行的步骤已跳过，已完成的操作不会撤回。</p>
          <details>
            <summary>执行编号</summary>
            <code>{{ item.id }}</code>
          </details>
          <template v-if="['completed', 'failed', 'indeterminate'].includes(item.status)
            || (item.status === 'cancelled' && item.stopRequested && !item.workflowChanged)">
            <button :aria-expanded="expandedId === item.id" @click="expandedId = expandedId === item.id ? '' : item.id">
              {{ expandedId === item.id ? '收起详情' : '查看本地详情' }}
            </button>
            <AutomationAudit v-if="expandedId === item.id" :item="item" />
          </template>
          <template v-if="item.status === 'pending' || (item.status === 'running' && !item.stopRequested)">
            <div v-if="confirmId === item.id" class="tools">
              <p v-if="item.status === 'running'">停止后续步骤？当前步骤会继续，已完成的操作不会撤回。下次正常调度不受影响。</p>
              <p v-else>{{ item.attempt ? '取消这次重试？下次正常调度不受影响。' : '只取消这一次，保留后续计划？' }}</p>
              <button :disabled="cancelling" @click="confirmId = ''">返回</button>
              <button class="danger" :disabled="cancelling" @click="cancel(item)">
                {{ item.status === 'running' ? '确认请求停止' : '确认取消' }}
              </button>
            </div>
            <button v-else :disabled="cancelling" @click="confirmId = item.id">
              {{ item.status === 'running' ? '停止后续步骤' : item.attempt ? '取消本次重试' : '取消本次排队' }}
            </button>
          </template>
        </article>
      </div>
      <nav v-if="page.nextBefore || cursors.length > 1" class="tools" aria-label="调度记录翻页">
        <button :disabled="cancelling || cursors.length === 1" @click="read(cursors.slice(0, -1))">较新</button>
        <span>第 {{ cursors.length }} 页</span>
        <button :disabled="cancelling || !page.nextBefore" @click="read([...cursors, page.nextBefore])">较早</button>
      </nav>
    </template>
  </section>
</template>

<style scoped>
.journal { font-size: 12px; color: var(--text-secondary); line-height: 1.5; overflow-wrap: anywhere; }
.tools, .line { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.line { justify-content: space-between; }
.line strong { font-size: 13px; color: var(--text-primary); }
p { margin: 4px 0; }
.scope, summary { color: var(--text-secondary); font-size: 11px; }
.scope { margin: 8px 0; }
button { font: inherit; font-size: 11px; cursor: pointer; border: 1px solid var(--border-color); border-radius: 7px; padding: 4px 8px; background: var(--bg-secondary); color: var(--text-primary); }
button:hover { background: var(--bg-hover); }
button[aria-pressed="true"] { color: var(--text-primary); border-color: var(--accent-color); background: color-mix(in srgb, var(--accent-color) 10%, transparent); }
button:disabled { opacity: .55; cursor: default; }
.refresh { margin-left: auto; }
.badge { font-size: 11px; font-weight: 600; }
.completed { color: color-mix(in srgb, #2eab6f 58%, var(--text-primary)); }
.pending, .running { color: color-mix(in srgb, var(--accent-color) 60%, var(--text-primary)); }
.failed, .danger, [role="alert"] { color: color-mix(in srgb, var(--danger-color) 65%, var(--text-primary)); }
.indeterminate { color: color-mix(in srgb, #eea220 52%, var(--text-primary)); }
.warning { color: var(--text-primary); padding: 8px 10px; border-radius: 8px; background: color-mix(in srgb, var(--warning-color, #eea220) 12%, transparent); }
.empty { text-align: center; padding: 24px 0; }
article { border-bottom: 1px solid var(--border-color); padding: 12px 0; }
article p span { display: inline-block; min-width: 4.5em; }
details { margin: 5px 0; }
summary { cursor: pointer; width: fit-content; }
code { -webkit-user-select: text; user-select: text; font-size: 11px; }
nav { margin: 10px 0; justify-content: space-between; }
</style>
