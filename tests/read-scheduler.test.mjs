import test from 'node:test';
import assert from 'node:assert/strict';
import { createReadScheduler, workspaceJob } from '../extension/src/read-scheduler.js';

const turn = () => new Promise(resolve => setImmediate(resolve));
function gate() {
  let release;
  const wait = new Promise(resolve => { release = resolve; });
  return { wait, release };
}

test('workspace classification matches the bridge, including generic operations and exact URL origins', () => {
  for (const type of ['dji-weather', 'dji-status', 'dji-routes', 'flight-dji-list', 'flight-dji-image'])
    assert.equal(workspaceJob({ type }), true, type);
  for (const type of ['flight-missions', 'flight-airins', 'site-health', 'capture', 'jiangsu-hourly'])
    assert.equal(workspaceJob({ type }), false, type);
  assert.equal(workspaceJob({ type: 'capture', djiWorkspace: true }), true);
  assert.equal(workspaceJob({ type: 'site-health', djiWorkspace: true }), true);
  assert.equal(workspaceJob({ type: 'capture', djiWorkspace: 'true' }), false);
  for (const url of ['https://fh.dji.com', 'https://FH.DJI.COM:443/project#/plan'])
    assert.equal(workspaceJob({ type: 'open-business-site', url }), true, url);
  for (const url of ['http://fh.dji.com', 'https://fh.dji.com:444', 'https://fh.dji.com.example.org', 'https://fh.dji.com@elsewhere.test', 'invalid'])
    assert.equal(workspaceJob({ type: 'open-business-site', url }), false, url);
});

test('one workspace operation runs at a time, without blocking reads on other sites or replaying queued IDs', async () => {
  const jobs = [
    { id: 'health', type: 'site-health', djiWorkspace: true },
    { id: 'media', type: 'flight-dji-image' },
    { id: 'open', type: 'open-business-site', url: 'https://fh.dji.com/organization' },
    { id: 'capture', type: 'capture', djiWorkspace: true },
    { id: 'airins', type: 'airins-health-open' },
  ];
  const gates = new Map(jobs.map(job => [job.id, gate()]));
  const ran = [];
  let wakes = 0;
  const scheduler = createReadScheduler(async job => {
    ran.push(job.id);
    await gates.get(job.id).wait;
  }, () => { wakes++; });
  scheduler.dispatch(jobs);
  scheduler.dispatch(jobs);
  await turn();
  assert.deepEqual(ran, ['health', 'airins']);
  assert.equal(scheduler.activeWorkspace(), true);
  assert.equal(scheduler.activeReadCount(), 2);
  assert.equal(scheduler.busy(), false);
  assert.equal(wakes, 0);
  gates.get('airins').release(); await turn();
  assert.equal(scheduler.activeReadCount(), 1);
  for (const [finished, next] of [['health', 'media'], ['media', 'open'], ['open', 'capture']]) {
    gates.get(finished).release(); await turn();
    assert.equal(ran.at(-1), next);
    assert.equal(scheduler.busy(), next !== 'capture');
    assert.equal(scheduler.activeReadCount(), next === 'capture' ? 1 : 0);
    scheduler.dispatch(jobs);
  }
  gates.get('capture').release(); await turn();
  scheduler.dispatch(jobs); await turn();
  assert.deepEqual(ran, ['health', 'airins', 'media', 'open', 'capture']);
  assert.equal(scheduler.activeWorkspace(), false);
  assert.equal(scheduler.activeReadCount(), 0);
  assert.equal(scheduler.active(), false);
  assert.equal(wakes, 5);
});

test('an earlier queued workspace write keeps its place while an unrelated serial job finishes', async () => {
  const serial = gate(), weather = gate(), started = [];
  const scheduler = createReadScheduler(async job => {
    started.push(job.id);
    if (job.id === 'airins') await serial.wait;
    if (job.id === 'weather') await weather.wait;
  }, () => {});
  scheduler.dispatch([{ id: 'airins', type: 'flight-airins' }]);
  scheduler.dispatch([{ id: 'weather', type: 'dji-weather' }, { id: 'routes', type: 'dji-routes' }, { id: 'other', type: 'jiangsu-hourly' }]);
  await turn();
  assert.deepEqual(started, ['airins', 'other']);
  assert.equal(scheduler.activeWorkspace(), false);
  serial.release(); await turn();
  assert.deepEqual(started, ['airins', 'other', 'weather']);
  weather.release(); await turn();
  assert.deepEqual(started, ['airins', 'other', 'weather', 'routes']);
});

test('a failed job drains the queue, and an expired queued job still reaches the execution-time check', async () => {
  const blocked = gate(), seen = [], changed = [];
  let now = 0;
  const scheduler = createReadScheduler(async job => {
    seen.push(job.id);
    if (Number.isFinite(job.expiresAt) && now >= job.expiresAt) return;
    if (job.id === 'blocked') { await blocked.wait; throw Error('page closed'); }
    changed.push(job.id);
  }, () => {});
  scheduler.dispatch([{ id: 'blocked', type: 'dji-prepare' }, { id: 'old', type: 'dji-submit', expiresAt: 10 }, { id: 'next', type: 'dji-tasks' }]);
  await turn();
  now = 11;
  blocked.release(); await turn();
  assert.deepEqual(seen, ['blocked', 'old', 'next']);
  assert.deepEqual(changed, ['next']);
  assert.equal(scheduler.active(), false);
});
