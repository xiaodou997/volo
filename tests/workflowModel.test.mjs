import assert from 'node:assert/strict';
import test from 'node:test';
import { effectScope } from 'vue';
import { useRunHistory } from '../src/workflow/history.ts';
import { pendingWorkflowWrite, useWorkflowLibrary } from '../src/workflow/library.ts';

import {
  DEFAULT_WORKFLOW_TEXT,
  formatWorkflowRunDuration,
  formatWorkflowValue,
  parseWorkflowDefinition,
  parseWorkflowInput,
  toWorkflowOptions,
  workflowRunErrorText,
  workflowRunFailedStep,
  workflowStepLabel,
  workflowStatusLabel,
} from '../src/workflow/model.ts';

test('history reads only on entry or visible refresh, never for hidden run completions', async () => {
  const scope = effectScope();
  let calls = 0;
  const history = scope.run(() => useRunHistory(async () => [{ id: ++calls }], String));
  assert.equal(history.historyOpen.value, false);
  for (let i = 0; i < 3; i++) await history.refreshRunHistory();
  assert.equal(calls, 0);

  await history.openRunHistory();
  await history.openRunHistory();
  assert.deepEqual(history.runHistory.value, [{ id: 1 }]);
  await history.refreshRunHistory();
  assert.deepEqual(history.runHistory.value, [{ id: 2 }]);
  history.closeRunHistory();
  await history.refreshRunHistory();
  assert.deepEqual(history.runHistory.value, []);
  await history.openRunHistory();
  assert.deepEqual(history.runHistory.value, [{ id: 3 }]);
  scope.stop();
  assert.deepEqual(history.runHistory.value, []);
});

function deferredHistory() {
  const scope = effectScope();
  const reads = [];
  const history = scope.run(() => useRunHistory(() => {
    const read = Promise.withResolvers();
    reads.push(read);
    return read.promise;
  }, String));
  return { scope, reads, history };
}

test('reselecting history does not queue a scan, and refresh failure clears the old count', async () => {
  const { scope, reads, history } = deferredHistory();
  const first = history.openRunHistory();
  void history.openRunHistory();
  reads[0].resolve([{ id: 'previous' }]);
  await first;
  assert.equal(reads.length, 1);
  assert.equal(history.runHistory.value.length, 1);
  const refresh = history.refreshRunHistory();
  reads[1].reject('offline');
  await refresh;
  assert.equal(history.historyError.value, 'offline');
  assert.deepEqual(history.runHistory.value, []);
  history.closeRunHistory();
  assert.equal(history.historyError.value, '');
  scope.stop();
});

test('leaving history drops queued work and a quick return waits for one fresh read', async () => {
  const { scope, reads, history } = deferredHistory();
  const first = history.openRunHistory();
  void history.refreshRunHistory();
  history.closeRunHistory();
  reads[0].resolve([{ id: 'hidden' }]);
  await first;
  assert.deepEqual(history.runHistory.value, []);
  assert.equal(reads.length, 1);
  assert.equal(history.historyBusy.value, false);

  const second = history.openRunHistory();
  history.closeRunHistory();
  void history.openRunHistory();
  void history.openRunHistory();
  assert.equal(reads.length, 2);
  reads[1].reject('from the previous visit');
  await Promise.resolve();
  assert.equal(reads.length, 3);
  assert.equal(history.historyError.value, '');
  reads[2].resolve([{ id: 'fresh' }]);
  await second;
  assert.deepEqual(history.runHistory.value, [{ id: 'fresh' }]);
  scope.stop();
});

test('overlapping history requests discard stale reads and coalesce a burst into one follow-up', async () => {
  const { scope, reads, history } = deferredHistory();
  const done = history.openRunHistory();
  for (let i = 0; i < 10; i++) void history.refreshRunHistory();
  assert.equal(reads.length, 1);
  reads[0].resolve([{ status: 'completed' }]);
  await Promise.resolve();
  assert.equal(reads.length, 2);
  assert.equal(history.historyBusy.value, true);
  assert.deepEqual(history.runHistory.value, []);

  void history.refreshRunHistory();
  reads[1].reject('superseded failure');
  await Promise.resolve();
  assert.equal(reads.length, 3);
  assert.equal(history.historyError.value, '');
  reads[2].resolve([{ status: 'stopped' }]);
  await done;
  assert.equal(history.historyBusy.value, false);
  assert.deepEqual(history.runHistory.value, [{ status: 'stopped' }]);
  scope.stop();
});

test('history can retry after a read error and stops refreshing when the editor closes', async () => {
  const scope = effectScope();
  let calls = 0;
  const history = scope.run(() => useRunHistory(async () => {
    if (++calls === 1) throw 'unavailable';
    return [{ id: calls }];
  }, String));
  await history.openRunHistory();
  assert.equal(history.historyError.value, 'unavailable');
  assert.equal(history.historyBusy.value, false);
  await history.refreshRunHistory();
  assert.equal(history.historyError.value, '');
  assert.deepEqual(history.runHistory.value, [{ id: 2 }]);

  const pending = history.refreshRunHistory();
  void history.refreshRunHistory();
  scope.stop();
  await pending;
  await history.openRunHistory();
  await history.refreshRunHistory();
  assert.equal(calls, 3);
  assert.equal(history.historyOpen.value, false);
  assert.deepEqual(history.runHistory.value, []);
});

test('stopping between steps is not a workflow failure', () => {
  const run = { status: 'stopped', steps: [{ stepId: 'read', status: 'completed' }] };
  assert.equal(workflowStatusLabel(run.status), '已停止');
  assert.equal(workflowRunFailedStep(run), null);
  assert.equal(workflowRunErrorText(run), '');
});

test('default workflow parses and demonstrates a typed step binding', () => {
  const workflow = parseWorkflowDefinition(DEFAULT_WORKFLOW_TEXT);
  assert.equal(workflow.id, 'clipboard-notify');
  assert.equal(workflow.steps.length, 2);
  assert.equal(workflow.steps[1].type, 'tool');
  assert.equal(workflow.steps[1].args.body, '${steps.read}');
});

test('workflow input keeps JSON types and blank input becomes null', () => {
  assert.deepEqual(parseWorkflowInput('{"count":2,"enabled":true}'), {
    count: 2,
    enabled: true,
  });
  assert.equal(parseWorkflowInput('   '), null);
});

test('invalid workflow JSON produces a user-facing parse error', () => {
  assert.throws(() => parseWorkflowDefinition('{bad'), /Workflow JSON 解析失败/);
  assert.throws(
    () => parseWorkflowDefinition('{"id":"x","name":"X"}'),
    /steps 数组/,
  );
});

test('saved workflow options stay flat and do not expose recursive steps', () => {
  const workflow = parseWorkflowDefinition(DEFAULT_WORKFLOW_TEXT);
  assert.deepEqual(toWorkflowOptions([workflow]), [
    { id: 'clipboard-notify', name: 'Clipboard Notify' },
  ]);
});

test('formatting preserves strings and truncates large structured values', () => {
  assert.equal(formatWorkflowValue('hello'), 'hello');
  const rendered = formatWorkflowValue({ text: 'x'.repeat(100) }, 30);
  assert.equal(rendered.endsWith('…'), true);
  assert.equal(rendered.length, 31);
});

test('run duration formatting stays compact across millisecond, second and minute ranges', () => {
  assert.equal(formatWorkflowRunDuration(420), '420 ms');
  assert.equal(formatWorkflowRunDuration(1500), '1.5 s');
  assert.equal(formatWorkflowRunDuration(12_040), '12 s');
  assert.equal(formatWorkflowRunDuration(60_000), '1m');
  assert.equal(formatWorkflowRunDuration(62_000), '1m 2s');
});

test('run failure helpers prefer the failed step and do not require persisted outputs', () => {
  const run = {
    id: 'run-1',
    workflowId: 'demo',
    workflowName: 'Demo',
    startedAt: '2026-09-17T00:00:00.000Z',
    finishedAt: '2026-09-17T00:00:00.500Z',
    durationMs: 500,
    status: 'failed',
    steps: [
      { stepId: 'read', status: 'completed' },
      { stepId: 'notify', status: 'failed', error: 'permission denied' },
    ],
    error: 'workflow failed',
  };

  assert.equal(workflowRunFailedStep(run)?.stepId, 'notify');
  assert.equal(workflowRunErrorText(run), 'permission denied');
  assert.equal('output' in run, false);
});

test('step labels include tool names while AI steps remain concise', () => {
  const workflow = parseWorkflowDefinition(`{
    "id":"demo",
    "name":"Demo",
    "steps":[
      {"type":"tool","id":"read","name":"clipboard_read","args":{}},
      {"type":"ai","id":"summary","prompt":"summarize"}
    ]
  }`);
  assert.equal(workflowStepLabel(workflow, 'read'), 'read · clipboard_read');
  assert.equal(workflowStepLabel(workflow, 'summary'), 'summary · AI');
  assert.equal(workflowStepLabel(workflow, 'missing'), 'missing');
});

test('indeterminate workflow history is distinct from failure or success', () => {
  const run = {
    status: 'indeterminate',
    steps: [
      { stepId: 'prepare', status: 'completed' },
      { stepId: 'notify', status: 'indeterminate' },
    ],
  };
  assert.equal(workflowRunFailedStep(run)?.stepId, 'notify');
  assert.match(workflowRunErrorText(run), /不要自动重试/);
  assert.equal(workflowStatusLabel('indeterminate'), '结果未知');
  assert.equal(workflowStatusLabel('completed'), '完成');
  assert.equal(workflowStatusLabel('failed'), '失败');
});

test('an automation blocked from replay explains why without hiding the failing step', () => {
  const run = {
    source: 'automation', status: 'failed', retryBlockedByPriorStep: true,
    steps: [
      { stepId: 'notify', status: 'completed' },
      { stepId: 'read', status: 'failed', error: 'permission denied' },
    ],
    error: 'workflow failed',
  };
  assert.equal(workflowRunFailedStep(run)?.stepId, 'read');
  assert.match(workflowRunErrorText(run), /本次不自动重试。permission denied$/);
  assert.equal(workflowRunErrorText({ ...run, source: 'manual' }), 'permission denied');
  assert.equal(workflowRunErrorText({ ...run, retryBlockedByPriorStep: undefined }), 'permission denied');
});

const definition = (id, name = id) => ({
  id, name, revision: 'r-' + name, steps: [{ id: 'read', type: 'tool', name: 'clipboard_read' }],
});

function editor(store) {
  const scope = effectScope();
  const library = scope.run(() => useWorkflowLibrary(store, String));
  return { ...library, close: () => scope.stop() };
}

test('save uses the returned definition, reorders replacements and keeps read failures separate', async () => {
  let reads = 0;
  const a = definition('a', 'Alpha');
  const canonical = { ...definition('b', 'ALPHA'), steps: [{ ...a.steps[0], args: {} }] };
  const view = editor({
    async list() {
      if (++reads > 1) throw 'unavailable';
      return [a, definition('c', 'charlie'), definition('b', 'Zulu')];
    },
    save: async () => canonical,
    remove: async id => id,
  });
  await view.refreshWorkflows();
  view.loadDefinition('b');
  assert.ok(await view.saveDefinition({ ...definition('b', 'ALPHA'), editorOnly: true }));
  assert.equal(view.selected.value, canonical);
  assert.deepEqual(view.savedWorkflows.value.map(w => w.id), ['a', 'b', 'c']);
  assert.match(view.storageStatus.value, /已保存 ALPHA/);
  assert.equal(reads, 1);
  await view.refreshWorkflows();
  assert.equal(view.listError.value, 'unavailable');
  assert.equal(view.selected.value, canonical);
  assert.match(view.storageStatus.value, /已保存 ALPHA/);
  assert.ok(await view.deleteDefinition(canonical));
  assert.equal(view.selectedWorkflowId.value, '');
  assert.deepEqual(view.savedWorkflows.value.map(w => w.id), ['a', 'c']);
  assert.equal(reads, 2);
  view.close();
});

test('an overlapping snapshot or read error cannot undo an acknowledgement', async () => {
  for (const stale of ['success', 'failure', 'same turn']) {
    let reads = 0;
    const first = Promise.withResolvers();
    const saved = definition('b');
    const view = editor({
      list: () => ++reads === 1 ? first.promise : Promise.resolve([definition('a'), saved]),
      save: async () => saved,
    });
    const reading = view.refreshWorkflows();
    const writing = view.saveDefinition(saved);
    if (stale !== 'same turn') await writing;
    if (stale === 'failure') first.reject('old error');
    else first.resolve([definition('a')]);
    await Promise.all([reading, writing]);
    assert.equal(reads, 2);
    assert.equal(view.listError.value, '');
    assert.equal(view.selected.value, saved);
    assert.equal(view.savedWorkflows.value.length, 2);
    view.close();
  }
});

test('missing or mismatched receipts never mutate the list or claim success', async () => {
  const a = definition('a');
  for (const response of [null, definition('other'), { ...a, steps: [] }, { ...a, revision: undefined }, a]) {
    const view = editor({
      list: async () => [a],
      save: async () => response,
      remove: async () => response?.id === 'a' ? 'a ' : response?.id,
    });
    await view.refreshWorkflows();
    view.loadDefinition('a');
    for (const operation of [view.saveDefinition, view.deleteDefinition]) {
      assert.equal(await operation(a), false);
      assert.equal(view.selected.value, a);
      assert.match(view.storageError.value, /回执/);
      assert.equal(view.storageStatus.value, '');
    }
    view.close();
  }
});

test('Back and reopen joins one pending write, never replaying or selecting in the new editor', async () => {
  for (const action of ['save', 'delete', 'lost save', 'lost delete']) {
    const a = definition('a');
    const b = definition('b');
    const gate = Promise.withResolvers();
    let rows = [a];
    let reads = 0;
    let writes = 0;
    async function commit(result, next) {
      writes++;
      await gate.promise;
      rows = next;
      if (action.startsWith('lost')) throw 'receipt timeout';
      return result;
    }
    const store = {
      list: async () => { reads++; return rows; },
      save: () => commit(b, [a, b]),
      remove: () => commit(a.id, []),
    };
    const first = editor(store);
    await first.refreshWorkflows();
    first.loadDefinition('a');
    const writing = action.endsWith('save') ? first.saveDefinition(b) : first.deleteDefinition(a);
    first.close();
    const second = editor(store);
    const reading = second.refreshWorkflows();
    assert.ok(pendingWorkflowWrite());
    assert.equal(second.storageBusy.value, true);
    assert.equal(await second.saveDefinition(b), false);
    assert.equal(reads, 1);
    gate.resolve();
    await Promise.all([writing, reading]);
    assert.equal(pendingWorkflowWrite(), null);
    assert.deepEqual(second.savedWorkflows.value, rows);
    assert.equal(second.selectedWorkflowId.value, '');
    assert.equal(second.storageStatus.value, '');
    assert.equal(second.storageError.value, action.startsWith('lost') ? 'receipt timeout' : '');
    assert.equal(reads, 2);
    assert.equal(writes, 1);
    second.close();
  }
});

test('refresh cannot retarget the draft or deletion, save-as is create-only', async () => {
  for (const replacement of [[], [definition('a', 'Other')], [{ ...definition('a'), revision: 'new' }]]) {
    const original = definition('a');
    let rows = [original];
    const writes = [];
    const view = editor({
      list: async () => rows,
      save: async (workflow, expected) => {
        writes.push([workflow.id, expected]);
        return { ...workflow, revision: 'saved-' + writes.length };
      },
      remove: async () => assert.fail('stale delete must not be sent'),
    });
    await view.refreshWorkflows();
    const draft = view.loadDefinition('a');
    assert.equal('revision' in draft, false);
    rows = replacement;
    await view.refreshWorkflows();
    assert.equal(view.selected.value, original);
    assert.equal(view.selectedWorkflowId.value, '');
    assert.equal(view.stale.value, true);
    assert.equal(await view.saveDefinition(draft), false);
    assert.equal(await view.deleteDefinition(original), false);
    assert.deepEqual(writes, []);
    assert.ok(await view.saveDefinition({ ...draft, id: 'copy' }));
    assert.match(view.storageStatus.value, /另存为/);
    assert.ok(await view.saveDefinition({ ...draft, id: 'copy', name: 'Updated' }));
    assert.deepEqual(writes, [['copy', null], ['copy', 'saved-1']]);
    view.close();
  }
});

test('only the explicitly loaded revision can update or delete an existing ID', async () => {
  const initial = definition('a');
  const other = definition('b');
  const requests = [];
  const view = editor({
    list: async () => [initial, other],
    save: async (item, expected) => {
      requests.push([item.id, expected]);
      if (!expected) throw '编号已存在';
      return { ...item, revision: 'next' };
    },
    remove: async (id, expected) => { requests.push([id, expected]); return id; },
  });
  await view.refreshWorkflows();
  assert.equal(await view.saveDefinition(initial), false);
  const draft = view.loadDefinition('a');
  assert.equal(await view.saveDefinition(other), false);
  assert.equal(view.selected.value, initial);
  assert.ok(await view.saveDefinition({ ...draft, name: 'New', revision: 'ignored' }));
  assert.equal(await view.deleteDefinition(initial), false);
  assert.ok(await view.deleteDefinition(view.selected.value));
  assert.deepEqual(requests, [['a', null], ['b', null], ['a', initial.revision], ['a', 'next']]);
  view.close();
});
