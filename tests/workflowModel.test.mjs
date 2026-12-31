import assert from 'node:assert/strict';
import test from 'node:test';
import { effectScope } from 'vue';
import { useRunHistory } from '../src/workflow/history.ts';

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

test('overlapping history requests discard stale reads and coalesce a burst into one follow-up', async () => {
  const scope = effectScope();
  const reads = [];
  const history = scope.run(() => useRunHistory(() => {
    const read = Promise.withResolvers();
    reads.push(read);
    return read.promise;
  }, String));

  const done = history.refreshRunHistory();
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
  await history.refreshRunHistory();
  assert.equal(history.historyError.value, 'unavailable');
  assert.equal(history.historyBusy.value, false);
  await history.refreshRunHistory();
  assert.equal(history.historyError.value, '');
  assert.deepEqual(history.runHistory.value, [{ id: 2 }]);

  const pending = history.refreshRunHistory();
  void history.refreshRunHistory();
  scope.stop();
  await pending;
  await history.refreshRunHistory();
  assert.equal(calls, 3);
  assert.deepEqual(history.runHistory.value, [{ id: 2 }]);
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
