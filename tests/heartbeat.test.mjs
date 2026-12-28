import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { readFile } from 'node:fs/promises';
import { evaluateBackgroundRead } from '../extension/src/background-read.js';
import { readOnlyJob, createReadScheduler } from '../extension/src/read-scheduler.js';
const source = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
const loop = source.slice(source.indexOf('async function bridgeTabs()'), source.indexOf('\nfunction start()'));
const deferred = () => { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; };
function fixture(post, capture, now = Date.now, extras = {}) {
  const context = vm.createContext({
    chrome: { runtime: { getManifest: () => ({ version: '0.7.17' }) }, tabs: { query: async () => [] }, action: { setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {}, setTitle: async () => {} } },
    djiTabPurposes: async () => new Map(), SITE_PATTERNS: [], allowedUrl: () => true, debuggerSession: { maintain: async () => {} },
    djiWorkspace: {inspect: async () => null},
    createReadScheduler, ...extras,
    prioritizeHealthJobs: jobs => jobs, post, capture, Date: { now },
  });
  vm.runInContext('let polling = false, rerunRequested = false, keepingAlive = false, keepAliveSupported = false, workspaceSchedulingSupported = false, lastClientContact = 0;\n' + loop + '\nconst readScheduler = createReadScheduler(executeJob, () => void heartbeat());', context);
  return () => vm.runInContext('heartbeat()', context);
}

test('the diagnostic inventory follows the Chrome tab strip even when IDs are out of order', async () => {
  const tabs = [
    { id: 12, index: 7, url: 'https://fh.dji.com/plan' },
    { id: 81, index: 3, url: 'https://fh.dji.com/team' },
  ];
  const context = vm.createContext({
    chrome: { tabs: { query: async () => tabs } },
    SITE_PATTERNS: [], allowedUrl: () => true,
    djiTabPurposes: async () => new Map([[81, '机场天气采集'], [12, '任务同步与状态核查']]),
  });
  const inventory = await vm.runInContext(loop + '\nbridgeTabs()', context);
  assert.deepEqual(Array.from(inventory, tab => [tab.id, tab.purpose]), [
    [81, '机场天气采集'], [12, '任务同步与状态核查'],
  ]);
});

test('long-running work keeps renewing the lease without claiming or executing concurrent jobs', async () => {
  const entered = deferred(), release = deferred();
  let started = false, busyBeats = 0, captures = 0, elapsed = 0;
  const run = fixture(async (path, body) => {
    if (path !== 'heartbeat') return {};
    if (body.busy) { busyBeats++; return { jobs: [] }; }
    if (started) return { jobs: [] };
    started = true; return { keepAliveSupported: true, jobs: [{ id: 'one', type: 'capture', tabId: 1 }] };
  }, async () => { captures++; entered.resolve(); await release.promise; return {}; }, () => elapsed);
  const pending = run(); await entered.promise;
  for (let i = 0; i < 20; i++) { elapsed += 5000; await run(); }
  assert.equal(elapsed, 100000); assert.equal(busyBeats, 20); assert.equal(captures, 1);
  release.resolve(); await pending;
});

test('a rejected completion does not discard the remaining batch or replay the first task', async () => {
  const executed = [], completed = [];
  const run = fixture(async (path, body) => {
    if (path === 'heartbeat') return { jobs: [1, 2].map(id => ({ id, type: 'capture', tabId: id })) };
    completed.push(body.id);
    if (body.id === 1) throw new Error('404: expired receipt');
    return {};
  }, async id => { executed.push(id); return {}; });
  await run();
  assert.deepEqual(executed, [1, 2]); assert.deepEqual(completed, [1, 2]);
});

test('expired queued work is never executed', async () => {
  let calls = 0;
  const run = fixture(async () => ({ jobs: [{ id: 1, type: 'capture', tabId: 1, expiresAt: 100 }] }), async () => { calls++; }, () => 101);
  await run(); assert.equal(calls, 0);
});

test('an older server cannot accidentally deliver and lose jobs through a keepalive request', async () => {
  const entered = deferred(), release = deferred();
  let posts = 0;
  const run = fixture(async path => {
    if (path !== 'heartbeat') return {};
    posts++;
    return { jobs: posts === 1 ? [{ id: 1, type: 'capture', tabId: 1 }] : [] };
  }, async () => { entered.resolve(); await release.promise; return {}; });
  const pending = run(); await entered.promise;
  await run(); assert.equal(posts, 1);
  release.resolve(); await pending;
});

test('single-job protocol asks native scheduling again immediately after completion', async () => {
  const done = deferred();
  const executed = [], completed = [];
  let claims = 0;
  const run = fixture(async (path, body) => {
    if (path === 'heartbeat') {
      assert.equal(body.singleJob, true);
      claims++;
      if (claims > 2) { done.resolve(); return { singleJobSupported: true, jobs: [] }; }
      assert.equal(completed.length, claims - 1);
      return { singleJobSupported: true, jobs: [{ id: claims, type: 'capture', tabId: claims }] };
    }
    completed.push(body.id); return {};
  }, async id => { executed.push(id); return {}; });
  await run(); await done.promise;
  assert.deepEqual(executed, [1, 2]);
  assert.deepEqual(completed, [1, 2]);
});

test('a frozen background read expires while heartbeats continue, then the next probe can run', async () => {
  const entered = deferred(), drained = deferred();
  const completed = [], evaluated = [];
  let claims = 0, busyBeats = 0;
  const api = { sendCommand: async ({ tabId }, method) => {
    if (method !== 'Runtime.evaluate') return;
    evaluated.push(tabId);
    if (tabId === 1) { entered.resolve(); return new Promise(() => {}); }
    return { result: { value: { state: 'ready' } } };
  } };
  const run = fixture(async (path, body) => {
    if (path === 'complete') { completed.push(body); return {}; }
    if (body.busy) { busyBeats++; return { jobs: [] }; }
    claims++;
    if (claims > 2) { drained.resolve(); return { jobs: [] }; }
    return { keepAliveSupported: true, singleJobSupported: true, jobs: [{ id: claims, type: 'capture', tabId: claims }] };
  }, async tabId => (await evaluateBackgroundRead(api, tabId, { expression: 'probe()' }, 20)).result.value);
  const pending = run();
  await entered.promise;
  await run();
  await pending;
  await drained.promise;
  assert.equal(busyBeats, 1);
  assert.deepEqual(evaluated, [1, 2]);
  assert.match(completed[0].error, /后台页面读取超时/);
  assert.equal(completed[1].data.state, 'ready');
});


test('requests one job at a time and renews without claiming while a read is active', async () => {
  const held = deferred(), entered = deferred(), completed = deferred();
  let claims = 0;
  const run = fixture(async (path, body) => {
    if (path === 'complete') { completed.resolve(); return {}; }
    assert.equal(body.singleJob, true);
    assert.ok(!body.parallelReads && !body.parallelReports);
    if (body.busy) return { jobs: [] };
    claims++;
    return { parallelReadsSupported: true, jobs: claims === 1 ? [{ id: 'read', type: 'capture', tabId: 1 }] : [] };
  }, async () => { entered.resolve(); await held.promise; return {}; });
  await run(); await entered.promise;
  await run();
  assert.equal(claims, 1);
  held.resolve(); await completed.promise;
});

test('a delayed release for another owner does not interrupt other sites or trigger a heartbeat loop', async () => {
  const state = {role: 'media', key: 'new'};
  let beats = 0, releases = 0;
  const completed = deferred();
  const run = fixture(async (path, message) => {
    if (path === 'complete') { completed.resolve(); return {}; }
    beats++;
    assert.equal(message.djiWorkspaceOwner.mediaKey, 'new');
    assert.equal(message.parallelReads, beats > 1);
    return {parallelReadsSupported: true, djiWorkspaceSupported: true,
      releaseDjiWorkspaceOwner: {kind: 'media', mediaKey: 'old'},
      jobs: beats === 1 ? [{id:'air', type:'capture', tabId:5}] : []};
  }, async id => {assert.equal(id, 5); return {};}, Date.now, {
    djiWorkspace: {inspect: async () => state, release: async (role, key) => {
      assert.deepEqual([role, key], ['media', 'old']);
      releases++;
      if (releases === 1) throw new Error('storage temporarily unavailable');
      return false;
    }},
  });
  await run(); await completed.promise;
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(beats, 2);
  assert.equal(releases, 2);
});

test('an interrupted navigation keeps the workspace busy until Chrome commits, independently of the owner', async () => {
  const tab = {id: 4, status: 'complete', url: 'old'};
  const state = {role: 'weather', tab, fromUrl: 'old', navigationSent: true};
  const activity = [];
  const run = fixture(async (_path, message) => {
    activity.push([message.activeWorkspace, message.activeReadCount, message.djiWorkspaceOwner?.kind]);
    return {jobs: []};
  }, () => assert.fail(), Date.now, {djiWorkspace:{inspect:async()=>state}});
  await run();
  tab.status = 'loading'; tab.url = 'new'; await run();
  tab.status = 'complete'; await run();
  state.role = 'manual'; await run();
  assert.deepEqual(activity, [[true,0,undefined],[true,0,undefined],[false,0,undefined],[false,0,'manual']]);
});

test('after a draft is released the next heartbeat reports the actual successor', async () => {
  let owner = { role: 'flight', key: 'original' };
  const beats = [];
  const run = fixture(async (_path, message) => {
    beats.push(message.djiWorkspaceOwner?.eventId);
    return {jobs: [], releaseDjiWorkspaceOwner: beats.length === 1 ? {kind:'draft',eventId:'second'} : null};
  }, () => assert.fail(), Date.now, {
    djiWorkspace: {inspect:async()=>owner},
    releaseReturnedFlightWorkspace: async state => {
      if (state.key !== 'original') return false;
      owner = {role:'flight',key:'second'};
      return true;
    },
    releaseFlightWorkspace: async key => {assert.equal(key, 'second'); owner = null; return true;},
  });
  await run(); await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(beats, ['second', undefined]);
});

test('photo stage timings reach the completion receipt on both failure and success', async () => {
  for (const fail of [false, true]) {
    const step = {stage:'screenshot',attempt:1,ms:35000,status:fail?'timeout':'ok'};
    const receipts = [];
    const run = fixture(async (path, body) => {
      if (path === 'heartbeat') return {jobs:[{id:'img',type:'flight-dji-image',tabId:2}]};
      if (path === 'complete') receipts.push(body);
      return {};
    }, async (_, job) => {
      job.photoSteps.push(step);
      if (fail) throw new Error('司空标注合成超时');
      return {name:'img'};
    });
    await run();
    assert.equal(receipts.length,1);
    assert.deepEqual(Array.from(receipts[0].photoSteps),[step]);
    assert.equal(receipts[0].error,fail?'司空标注合成超时':undefined);
  }
});
