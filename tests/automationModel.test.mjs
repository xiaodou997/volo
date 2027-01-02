import assert from 'node:assert/strict';
import test from 'node:test';
import { effectScope, ref } from 'vue';
import { useAutomationPreflight } from '../src/automation/preflight.ts';
import { canSaveAutomation, useAutomationRecords } from '../src/automation/records.ts';

import {
  attemptLabel,
  formatAttemptTime,
  automationRetryLabel,
  automationTriggerLabel,
  buildDailyAutomation,
  buildIntervalAutomation,
  buildRetryPolicy,
  formatAutomationNextRun,
  formatDailyTime,
  parseDailyTime,
} from '../src/automation/model.ts';

test('interval automation creates the backend JSON shape', () => {
  assert.deepEqual(buildIntervalAutomation('job-1', 'workflow-1', 15, true), {
    id: 'job-1',
    workflowId: 'workflow-1',
    enabled: true,
    trigger: {
      type: 'interval',
      everyMinutes: 15,
    },
  });
});

test('daily automation creates the backend JSON shape', () => {
  assert.deepEqual(buildDailyAutomation('daily-1', 'workflow-1', 9, 30, true), {
    id: 'daily-1',
    workflowId: 'workflow-1',
    enabled: true,
    trigger: {
      type: 'daily',
      hour: 9,
      minute: 30,
    },
  });
});

test('automation draft validation rejects invalid definitions', () => {
  assert.throws(() => buildIntervalAutomation('', 'workflow-1', 15, true), /id 不能为空/);
  assert.throws(() => buildIntervalAutomation(' job ', 'workflow-1', 15, true), /首尾空白/);
  assert.throws(() => buildIntervalAutomation('job', '', 15, true), /请选择/);
  assert.throws(() => buildIntervalAutomation('job', 'workflow-1', 0, true), /运行间隔/);
  assert.throws(() => buildIntervalAutomation('job', 'workflow-1', 1.5, true), /运行间隔/);
  assert.throws(() => buildDailyAutomation('job', 'workflow-1', 24, 0, true), /每日运行时间/);
  assert.throws(() => buildDailyAutomation('job', 'workflow-1', 23, 60, true), /每日运行时间/);
});

test('retry policy is optional, validated, and included only when enabled', () => {
  const retryPolicy = buildRetryPolicy(2, 3);
  assert.deepEqual(retryPolicy, { maxRetries: 2, backoffMinutes: 3 });

  assert.deepEqual(
    buildIntervalAutomation('job', 'workflow-1', 15, true, retryPolicy).retryPolicy,
    retryPolicy,
  );
  assert.equal(
    Object.hasOwn(buildIntervalAutomation('job', 'workflow-1', 15, true), 'retryPolicy'),
    false,
  );

  assert.throws(() => buildRetryPolicy(0, 1), /最大重试次数/);
  assert.throws(() => buildRetryPolicy(11, 1), /最大重试次数/);
  assert.throws(() => buildRetryPolicy(2, 0), /重试间隔/);
  assert.throws(() => buildRetryPolicy(2, 1441), /重试间隔/);
});

test('retry label shows pending runtime state before static policy', () => {
  const record = {
    ...buildIntervalAutomation('job', 'workflow-1', 15, true, buildRetryPolicy(2, 3)),
    nextRunAt: '2026-09-17T12:30:00.000Z',
    retryState: {
      attempt: 1,
      retryAt: '2026-09-17T12:18:00.000Z',
    },
  };

  assert.match(automationRetryLabel(record), /第 1 次重试/);
  const withoutRuntime = { ...record, retryState: undefined };
  assert.match(automationRetryLabel(withoutRuntime), /最多重试 2 次/);
  assert.equal(
    automationRetryLabel(buildIntervalAutomation('no-retry', 'workflow-1', 15, true)),
    '不重试',
  );
});

test('daily time parser and formatter keep HH:mm stable', () => {
  assert.deepEqual(parseDailyTime('09:05'), { hour: 9, minute: 5 });
  assert.equal(formatDailyTime(9, 5), '09:05');
  assert.throws(() => parseDailyTime('9:05'), /HH:mm/);
  assert.throws(() => parseDailyTime('24:00'), /HH:mm/);
});

test('trigger labels remain concise for interval and daily schedules', () => {
  assert.equal(
    automationTriggerLabel({
      ...buildIntervalAutomation('a', 'w', 15, true),
      nextRunAt: undefined,
    }),
    '每 15 分钟',
  );
  assert.equal(
    automationTriggerLabel(buildIntervalAutomation('a', 'w', 120, true)),
    '每 2 小时',
  );
  assert.equal(
    automationTriggerLabel(buildIntervalAutomation('a', 'w', 2880, true)),
    '每 2 天',
  );
  assert.equal(
    automationTriggerLabel(buildDailyAutomation('a', 'w', 9, 30, true)),
    '每天 09:30',
  );
});

test('next-run formatting handles empty and invalid timestamps', () => {
  assert.equal(formatAutomationNextRun(), '—');
  assert.equal(formatAutomationNextRun('not-a-date'), 'not-a-date');
  assert.notEqual(formatAutomationNextRun('2026-09-17T12:00:00.000Z'), '2026-09-17T12:00:00.000Z');
});

test('a repeated wall time keeps the offset of each instant across views', () => {
  const previous = process.env.TZ;
  try {
    for (const [zone, first, second, before, after] of [
      ['America/Los_Angeles', '2027-11-07T08:30:00Z', '2027-11-07T09:30:00Z', '−07:00', '−08:00'],
      ['Australia/Lord_Howe', '2027-04-03T14:30:00Z', '2027-04-03T15:00:00Z', '+11:00', '+10:30'],
    ]) {
      process.env.TZ = zone;
      for (const [instant, offset] of [[first, before], [second, after]]) {
        const label = formatAutomationNextRun(instant);
        assert.ok(label.endsWith(' UTC' + offset), label);
        assert.ok(formatAttemptTime(instant).endsWith('01:30:00 UTC' + offset));
        assert.ok(automationRetryLabel({ retryState: { attempt: 1, retryAt: instant } }).endsWith(label));
      }
    }
    process.env.TZ = 'Asia/Kathmandu';
    assert.ok(formatAttemptTime('2026-12-31T18:15:00Z').endsWith('00:00:00 UTC+05:45'));
    process.env.TZ = 'UTC';
    assert.ok(formatAttemptTime('2026-12-31T23:59:59Z').endsWith('23:59:59 UTC+00:00'));
  } finally {
    if (previous === undefined) delete process.env.TZ;
    else process.env.TZ = previous;
  }
});

test('attempt state distinguishes a missing outcome from a failure or queued work', () => {
  assert.deepEqual(
    ['pending', 'running', 'completed', 'failed', 'indeterminate', 'cancelled']
      .map(status => attemptLabel({ status, attempt: 0 })),
    ['排队中', '已开始', '执行完成', '执行失败', '结果待核实', '已取消'],
  );
  assert.equal(attemptLabel({ status: 'future-state', attempt: 0 }), '未知状态');
});

test('only pending retries show as waiting, even if their deadline has passed', () => {
  assert.equal(attemptLabel({ status: 'pending', attempt: 1 }), '等待重试');
  assert.equal(attemptLabel({ status: 'running', attempt: 1 }), '已开始');
  assert.equal(attemptLabel({ status: 'cancelled', attempt: 2 }), '已取消');
});

test('a changed workflow skips a retry even if a stop request raced it', () => {
  const retry = { attempt: 1, workflowChanged: true };
  assert.equal(attemptLabel({ ...retry, status: 'cancelled' }), '已跳过重试');
  assert.equal(attemptLabel({ ...retry, status: 'cancelled', stopRequested: true }), '已跳过重试');
  assert.equal(attemptLabel({ ...retry, status: 'indeterminate' }), '结果待核实');
});

test('attempt timestamps show the local year and do not invent invalid times', () => {
  assert.equal(formatAttemptTime('not-a-date'), '时间未知');
  const sample = '2026-12-31T23:30:00.000Z';
  const local = new Date(sample);
  assert.ok(formatAttemptTime(sample).includes(String(local.getFullYear())));
  assert.ok(formatAttemptTime(sample).includes(String(local.getMinutes()).padStart(2, '0')));
});

test('a stop request never hides the actual outcome of an admitted call', () => {
  const label = status => attemptLabel({ status, attempt: 1, stopRequested: true });
  assert.equal(label('running'), '已请求停止');
  assert.equal(label('cancelled'), '已停止');
  assert.equal(label('completed'), '执行完成');
  assert.equal(label('failed'), '执行失败');
  assert.equal(label('indeterminate'), '结果待核实');
});

function permissionFixture() {
  const scope = effectScope();
  const workflow = ref('a');
  const grants = ref(0);
  const requests = [];
  const state = scope.run(() => useAutomationPreflight(workflow, () => grants.value, (id) => {
    const response = Promise.withResolvers();
    requests.push({ id, ...response });
    return response.promise;
  }, String));
  return { workflow, grants, requests, scope, ...state };
}

test('A → B → A: stale successes and failures cannot change the latest permission check', async () => {
  const { workflow, requests, scope, preflight, preflightBusy, preflightError } = permissionFixture();
  workflow.value = 'b';
  workflow.value = 'a';
  assert.deepEqual(requests.map(r => r.id), ['a', 'b', 'a']);

  requests[1].reject('obsolete error');
  await Promise.resolve();
  assert.equal(preflightBusy.value, true);
  assert.equal(preflightError.value, '');

  requests[2].resolve({ workflowId: 'a', ready: false });
  await Promise.resolve();
  requests[0].resolve({ workflowId: 'a', ready: true });
  await Promise.resolve();
  assert.deepEqual(preflight.value, { workflowId: 'a', ready: false });
  assert.equal(preflightBusy.value, false);
  scope.stop();
});

test('a grant change invalidates a manual check, including its busy state and old detail', async () => {
  const { grants, requests, scope, preflight, preflightBusy, preflightError, refreshPreflight } =
    permissionFixture();
  requests[0].resolve({ workflowId: 'a', ready: true });
  await Promise.resolve();
  assert.equal(preflight.value.ready, true);

  refreshPreflight();
  assert.equal(preflight.value, null);
  grants.value++;
  requests[1].resolve({ workflowId: 'a', ready: true });
  await Promise.resolve();
  assert.equal(preflightBusy.value, true);
  assert.equal(preflight.value, null);

  requests[2].reject('offline');
  await Promise.resolve();
  assert.equal(preflightError.value, 'offline');
  assert.equal(preflightBusy.value, false);
  refreshPreflight();
  assert.equal(preflightError.value, '');
  requests[3].resolve({ workflowId: 'a', ready: false });
  await Promise.resolve();
  assert.equal(preflight.value.ready, false);
  scope.stop();
});

test('mismatched, deselected, and disposed workflow checks never publish readiness', async () => {
  const { workflow, requests, scope, preflight, preflightBusy, preflightError, refreshPreflight } =
    permissionFixture();
  requests[0].resolve({ workflowId: 'other', ready: true });
  await Promise.resolve();
  assert.match(preflightError.value, /不符/);
  assert.equal(preflight.value, null);

  refreshPreflight();
  workflow.value = '';
  refreshPreflight();
  assert.equal(requests.length, 2);
  requests[1].reject('no longer selected');
  await Promise.resolve();
  assert.equal(preflightError.value, '');
  assert.equal(preflightBusy.value, false);
  workflow.value = 'b';
  scope.stop();
  requests[2].resolve({ workflowId: 'b', ready: true });
  await Promise.resolve();
  assert.equal(preflight.value, null);
});

async function recordsFixture() {
  const a = { ...buildIntervalAutomation('a', 'original', 10, true), revision: 'v1' };
  const b = { ...buildIntervalAutomation('b', 'new', 30, true), revision: 'v2' };
  const calls = [];
  const store = {
    list: async () => [a],
    save: async (record) => record,
    remove: async (expected) => expected,
  };
  const state = useAutomationRecords({
    list() { calls.push('list'); return store.list(); },
    save(record, expected) { calls.push('save:' + record.id); return store.save(record, expected); },
    remove(expected) { calls.push('remove:' + expected.id); return store.remove(expected); },
  }, String);
  await state.refreshOverview();
  state.selectedAutomationId.value = a.id;
  state.beginDraft(state.selectedRecord.value);
  store.list = async () => { throw 'read failed'; };
  return { ...state, a, b, store, calls };
}

test('an unlisted reference is allowed only on the original disabled plan', () => {
  const original = buildIntervalAutomation('job', ' a ', 15, true);
  const paused = { ...original, enabled: false };
  assert.equal(canSaveAutomation(false, original, original), false);
  assert.equal(canSaveAutomation(false, paused, original), true);
  assert.equal(canSaveAutomation(false, paused, null), false);
  assert.equal(canSaveAutomation(false, { ...paused, id: 'copy' }, original), false);
  assert.equal(canSaveAutomation(false, { ...paused, workflowId: 'a' }, original), false);
  assert.equal(canSaveAutomation(true, { ...original, workflowId: 'b' }, original), true);
});

test('overview refresh cannot silently rebase an edit or turn it into a create', async () => {
  const f = await recordsFixture();
  const loaded = { ...f.a, nextRunAt: 'tomorrow', retryState: { attempt: 1 } };
  f.beginDraft(loaded);
  const changed = { ...f.a, workflowId: 'replacement', revision: 'v3' };
  const paused = { ...f.a, enabled: false };
  for (const rows of [[changed], []]) {
    f.store.list = async () => rows;
    await f.refreshOverview();
    f.store.save = async (record, expected) => {
      assert.deepEqual(record, paused);
      assert.deepEqual(expected, { id: 'a', workflowId: 'original', revision: 'v1' });
      throw new Error('conflict');
    };
    await assert.rejects(f.saveRecord(paused), /conflict/);
    assert.equal(f.original.value, loaded);
    assert.equal(f.status.value, '');
  }
});

test('overview reads never authorize deleting a changed or identically recreated plan', async () => {
  for (const same of [false, true]) {
    const f = await recordsFixture();
    const next = { ...(same ? f.a : f.b), id: f.a.id, revision: 'v3' };
    f.store.list = async () => [next];
    await f.refreshOverview();
    assert.equal(f.original.value, f.a);
    assert.equal(f.selectedRecord.value, next);
    assert.equal(f.draftConflict.value, true);
    await assert.rejects(f.deleteRecord(() => assert.fail('reset')), /重新载入/);
    assert.deepEqual(f.calls, ['list', 'list']);

    f.beginDraft(f.selectedRecord.value);
    assert.equal(f.draftConflict.value, false);
    f.store.remove = async (expected) => {
      assert.deepEqual(expected, { id: 'a', workflowId: next.workflowId, revision: 'v3' });
      return expected;
    };
    f.store.list = async () => [];
    await f.deleteRecord(() => {});
    assert.equal(f.original.value, null);
    assert.equal(f.status.value, '已删除 a');
  }
});

test('a retry projection does not change the delete target; a wrong receipt cannot clear it', async () => {
  const f = await recordsFixture();
  const row = { ...f.a, nextRunAt: 'tomorrow', retryState: { attempt: 1 } };
  f.store.list = async () => [row];
  await f.refreshOverview();
  assert.equal(f.draftConflict.value, false);
  for (const reply of [null, { ...f.a, revision: 'old' }]) {
    f.store.remove = async (expected) => {
      assert.deepEqual(expected, { id: 'a', workflowId: 'original', revision: 'v1' });
      return reply;
    };
    await assert.rejects(f.deleteRecord(() => assert.fail('reset')), /回执/);
    assert.equal(f.original.value, f.a);
    assert.equal(f.status.value, '');
  }
  f.store.remove = async (expected) => expected;
  f.store.list = async () => [];
  await f.deleteRecord(() => {});
  assert.equal(f.original.value, null);
});

test('Save As expects a free ID; only an acknowledged save advances the edit base', async () => {
  const f = await recordsFixture();
  const seen = [];
  f.store.save = async (record, expected) => {
    seen.push(expected);
    return { ...record, revision: expected ? 'v3' : 'v2', nextRunAt: 'tomorrow' };
  };
  await f.saveRecord(f.b);
  const paused = { ...f.b, enabled: false };
  await f.saveRecord(paused);
  assert.deepEqual(seen, [null, { id: 'b', workflowId: 'new', revision: 'v2' }]);
  const receipt = { ...paused, revision: 'v3', nextRunAt: 'tomorrow' };
  assert.deepEqual(f.original.value, receipt);
  for (const bad of [
    null, f.a, f.b, { ...paused, workflowId: 'other' }, { ...paused, revision: '' },
    { ...paused, trigger: f.a.trigger }, { ...paused, retryPolicy: buildRetryPolicy(1, 1) },
  ]) {
    f.store.save = async () => bad;
    await assert.rejects(f.saveRecord(paused), /回执/);
    assert.equal(f.status.value, '');
    assert.deepEqual(f.original.value, receipt);
  }
});

test('Save As selects the acknowledged record before reread; recovery never writes again', async () => {
  const f = await recordsFixture();
  const read = Promise.withResolvers();
  const saved = { ...f.b, nextRunAt: '2027-01-01T12:30:00Z' };
  f.store.save = async () => saved;
  f.store.list = () => read.promise;
  const pending = f.saveRecord(f.b);
  await Promise.resolve();
  assert.equal(f.busy.value, true);
  assert.equal(f.status.value, '已另存为 b');
  assert.equal(f.selectedRecord.value, saved);
  assert.deepEqual(f.records.value, [f.a, saved]);
  await f.saveRecord(f.b);
  await f.refreshOverview();
  read.reject('read failed');
  await pending;

  assert.equal(f.overviewError.value, 'read failed');
  assert.equal(f.busy.value, false);
  assert.equal(f.status.value, '已另存为 b');
  f.store.list = async () => [f.a, saved];
  await f.refreshOverview();
  assert.equal(f.overviewError.value, '');
  assert.equal(f.selectedAutomationId.value, 'b');
  assert.deepEqual(f.calls, ['list', 'save:b', 'list', 'list']);
});

test('a same-ID edit replaces the old option even if the list is unavailable', async () => {
  const f = await recordsFixture();
  const updated = { ...f.a, enabled: false };
  await f.saveRecord(updated);
  assert.deepEqual(f.records.value, [updated]);
  assert.equal(f.selectedRecord.value, updated);
  assert.equal(f.status.value, '已保存 a');
  assert.equal(f.overviewError.value, 'read failed');
  f.store.list = async () => [];
  await f.refreshOverview();
  assert.equal(f.selectedAutomationId.value, '');
  assert.deepEqual(f.calls, ['list', 'save:a', 'list', 'list']);
});

test('a deleted automation is not actionable during a read outage or retried on recovery', async () => {
  const f = await recordsFixture();
  let resets = 0;
  await f.deleteRecord(() => resets++);
  assert.equal(f.status.value, '已删除 a');
  assert.equal(f.selectedAutomationId.value, '');
  assert.equal(f.selectedRecord.value, null);
  assert.deepEqual(f.records.value, []);
  await f.deleteRecord(() => resets++);
  await f.refreshOverview();
  assert.equal(f.overviewError.value, 'read failed');
  assert.equal(f.status.value, '已删除 a');
  f.store.list = async () => [f.b];
  await f.refreshOverview();
  assert.deepEqual(f.records.value, [f.b]);
  assert.equal(f.overviewError.value, '');
  assert.equal(resets, 1);
  assert.deepEqual(f.calls, ['list', 'remove:a', 'list', 'list', 'list']);
});

test('rejected writes leave the prior selection and draft intact without a false receipt', async () => {
  const f = await recordsFixture();
  f.store.save = f.store.remove = async () => { throw new Error('no receipt'); };
  f.status.value = 'earlier success';
  await assert.rejects(f.saveRecord(f.b), /no receipt/);
  assert.equal(f.status.value, '');
  await assert.rejects(f.deleteRecord(() => assert.fail('draft reset')), /no receipt/);
  assert.equal(f.status.value, '');
  assert.equal(f.busy.value, false);
  assert.equal(f.selectedRecord.value, f.a);
  assert.equal(f.overviewError.value, '');
  assert.deepEqual(f.calls, ['list', 'save:b', 'remove:a']);
});
