import test from 'node:test';
import assert from 'node:assert/strict';
import { createDjiWorkspace, DJI_WORKSPACE } from '../extension/src/dji-workspace.js';
import { createTabJanitor } from '../extension/src/tab-janitor.js';
import { PLAN_URL } from '../extension/src/flight-plan.js';

const team = PLAN_URL.replace('#/plan', '#/team');
const media = PLAN_URL.replace('#/plan', '#/media?page=1&size=50');
const folder = media + '&pid=27';
const draft = PLAN_URL + '/create-plan';
const event = '00000000-aaaa-bbbb-cccc-000000000001';
const other = '00000000-aaaa-bbbb-cccc-000000000002';
const ownerBusy = error => error.code === 'DJI_WORKSPACE_BUSY';

function fixture() {
  const tabs = new Map(), saved = {}, navigations = [], created = [], closed = [], reloads = [];
  let next = 100;
  const clock = { time: 0, finishAt: Infinity };
  const add = (id, url, extras = {}) => {
    const tab = { id, url, status: 'complete', active: false, ...extras };
    tabs.set(id, tab);
    return tab;
  };
  const current = id => tabs.get(id)?.outside ? null : tabs.get(id) || null;
  const api = {
    storage: { local: {
      get: async key => structuredClone(key == null ? saved : { [key]: saved[key] }),
      set: async values => Object.assign(saved, structuredClone(values)),
      remove: async keys => [].concat(keys).forEach(key => delete saved[key]),
    } },
    tabs: {
      query: async () => [...tabs.values()].filter(tab => !tab.outside),
      getInGroup: async (id, activate) => {
        const tab = current(id);
        if (tab && activate) tab.active = true;
        return tab && { ...tab };
      },
      create: async options => {
        created.push(options);
        return add(next++, options.url, { active: options.active });
      },
      updateInGroup: async (id, options, accept) => {
        const tab = current(id);
        if (!tab || !accept(tab)) return null;
        if (options.url) navigations.push([id, options.url]);
        Object.assign(tab, options);
        return { ...tab };
      },
      removeInGroup: async (id, accept) => {
        const tab = current(id);
        if (!tab || !accept(tab)) return false;
        tabs.delete(id); closed.push(id); return true;
      },
      remove: async id => { tabs.delete(id); closed.push(id); },
    },
  };
  const options = {
    now: () => clock.time,
    pause: async ms => {
      clock.time += ms;
      if (clock.time >= clock.finishAt)
        for (const tab of tabs.values()) tab.status = 'complete';
    },
    refresh: async tab => {
      reloads.push(tab.id);
      if (clock.finishAt !== Infinity) tabs.get(tab.id).status = 'loading';
    },
  };
  const restart = () => createDjiWorkspace(api, options);
  return { add, tabs, saved, navigations, created, reloads, closed, api, clock, options, restart, workspace: restart() };
}

test('tasks, weather, reports, drafts and status reuse one managed renderer across suspensions', async () => {
  const f = fixture();
  const original = await f.workspace.acquire({ role: 'tasks', url: PLAN_URL, fresh: true });
  const w = f.restart();
  await w.waitReady(original.id, PLAN_URL);
  const weather = await w.acquire({ role: 'weather', url: team, fresh: true });
  await w.waitReady(weather.id, team);
  await w.acquire({ role: 'media', url: media, key: 'flight:1' });
  await w.waitReady(original.id, media);
  f.tabs.get(original.id).url = folder;
  const mediaOwner = await f.restart().acquire({ role: 'media', url: media, key: 'flight:1' });
  assert.equal(mediaOwner.url, folder);
  assert.equal(await w.release('media', 'other'), false);
  await assert.rejects(w.acquire({ role: 'tasks', url: PLAN_URL }), ownerBusy);
  assert.equal(await w.release('media', 'flight:1'), true);
  const flight = await w.acquire({ role: 'flight', url: PLAN_URL, key: event, active: true });
  f.tabs.get(flight.id).url = draft;
  const resumed = f.restart();
  assert.equal((await resumed.acquire({ role: 'flight', url: PLAN_URL, key: event })).url, draft);
  await assert.rejects(resumed.acquire({ role: 'flight', url: PLAN_URL, key: other }), ownerBusy);
  await assert.rejects(resumed.acquire({ role: 'health', url: PLAN_URL }), ownerBusy);
  assert.equal((await resumed.inspect()).tab.url, draft);
  assert.equal(await resumed.release('flight', event), false);
  f.tabs.get(flight.id).url = PLAN_URL;
  assert.equal(await resumed.release('flight', event), true);
  assert.equal((await resumed.acquire({ role: 'status', url: PLAN_URL, fresh: true })).id, original.id);
  await resumed.waitReady(original.id, PLAN_URL);
  for (const role of ['routes', 'health']) {
    assert.equal((await resumed.acquire({ role, url: PLAN_URL })).id, original.id);
  }
  assert.equal((await resumed.acquire({ role: 'open', url: folder, active: true })).id, original.id);
  assert.deepEqual(f.navigations, [[original.id, team], [original.id, media], [original.id, PLAN_URL], [original.id, folder]]);
  assert.equal(f.created.length, 1);
  assert.equal(f.closed.length, 0);
});

test('a task tab left on the project media page recovers on the same tab after suspension', async () => {
  for (const role of ['status', 'tasks', 'flight']) {
    const f = fixture();
    const tab = await f.workspace.acquire({ role: 'tasks', url: PLAN_URL });
    await f.workspace.waitReady(tab.id, PLAN_URL);
    f.tabs.get(tab.id).url = media.split('?')[0];
    const w = f.restart();
    const acquired = await w.acquire({ role, key: event, url: PLAN_URL, fresh: role !== 'flight' });
    assert.equal(acquired.id, tab.id);
    await w.waitReady(tab.id, PLAN_URL);
    assert.equal((await w.inspect()).role, role);
    assert.deepEqual(f.navigations, [[tab.id, PLAN_URL]]);
    assert.deepEqual(f.reloads, role === 'flight' ? [] : [tab.id]);
    assert.equal(f.created.length, 1);
  }
});

test('recovery never navigates away from an unsettled, foreign or unrecognized page', async () => {
  for (const change of [{ url: media, status: 'loading' }, { url: draft, pendingUrl: media },
    { url: media.replace('c7ea6bbc', '12345678') }, { url: PLAN_URL + '/edit-plan' }]) {
    const f = fixture();
    const tab = await f.workspace.acquire({ role: 'tasks', url: PLAN_URL });
    await f.workspace.waitReady(tab.id, PLAN_URL);
    Object.assign(f.tabs.get(tab.id), change);
    await assert.rejects(f.restart().acquire({ role: 'status', url: PLAN_URL }), ownerBusy);
    assert.deepEqual(f.navigations, []);
  }
});

test('timed-out navigation is neither replaced nor refreshed before it can be consumed by a later worker', async () => {
  const f = fixture(), w = f.workspace;
  const tab = await w.acquire({ role: 'tasks', url: PLAN_URL, fresh: true });
  await w.waitReady(tab.id, PLAN_URL);
  f.clock.finishAt = 35000;
  await w.acquire({ role: 'status', url: PLAN_URL, fresh: true });
  await assert.rejects(w.waitReady(tab.id, PLAN_URL), /加载超时/);
  assert.deepEqual(f.reloads, [tab.id]);
  const next = f.restart();
  await assert.rejects(next.acquire({ role: 'weather', url: team }), ownerBusy);
  assert.equal((await next.acquire({ role: 'status', url: PLAN_URL, fresh: true })).id, tab.id);
  assert.equal((await next.waitReady(tab.id, PLAN_URL)).status, 'complete');
  assert.deepEqual(f.reloads, [tab.id]);
  assert.equal(f.navigations.length, 0);
  assert.equal(f.created.length, 1);
});

test('orphaned media, displaced original drafts, login redirects and manual changes never trigger a second renderer', async () => {
  const f = fixture();
  const t = await f.workspace.acquire({ role: 'media', url: media, key: 'm' });
  f.tabs.get(t.id).url = draft;
  assert.equal(await f.workspace.release('media', 'm'), false);
  await assert.rejects(f.restart().acquire({ role: 'weather', url: team }), ownerBusy);
  assert.equal((await f.workspace.inspect()).role, 'manual');
  f.tabs.get(t.id).outside = true;
  assert.equal(await f.workspace.inspect(), null);
  assert.equal(await f.workspace.release('media', 'm'), false);
  const t2 = await f.workspace.acquire({ role: 'tasks', url: PLAN_URL });
  f.tabs.get(t2.id).url = 'https://fh.dji.com/login';
  await assert.rejects(f.workspace.acquire({ role: 'tasks', url: PLAN_URL }), /登录已失效/);
  assert.equal((await f.workspace.inspect()).tab.id, t2.id);
  f.tabs.get(t2.id).url = draft;
  await assert.rejects(f.workspace.acquire({ role: 'weather', url: team }), ownerBusy);
  f.tabs.get(t2.id).url = PLAN_URL.replace('c7ea6bbc', '12345678');
  await assert.rejects(f.workspace.acquire({ role: 'flight', url: PLAN_URL, key: event }), ownerBusy);
  assert.equal(f.created.length, 2);
  assert.equal(f.closed.length, 0);
  assert.deepEqual(f.navigations, []);
});

test('legacy event draft wins migration; safe idle duplicates close and individual or foreign pages survive', async () => {
  const f = fixture();
  f.add(1, PLAN_URL);
  f.add(2, PLAN_URL);
  f.add(3, draft);
  f.add(4, team);
  f.add(5, media);
  f.add(6, team, { outside: true });
  f.add(7, media.replace('c7ea6bbc', 'ffffffff'));
  f.add(8, PLAN_URL, { active: true });
  Object.assign(f.saved, {
    ['flight-' + event]: 3, ['flight-entry-' + event]: { tabId: 3, phase: 'entered' },
    'flight-task-sync-tab': 1, 'flight-monitor-tab': 2, weatherTabId: 4,
    'flight-report-tab:other': { tabId: 5, lastUsedAt: 23 },
    'flight-report-tab:another-project': { tabId: 7, lastUsedAt: 24 },
  });
  const janitor = createTabJanitor(f.api, { workspace: f.workspace, now: f.options.now });
  await janitor.sweep({ startup: true });
  assert.deepEqual(f.closed.sort(), [1, 2, 4, 5]);
  assert.equal(f.saved[DJI_WORKSPACE].tabId, 3);
  assert.equal((await f.restart().inspect()).key, event);
  assert.equal((await f.workspace.acquire({ role: 'flight', url: PLAN_URL, key: event })).id, 3);
  assert.deepEqual([...f.tabs.keys()], [3, 6, 7, 8]);
  assert.ok(f.saved['flight-entry-' + event]);
});

test('an ambiguous draft is retained for the operator until the page returns to the project list', async () => {
  const f = fixture();
  f.add(4, draft);
  f.saved['flight-' + event] = f.saved['flight-' + other] = 4;
  assert.equal((await f.workspace.inspect()).role, 'manual');
  await assert.rejects(f.workspace.acquire({ role: 'flight', url: PLAN_URL, key: event }), ownerBusy);
  f.tabs.get(4).url = PLAN_URL;
  assert.equal((await f.restart().inspect()).role, 'idle');
  assert.equal((await f.workspace.acquire({ role: 'weather', url: team })).id, 4);
  assert.equal(f.created.length, 0);
});

test('concurrent first requests for two events grant exactly one durable owner', async () => {
  const f = fixture();
  const results = await Promise.allSettled([event, other].map(key => f.workspace.acquire({ role: 'flight', key, url: PLAN_URL })));
  assert.deepEqual(results.map(r => r.status), ['fulfilled', 'rejected']);
  assert.equal(results[1].reason.code, 'DJI_WORKSPACE_BUSY');
  assert.equal(f.created.length, 1);
  assert.equal((await f.restart().inspect()).key, event);
});

test('prohibits arbitrary navigation even if a request supplied an untrusted URL', async () => {
  const f = fixture();
  for (const url of [draft, 'https://www.example.com', PLAN_URL.replace('c7ea6bbc', '12345678')])
    await assert.rejects(f.workspace.acquire({ role: 'tasks', url }), /地址无效/);
  assert.equal(f.created.length, 0);
});

test('retiring a migrated event hands the slot to a second known legacy draft without touching its form', async () => {
  const f = fixture();
  f.add(1, draft); f.add(2, draft);
  f.saved['flight-' + event] = 1;
  f.saved['flight-' + other] = 2;
  assert.equal((await f.workspace.inspect()).sawDraft, true);
  f.tabs.get(1).url = PLAN_URL;
  assert.equal(await f.workspace.release('flight', event), true);
  const state = await f.restart().inspect();
  assert.deepEqual([state.key, state.tab.id, state.sawDraft], [other, 2, true]);
  assert.equal(f.tabs.get(2).url, draft);
  assert.equal(f.created.length, 0);
  assert.deepEqual(f.closed, [1]);
});

test('same group cold entry, discarded list and interrupted navigation resume without creating another renderer', async () => {
  const f = fixture();
  f.add(8, 'about:blank', { status: 'loading' });
  f.saved['flight-' + event] = 8;
  f.saved['flight-entry-' + event] = { tabId: 8, phase: 'waiting' };
  assert.equal((await f.workspace.inspect()).key, event);
  assert.equal((await f.restart().acquire({ role: 'flight', key: event, url: PLAN_URL })).id, 8);
  Object.assign(f.tabs.get(8), { status: 'complete', url: PLAN_URL });
  assert.ok(await f.workspace.release('flight', event));
  f.api.tabs.updateInGroup = async () => { throw Error('worker suspended immediately before navigation'); };
  await assert.rejects(f.workspace.acquire({ role: 'flight', key: other, url: PLAN_URL.replace('#/plan', '#/team') }), /地址无效/);
  await assert.rejects(f.workspace.acquire({ role: 'weather', url: team }), /worker suspended/);
  assert.equal(f.saved[DJI_WORKSPACE].fromUrl, PLAN_URL);
  f.api.tabs.updateInGroup = async (id, options, guard) => { const tab = f.tabs.get(id); assert.ok(guard(tab)); return Object.assign(tab, options); };
  assert.equal((await f.restart().acquire({ role: 'weather', url: team })).url, team);
  await f.workspace.waitReady(8, team);
  f.tabs.get(8).discarded = true;
  const w = createDjiWorkspace(f.api, { ...f.options, refresh: async tab => { f.reloads.push(tab.id); f.tabs.get(tab.id).discarded = false; } });
  await w.acquire({ role: 'weather', url: team });
  assert.equal((await w.waitReady(8, team)).discarded, false);
  assert.deepEqual(f.reloads, [8]);
  assert.equal(f.created.length, 0);
});

test('the heartbeat observes user takeover of a pending entry or a positively identified foreign form', async () => {
  for (const phase of ['acquiring', 'waiting', 'entered']) {
    const f = fixture();
    const tab = await f.workspace.acquire({ role: 'flight', key: event, url: PLAN_URL });
    f.saved['flight-entry-' + event] = phase === 'acquiring' ? { phase } : { phase, tabId: tab.id };
    f.tabs.get(tab.id).url = draft;
    if (phase === 'entered') {
      assert.equal((await f.workspace.inspect()).role, 'flight');
      assert.equal(await f.workspace.protectManual('flight', other, tab.id), false);
      assert.equal(await f.workspace.protectManual('flight', event, tab.id), true);
    }
    assert.equal((await f.restart().inspect()).role, 'manual');
    await assert.rejects(f.workspace.acquire({ role: 'open', url: PLAN_URL }), ownerBusy);
    f.tabs.get(tab.id).pendingUrl = PLAN_URL;
    assert.equal((await f.workspace.inspect()).role, 'manual');
    f.tabs.get(tab.id).url = PLAN_URL;
    delete f.tabs.get(tab.id).pendingUrl;
    assert.equal((await f.workspace.inspect()).role, 'idle');
    assert.equal(f.navigations.length, 0);
    assert.equal(f.created.length, 1);
  }
});

test('an expired flight can release only its own displaced lease on a completed project view', async () => {
  const f = fixture();
  const tab = await f.workspace.acquire({ role: 'flight', key: event, url: PLAN_URL });
  const release = key => f.workspace.release('flight', key, { expiredDraft: true });
  f.tabs.get(tab.id).url = media;
  assert.equal(await f.workspace.release('flight', event), false);
  assert.equal(await release(other), false);
  f.tabs.get(tab.id).pendingUrl = draft;
  assert.equal(await release(event), false);
  delete f.tabs.get(tab.id).pendingUrl;
  assert.equal(await release(event), true);
  assert.equal((await f.workspace.inspect()).role, 'idle');
  assert.equal(f.navigations.length, 0);
});

test('acknowledged slow flight navigation is sent once and its old source cannot reclaim a later manual change', async () => {
  const f = fixture();
  const tab = await f.workspace.acquire({ role: 'weather', url: team });
  await f.workspace.waitReady(tab.id, team);
  const calls = [];
  // Chrome has accepted navigation, but still exposes the old complete tab.
  f.api.tabs.updateInGroup = async (id, options) => { calls.push(options.url); return { ...f.tabs.get(id) }; };
  const request = { role: 'flight', key: event, url: PLAN_URL };
  const w = f.restart();
  await w.acquire(request);
  await w.acquire(request);
  await f.restart().acquire(request);
  assert.deepEqual(calls, [PLAN_URL]);
  f.tabs.get(tab.id).url = PLAN_URL;
  assert.equal((await w.inspect()).fromUrl, undefined);
  f.tabs.get(tab.id).url = draft;
  await w.inspect();
  f.tabs.get(tab.id).url = team;
  assert.equal((await w.acquire(request)).url, team);
  assert.deepEqual(calls, [PLAN_URL]);
  assert.equal(f.created.length, 1);
});

test('reconciliation reclaims a displaced flight page only on a completed view of the same project', async () => {
  for (const url of [team, media, draft, media.replace('c7ea6bbc', '12345678'), 'https://fh.dji.com/login']) {
    const f = fixture();
    const tab = await f.workspace.acquire({ role: 'flight', key: event, url: PLAN_URL });
    f.tabs.get(tab.id).url = url;
    f.saved['flight-submit-' + event] = { attemptedAt: 123 };
    const release = key => f.workspace.release('flight', key, { reconcile: true });
    assert.equal(await release(other), false);
    f.tabs.get(tab.id).status = 'loading';
    assert.equal(await release(event), false);
    f.tabs.get(tab.id).status = 'complete';
    assert.equal(await release(event), [team, media].includes(url));
    assert.equal(f.saved['flight-submit-' + event].attemptedAt, 123);
    assert.deepEqual(f.navigations, []);
  }
});
