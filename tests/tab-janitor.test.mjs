import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { readFileSync } from 'node:fs';
import { createTabJanitor, backgroundPage, LIMITS } from '../extension/src/tab-janitor.js';
import { PLAN_URL } from '../extension/src/flight-plan.js';
import { WEATHER_URL } from '../extension/src/dji-weather.js';

const DRAFT = `${PLAN_URL}/create-plan`;
const MEDIA = PLAN_URL.replace('#/plan', '#/media?page=1&size=50');
const CHART = 'https://aai.airins.cn/sniff/HistoryCloud?missionId=7';
const event = n => `${String(n).padStart(8, '0')}-0000-4000-8000-000000000000`;
const MINUTE = 60000;

// `grouped` is what the managed facade lists; `outside` exists in Chrome but
// was moved out of the App group by the user.
function fixture({ tabs = [], outside = [], stored = {}, busy = false } = {}) {
  const state = { time: 1_000_000_000, closed: [], reloaded: [], busy, online: true };
  const grouped = new Map(tabs.map(tab => [tab.id, { ...tab }]));
  const elsewhere = new Set(outside);
  const listeners = new Set();
  const chrome = {
    storage: { local: {
      get: async key => key == null ? { ...stored } : { [key]: stored[key] },
      set: async values => { Object.assign(stored, values); },
      remove: async keys => { for (const key of [].concat(keys)) delete stored[key]; },
    } },
    tabs: {
      query: async () => [...grouped.values()],
      getInGroup: async id => grouped.get(id),
      removeInGroup: async (id, accept) => {
        const tab = grouped.get(id);
        if (!tab || !accept(tab)) return false;
        grouped.delete(id); state.closed.push(id); return true;
      },
      onUpdated: { addListener: fn => listeners.add(fn), removeListener: fn => listeners.delete(fn) },
      reload: async id => { state.reloaded.push(id); for (const fn of listeners) fn(id, { status: 'loading' }); },
    },
  };
  const transient = new Set();
  const janitor = createTabJanitor(chrome, {
    now: () => state.time, busy: () => state.busy, transient: () => [...transient],
    exists: async id => grouped.has(id) || elsewhere.has(id), connected: () => state.online,
  });
  return { state, grouped, stored, transient, janitor, advance: ms => { state.time += ms; } };
}

test('a submitted flight page is closed after the grace period while its claim survives', async () => {
  const id = event(1);
  const f = fixture({
    tabs: [{ id: 5, url: PLAN_URL }, { id: 6, url: PLAN_URL }],
    stored: { [`flight-${id}`]: 5, [`flight-review-${id}`]: { tabId: 5 }, 'flight-task-sync-tab': 6 },
  });
  f.stored[`flight-submit-${id}`] = { attemptedAt: f.state.time };
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  f.advance(LIMITS.submittedGrace);
  assert.deepEqual((await f.janitor.sweep()).closed, [5]);
  assert.deepEqual(Object.keys(f.stored).sort(), ['flight-submit-' + id, 'flight-task-sync-tab']);
  assert.ok(f.grouped.has(6));
});

test('the page the operator is looking at is kept until they leave it', async () => {
  const id = event(2);
  const f = fixture({ tabs: [{ id: 5, url: PLAN_URL, active: true }], stored: { [`flight-${id}`]: 5 } });
  f.stored[`flight-submit-${id}`] = { attemptedAt: f.state.time };
  f.advance(LIMITS.flightIdle - 1);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  f.advance(1);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  f.grouped.get(5).active = false;
  assert.deepEqual((await f.janitor.sweep()).closed, [5]);
});

test('a draft remains open even after polling stops; its saved event ID cannot prove current form ownership', async () => {
  const id = event(3);
  const f = fixture({ tabs: [{ id: 5, url: DRAFT }], stored: { [`flight-${id}`]: 5 } });
  for (let elapsed = 0; elapsed < 120 * MINUTE; elapsed += 20000) {
    f.advance(20000);
    await f.janitor.touchFlight(id);
    if (elapsed % (5 * MINUTE) === 0) assert.deepEqual((await f.janitor.sweep()).closed, []);
  }
  f.advance(60 * MINUTE);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  f.advance(2 * MINUTE);
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, []);
  assert.equal(f.stored[`flight-${id}`], 5);
});

test('time without the client does not count against a waiting draft', async () => {
  const id = event(11);
  const f = fixture({ tabs: [{ id: 5, url: DRAFT }, { id: 6, url: PLAN_URL }], stored: { [`flight-${id}`]: 5, 'flight-monitor-tab': 6 } });
  await f.janitor.sweep();
  f.state.online = false;
  for (let i = 0; i < 40; i++) { f.advance(5 * MINUTE); assert.deepEqual((await f.janitor.sweep()).closed, []); }
  f.state.online = true;
  f.advance(60 * MINUTE);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
});

test('a page from an older extension gets a fresh clock instead of closing a live draft', async () => {
  const live = event(4), failed = event(5);
  const f = fixture({
    tabs: [{ id: 5, url: DRAFT }, { id: 6, url: DRAFT }],
    stored: { [`flight-${live}`]: 5, [`flight-${failed}`]: 6, [`flight-submit-${failed}`]: { attemptedAt: 1 } },
  });
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, []);
  assert.equal(f.stored[`flight-seen-${live}`], f.state.time);
  // Even a stored submission claim does not establish that the current
  // draft is the same form or that the operator is finished with it.
  f.advance(LIMITS.flightIdle);
  await f.janitor.touchFlight(live);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  assert.ok(f.stored[`flight-submit-${failed}`]);
  f.grouped.get(6).url = PLAN_URL;
  f.grouped.get(6).pendingUrl = DRAFT;
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, []);
  delete f.grouped.get(6).pendingUrl;
  assert.deepEqual((await f.janitor.sweep()).closed, [6]);
});

test('records of closed pages are removed and activity is not recorded for them', async () => {
  const id = event(6);
  const f = fixture({ stored: { [`flight-${id}`]: 5, [`flight-review-${id}`]: {}, [`flight-seen-${id}`]: 1, [`flight-seen-${event(7)}`]: 1 } });
  await f.janitor.sweep();
  assert.deepEqual(f.stored, {});
  await f.janitor.touchFlight(id);
  assert.deepEqual(f.stored, {});
});

test('a saved ID outside the App group or on another site is never closed', async () => {
  const moved = event(8), reused = event(9);
  const f = fixture({
    tabs: [{ id: 6, url: 'https://aai.airins.cn/sniff/HistoryCloud' }], outside: [5],
    stored: { [`flight-${moved}`]: 5, [`flight-${reused}`]: 6, [`flight-seen-${moved}`]: 1, [`flight-seen-${reused}`]: 1 },
  });
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  assert.equal(f.stored[`flight-${moved}`], 5);
  assert.equal(f.stored[`flight-${reused}`], undefined);
  assert.ok(f.grouped.has(6));
});

test('leftover background pages close after ten idle minutes; other pages are untouched', async () => {
  const f = fixture({
    tabs: [
      { id: 1, url: PLAN_URL }, { id: 2, url: PLAN_URL }, { id: 3, url: MEDIA }, { id: 4, url: CHART },
      { id: 5, url: WEATHER_URL }, { id: 6, url: DRAFT }, { id: 7, url: 'https://aai.airins.cn/sniff/HistoryCloud' },
      { id: 8, url: 'http://61.155.4.60:18080/#/home/map' }, { id: 9, url: PLAN_URL, active: true },
      { id: 10, url: MEDIA }, { id: 11, url: CHART }, { id: 12, url: PLAN_URL },
    ],
    stored: { 'flight-task-sync-tab': 1, 'flight-report-tab:a': { tabId: 10, lastUsedAt: 1 } },
  });
  f.transient.add(11);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  f.grouped.get(12).lastAccessed = f.state.time + MINUTE;
  f.advance(LIMITS.unownedIdle);
  assert.deepEqual((await f.janitor.sweep()).closed, [2, 3, 4, 5]);
  assert.deepEqual([...f.grouped.keys()], [1, 6, 7, 8, 9, 10, 11, 12]);
  f.advance(MINUTE);
  assert.deepEqual((await f.janitor.sweep()).closed, [12]);
});

test('worker start closes idle leftovers and preserves unowned drafts or in-progress navigations', async () => {
  const f = fixture({
    tabs: [{ id: 1, url: PLAN_URL }, { id: 2, url: PLAN_URL }, { id: 3, url: DRAFT }, { id: 4, url: MEDIA, active: true }, { id: 5, url: PLAN_URL, pendingUrl: DRAFT }],
    stored: { weatherTabId: 1 },
  });
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, [2]);
  f.advance(60 * MINUTE);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  assert.ok(f.grouped.has(3) && f.grouped.has(5));
});

test('one plan list is left for site health until a dedicated page exists', async () => {
  const f = fixture({ tabs: [{ id: 3, url: PLAN_URL }, { id: 2, url: PLAN_URL }, { id: 4, url: PLAN_URL }] });
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, [3, 4]);
  f.stored['flight-task-sync-tab'] = 9;
  f.grouped.set(9, { id: 9, url: PLAN_URL });
  assert.deepEqual((await f.janitor.sweep({ startup: true })).closed, [2]);
});

test('startup and idle sweeps protect the legacy status tab until ownership migration', async () => {
  const f = fixture({ tabs: [{ id: 3, url: PLAN_URL }], stored: { 'flight-monitor-tab': 3, 'flight-task-sync-tab': 3 } });
  await f.janitor.sweep({ startup: true });
  f.advance(60 * MINUTE);
  assert.deepEqual((await f.janitor.sweep()).closed, []);
  assert.ok(f.grouped.has(3));
});

test('nothing is closed while a flight plan or chart job is running', async () => {
  const id = event(10);
  const f = fixture({ tabs: [{ id: 5, url: PLAN_URL }, { id: 6, url: MEDIA }], stored: { [`flight-${id}`]: 5, [`flight-submit-${id}`]: { attemptedAt: 1 } }, busy: true });
  assert.deepEqual(await f.janitor.sweep({ startup: true }), { skipped: true, closed: [] });
  assert.equal(f.grouped.size, 2);
});

test('draft pages do not qualify for unowned background cleanup', () => {
  assert.equal(backgroundPage(DRAFT), false);
  assert.equal(backgroundPage('https://fh.dji.com/login'), false);
  assert.equal(backgroundPage('https://aai.airins.cn/sniff/Realtime'), false);
});

const worker = readFileSync(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
const opener = worker.slice(worker.indexOf('async function openBusinessSite(url)'), worker.indexOf('async function bridgeTabs()'));
test('opening DJI goes through its one workspace and opening other sites preserves their managed behavior', async () => {
  const other = 'https://aai.airins.cn/sniff';
  for (const capturing of [false, true]) {
    const calls = [];
    const context = {
      capturing, URL, PLAN_URL, SITE_PATTERNS: [], allowedUrl: url => [PLAN_URL, MEDIA, other].includes(url),
      transientTabs: new Set([1]),
      djiWorkspace: { acquire: async options => { calls.push(['workspace', options]); return { id: 3, windowId: 8 }; } },
      chrome: {
        tabs: {
          query: async () => [{ id: 1, url: other }, { id: 2, url: other }],
          update: async (id, options) => { calls.push(['update', id, options]); return { id, windowId: 8 }; },
          reload: async id => { calls.push(['reload', id]); },
          create: async () => assert.fail('a second tab was created'),
        },
        windows: { update: async (id, options) => { calls.push(['focus', id, options]); } },
      },
    };
    for (const url of [PLAN_URL, MEDIA]) {
      await vm.runInNewContext(opener + '; openBusinessSite(' + JSON.stringify(url) + ')', context);
      assert.deepEqual(JSON.parse(JSON.stringify(calls)), [
        ['workspace', { role: 'open', url, active: true, resetUrl: true }], ['focus', 8, { focused: true }],
      ]);
      calls.length = 0;
    }
    await vm.runInNewContext(opener + '; openBusinessSite(' + JSON.stringify(other) + ')', context);
    assert.deepEqual(JSON.parse(JSON.stringify(calls)), [['update', 2, { active: true }], ...(capturing ? [] : [['reload', 2]]), ['focus', 8, { focused: true }]]);
    await assert.rejects(vm.runInNewContext(opener + "; openBusinessSite('https://example.test/')", context), /不支持/);
  }
});
