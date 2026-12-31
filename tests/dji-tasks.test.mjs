import { createDjiWorkspace } from '../extension/src/dji-workspace.js';
import { reloadForRead } from '../extension/src/page-load.js';
import { evaluateBackgroundRead } from '../extension/src/background-read.js';
import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { parseHTML } from 'linkedom';
import { readFile } from 'node:fs/promises';
import { readDjiTasks } from '../extension/src/dji-tasks.js';
import { PLAN_URL } from '../extension/src/flight-plan.js';
const project = 'c7ea6bbc-110d-4dc9-ac75-4653ebbbca49';
const row = (id, extra = {}) => ({ uuid: `00000000-0000-4000-8000-${String(id).padStart(12,'0')}`, prj_uuid: project, sn: 'AHRXNBN00A029A', name: `巡查-${id}`, status: 5,
  begin_at: '2026-09-22T01:00:00Z', run_at: '2026-09-22T01:00:08Z', completed_at: '2026-09-22T01:25:01Z', folder_id: id + 100, folder_info: { expected_file_count: 4, uploaded_file_count: 4 }, media_upload_status: 2, ...extra });
function fixture({ total = 476, map = x => x, failurePage = 0, code = 0, token = 'fixture-user', auth = 'fixture-auth', document = undefined, pageTotal = () => total, pageRows = rows => rows } = {}) {
  const requests = [];
  const location = new URL(PLAN_URL.replace('#/plan', '#/team'));
  const context = { location, URLSearchParams, AbortSignal, setTimeout, document, localStorage: {getItem:k=>k==='x-user-token'?token:auth}, fetch: async (url, options) => {
    const u = new URL(url), page = Number(u.searchParams.get('page'));
    requests.push({url,options,page});
    assert.equal(u.origin, 'https://es-flight-api-cn.djigate.com');
    assert.equal(u.pathname, `/task/api/v2/workspaces/${project}/flight-tasks`);
    assert.equal(u.searchParams.get('page_size'), '50');
    assert.equal(u.searchParams.get('flight_task_status'), '2');
    assert.equal(options.method, 'GET'); assert.equal(options.credentials, 'omit'); assert.equal(options.redirect, 'error');
    if (page === failurePage) throw Error('untrusted upstream text');
    return {ok:true,json:async()=>({code,data: {list:pageRows(Array.from({length:Math.max(0,Math.min(50,pageTotal(page)-(page-1)*50))},(_,i)=>map(row((page-1)*50+i+1))),page),pagination:{page,page_size:50,total:pageTotal(page)}}})};
  }};
  return { requests, location, context, run: options => vm.runInNewContext(`(${readDjiTasks.toString()})(${JSON.stringify(location.href)}, ${JSON.stringify(options || {})})`, context) };
}
const leaf = text => ({ textContent: text, getClientRects: () => [1], querySelectorAll: () => [] });
const domTaskRow = (id, { type = '自动任务', name = '巡查-1', route = '南侧火点巡查航线-副本', planned = ['09:00', '09:23'], actual = ['09:00', '--'] } = {}) => {
  const uuid = `00000000-0000-4000-8000-${String(id).padStart(12,'0')}`;
  const cells = Array.from({ length: 6 }, (_, index) => ({ tagName: 'TD', textContent: ['', '', '', type, name, route][index] }));
  const group = values => ({ querySelector: selector => selector === '.start-time' ? leaf(values[0]) : selector === '.end-time' ? leaf(values[1]) : null });
  return { uuid, row: { getAttribute: key => key === 'data-row-key' ? uuid : null, children: cells, textContent: '', querySelectorAll: selector => selector === '.duration-box .time-content' ? [group(planned), group(actual)] : [] } };
};
test('reads all 476 records over bounded API pages without a DOM or navigation', async () => {
  const f = fixture(); const before = f.location.href; const tasks = new Map(); let cursor = null, rounds = 0;
  do {
    const result = await f.run({cursor,includeHistory:true});
    for(const task of result.tasks)tasks.set(task.taskId,task);
    cursor=result.cursor;rounds++;
    assert.equal(result.historyError,null); assert.equal(result.skipped,0);
    if(!cursor)assert.equal(result.historyComplete,true);
  } while(cursor && rounds<10);
  assert.equal(rounds,2);assert.equal(tasks.size,476);assert.equal(f.location.href,before);
  assert.deepEqual(f.requests.map(r=>r.page),[1,2,3,4,5,6,1,7,8,9,10]);
  assert.equal([...tasks.values()][0].mission.startTime,Date.parse('2026-09-22T01:00:00Z'));
});
test('refreshes latest tasks independently and upgrades an old DOM cursor safely', async () => {
  const f=fixture(); const r=await f.run({includeHistory:false,cursor:null});
  assert.equal(f.requests.length,1);assert.equal(r.historyComplete,false);
  await f.run({includeHistory:true,cursor:{after:'old-page-signature'}});
  assert.equal(f.requests[2].page,2);
});
test('failed history keeps the uncommitted page for retry and retains fresh data',async()=>{
  const f=fixture({failurePage:3});const r=await f.run();
  assert.equal(r.tasks.length,100);assert.equal(r.cursor.page,3);assert.equal(r.historyComplete,false);
  assert.match(r.historyError,/接口暂时无法连接/);assert.doesNotMatch(r.historyError,/untrusted/);
});
test('retains failed flights without fabricating their actual finish time or generating reports',async()=>{
  const f=fixture({total:1,map:r=>({...r,status:1,completed_at:null,folder_id:0,folder_info:null,media_upload_status:0})});
  const r=await f.run();assert.equal(r.tasks.length,1);const t=r.tasks[0];
  assert.equal(t.actualTimeMissing,true);assert.equal(t.mission.endTime,0);assert.equal(t.mediaReady,false);assert.equal(t.noMedia,true);
  assert.equal(t.status,'执行失败');assert.ok(t.plannedStartTime>0);assert.equal(r.skipped,0);
});
test('copies visible DJI type, route, date and partial actual time into the task identity', async()=>{
  const item = domTaskRow(1);
  // Current FlightHub keys the date separator row as well as task rows.
  // The separator must not be treated as a task or erase the active date;
  // keep it separate from the UUID-keyed task.
  const document = { querySelectorAll: () => [{ getAttribute: () => 'date-row', textContent: '2026-09-22', children: [], querySelectorAll: () => [] }, item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, status: 1, run_at: null, completed_at: null, folder_id: 0, folder_info: null, media_upload_status: 0 }) });
  const task = (await f.run()).tasks[0];
  assert.equal(task.taskType, '自动任务'); assert.equal(task.routeName, '南侧火点巡查航线-副本');
  assert.equal(task.mission.startTime, Date.parse('2026-09-22T01:00:00Z')); assert.equal(task.mission.endTime, 0);
  assert.equal(task.actualTimeMissing, true);
});
test('recovers actual times from the matching rendered row across Beijing midnight', async () => {
  const { document } = parseHTML(`<table><tbody>
    <tr><td>2026-09-22 今天</td></tr>
    <tr data-row-key="${row(1).uuid}"><td class="duration-box">
      <div class="time-content"><span class="start-time">23:35</span><span class="end-time">23:59</span></div>
      <div class="time-content"><span class="start-time">23:50</span><span class="end-time">00:10</span></div>
    </td></tr></tbody></table>`);
  const f = fixture({ total: 1, document, map: r => ({ ...r, begin_at: null, run_at: null, completed_at: null }) });
  const [task] = (await f.run()).tasks;
  assert.equal(task.plannedStartTime, Date.parse('2026-09-22T23:35:00+08:00'));
  assert.equal(task.mission.startTime, Date.parse('2026-09-22T23:50:00+08:00'));
  assert.equal(task.mission.endTime, Date.parse('2026-09-23T00:10:00+08:00'));
  assert.equal(task.actualTimeMissing, false);
});
test('keeps dated API times when a visible row has older minute labels', async () => {
  const item = domTaskRow(1, { actual: ['08:57', '09:20'] });
  const document = { querySelectorAll: () => [{ textContent: '2026-09-22' }, item.row] };
  const [task] = (await fixture({ total: 1, document }).run()).tasks;
  assert.equal(task.mission.startTime, Date.parse('2026-09-22T09:00:00+08:00'));
  assert.equal(task.mission.endTime, Date.parse('2026-09-22T09:25:00+08:00'));
});
test('a lone end clock never becomes an actual start time', async () => {
  const { document } = parseHTML(`<table><tbody><tr><td>2026-09-22</td></tr>
    <tr data-row-key="${row(1).uuid}"><td class="duration-box">
      <div class="time-content"><span class="start-time">09:00</span></div>
      <div class="time-content"><span class="end-time">09:20</span></div>
    </td></tr></tbody></table>`);
  const f = fixture({ total: 1, document, map: r => ({ ...r, run_at: null, completed_at: null }) });
  const [task] = (await f.run()).tasks;
  assert.equal(task.mission.startTime, 0);
  assert.equal(task.mission.endTime, Date.parse('2026-09-22T09:20:00+08:00'));
  assert.equal(task.mediaReady, false);
});
test('reads the concrete partial-execution reason from the rendered status tooltip', async()=>{
  const item = domTaskRow(1);
  let tooltipOpen = false;
  item.row.textContent = '部分执行';
  item.row.querySelector = selector => selector.includes('info-icon')
    ? { click: () => { tooltipOpen = !tooltipOpen; } }
    : null;
  const reason = '2026-10-17 15:25:04 飞行器执行飞行任务过程中低电量返航，无法完成航线飞行（错误码：321773）';
  const tooltip = { textContent: reason, getClientRects: () => [1] };
  const document = { querySelectorAll: selector => selector.includes('tooltip') || selector.includes('[role="tooltip"]')
    ? (tooltipOpen ? [tooltip] : [])
    : [{ getAttribute: () => null, textContent: '2026-10-17' }, item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, status: 8 }) });
  const task = (await f.run({ includeHistory: false })).tasks[0];
  assert.equal(task.partialReason, reason);
  assert.equal(tooltipOpen, false);
});
test('requires real media readiness and supports fixed auth fallback',async()=>{
  const f=fixture({total:1,token:null,map:r=>({...r,media_upload_status:1,folder_info:{expected_file_count:10,uploaded_file_count:2}})});
  const r=await f.run();assert.equal(r.tasks[0].mediaReady,false);assert.equal(r.tasks[0].mediaFolderId,101);assert.equal(r.tasks[0].mediaUploadedCount,2);assert.equal(r.tasks[0].mediaExpectedCount,10);
  assert.equal(f.requests[0].options.headers['X-Auth-Token'],'fixture-auth');
  assert.equal(JSON.stringify(r).includes('fixture-auth'),false);
});
test('uses the rendered FlightHub upload receipt when the API omits folder counts', async () => {
  const item = domTaskRow(1);
  item.row.querySelector = selector => selector === '.media-td' ? { textContent: '上传结束 (2/2)' } : null;
  const document = { querySelectorAll: () => [{ getAttribute: () => null, textContent: '2026-09-22' }, item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, folder_info: null, media_upload_status: 2 }) });
  const task = (await f.run({ includeHistory: false })).tasks[0];
  assert.equal(task.mediaFolderId, 101);
  assert.equal(task.mediaUploadedCount, 2);
  assert.equal(task.mediaExpectedCount, 2);
  assert.equal(task.mediaReady, true);
  assert.equal(task.noMedia, false);
});
test('keeps missing media counts unknown instead of persisting 0/0', async () => {
  const f = fixture({ total: 1, map: r => ({ ...r, folder_info: null, media_upload_status: 1 }) });
  const task = (await f.run({ includeHistory: false })).tasks[0];
  assert.equal(task.mediaFolderId, 101);
  assert.equal(task.mediaReady, false);
  assert.equal(task.noMedia, false);
  assert.equal('mediaUploadedCount' in task, false);
  assert.equal('mediaExpectedCount' in task, false);
});
for (const [text, ready, count] of [['上传结束（ 2 / 2 ）', true, 2], ['上传结束', true, undefined], ['上传中（0/0）', false, undefined]]) {
  test('reads the FlightHub media receipt ' + text + ' without inventing counts', async () => {
    const item = domTaskRow(1);
    item.row.querySelector = selector => selector === '.media-td' ? { textContent: text } : null;
    const document = { querySelectorAll: () => [item.row] };
    const f = fixture({ total: 1, document, map: r => ({ ...r, status: 8, folder_info: null, media_upload_status: 1 }) });
    const [task] = (await f.run()).tasks;
    assert.equal(task.mediaReady, ready);
    assert.equal(task.noMedia, false);
    assert.equal(task.mediaUploadedCount, count);
    assert.equal(task.mediaExpectedCount, count);
  });
}
for (const initialCell of [null, { textContent: '' }]) test('waits for a late ' + (initialCell ? 'media label' : 'media cell') + ' after the task name renders', async () => {
  const item = domTaskRow(1);
  let elapsed = 0;
  item.row.querySelector = selector => selector === '.media-td' ? (elapsed >= 400 ? { textContent: '上传结束 (3/3)' } : initialCell) : null;
  const document = { querySelectorAll: () => [item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, folder_info: null, media_upload_status: 1 }) });
  f.context.Date = class extends Date { static now() { return Date.UTC(2026, 11, 2) + elapsed; } };
  f.context.setTimeout = (resolve, ms) => { elapsed += ms; resolve(); };
  const [task] = (await f.run()).tasks;
  assert.equal(task.mediaReady, true);
  assert.equal(task.mediaExpectedCount, 3);
  assert.ok(elapsed >= 400 && elapsed <= 2000);
});
test('a visible upload in progress waits even when the counters already match', async () => {
  const item = domTaskRow(1);
  item.row.querySelector = selector => selector === '.media-td' ? { textContent: '上传中（2/2）' } : null;
  const document = { querySelectorAll: () => [item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, media_upload_status: 1, folder_info: null }) });
  const [task] = (await f.run()).tasks;
  assert.equal(task.mediaUploadedCount, 2);
  assert.equal(task.mediaReady, false);
});
test('does not treat an in-progress 0/0 upload row as complete', async () => {
  const item = domTaskRow(1);
  item.row.querySelector = selector => selector === '.media-td' ? { textContent: '上传中 (0/0)' } : null;
  const document = { querySelectorAll: () => [{ getAttribute: () => null, textContent: '2026-09-22' }, item.row] };
  const f = fixture({ total: 1, document, map: r => ({ ...r, folder_info: null, media_upload_status: 1 }) });
  const task = (await f.run({ includeHistory: false })).tasks[0];
  assert.equal(task.mediaReady, false);
  assert.equal(task.noMedia, false);
  assert.equal('mediaUploadedCount' in task, false);
  assert.equal('mediaExpectedCount' in task, false);
});
test('an upload in progress with no folder yet is not an empty flight', async () => {
  const f = fixture({ total: 1, map: r => ({ ...r, folder_id: 0, folder_info: { uploaded_file_count: 0, expected_file_count: 0 }, media_upload_status: 1 }) });
  const [task] = (await f.run()).tasks;
  assert.equal(task.noMedia, false);
  assert.equal(task.mediaReady, false);
});
test('rejects wrong project, missing login, invalid task identity and failed business receipts',async()=>{
  const bad=fixture();bad.location.pathname='/wrong-project';await assert.rejects(bad.run(),/项目不匹配/);assert.equal(bad.requests.length,0);
  await assert.rejects(fixture({token:null,auth:null}).run(),/登录/);
  await assert.rejects(fixture({code:200401}).run(),/登录已过期/);
  await assert.rejects(fixture({total:1,map:r=>({...r,prj_uuid:'other'})}).run(),/身份/);
});
test('worker task sync reads FlightHub API independently of SPA rendering', async t => {
  const source = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const sync = source.slice(source.indexOf('async function syncDjiTasks('), source.indexOf('async function syncDjiRoutes('));
  const dateHeader = '<table><tbody><tr data-row-key="day"><td>2026-09-22</td></tr></tbody></table>';
  function workerPage({ html = '', total = 1, code = 0, render } = {}) {
    const { document } = parseHTML(`<html><body>${html}</body></html>`);
    const page = fixture({ document, total, code });
    page.location.href = PLAN_URL;
    let elapsed = 0;
    const requestTimes = [];
    const fetch = page.context.fetch;
    page.context.fetch = (...args) => { requestTimes.push(elapsed); return fetch(...args); };
    page.context.Date = class extends Date { static now() { return Date.UTC(2026, 11, 2) + elapsed; } };
    page.context.setTimeout = (resolve, ms) => {
      elapsed += ms;
      render?.(document, elapsed);
      resolve();
    };
    const tab = { id: 4, url: PLAN_URL };
    const worker = {
      PLAN_URL, readDjiTasks, evaluateBackgroundRead, taskTabFor: async () => tab,
      evaluationValue: response => response.result.value,
      debuggerSession: { acquire: async () => true, release: async () => {} },
      chrome: { tabs: { getInGroup: async () => tab }, debugger: { sendCommand: async (_target, method, parameters) => {
        if (method === 'Runtime.evaluate') {
          const value = await vm.runInNewContext(parameters.expression, page.context);
          return { result: { value } };
        }
      } } },
    };
    return { requestTimes, elapsed: () => elapsed, run: () => vm.runInNewContext(sync + '\nsyncDjiTasks({ includeHistory: true })', worker) };
  }

  await t.test('a keyed date separator never blocks real API tasks', async () => {
    const page = workerPage({ html: dateHeader });
    const result = await page.run();
    assert.deepEqual(page.requestTimes, [0]);
    assert.equal(result.tasks[0].taskId, row(1).uuid);
    assert.equal(result.tasks[0].mission.endTime, Date.parse(row(1).completed_at) - 1000);
    assert.equal(result.tasks[0].routeName, undefined);
    assert.ok(page.elapsed() <= 2000);
  });
  await t.test('delayed matching rows enrich API tasks while an unrelated spinner stays active', async () => {
    const page = workerPage({
      html: '<aside class="ant-spin-spinning"></aside>' + dateHeader,
      render(document) {
        if (document.querySelector('.plan-name-wrapper')) return;
        document.querySelector('tbody').insertAdjacentHTML('beforeend',
          `<tr data-row-key="${row(1).uuid}"><td></td><td></td><td></td><td>自动任务</td><td><span class="plan-name-wrapper">巡查-1</span></td><td><a>东侧航线</a></td></tr>`);
      },
    });
    const result = await page.run();
    assert.deepEqual(page.requestTimes, [0]);
    assert.equal(result.tasks[0].routeName, '东侧航线');
    assert.equal(result.tasks[0].taskType, '自动任务');
  });
  await t.test('a genuine zero total succeeds on a blank page', async () => {
    const page = workerPage({ total: 0 });
    const result = await page.run();
    assert.deepEqual(page.requestTimes, [0]);
    assert.equal(result.tasks.length, 0);
    assert.equal(result.total, 0);
    assert.equal(result.historyComplete, true);
    assert.equal(page.elapsed(), 0);
  });
  await t.test('an expired session returns the API diagnostic even on a blank page', async () => {
    const page = workerPage({ code: 200401 });
    await assert.rejects(page.run(), /登录已过期/);
    assert.deepEqual(page.requestTimes, [0]);
    assert.equal(page.elapsed(), 0);
  });
});
test('worker migrates its saved task page without creating an additional media page',async()=>{
  const source=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const sync=source.slice(source.indexOf('async function syncDjiTasks('),source.indexOf('async function bridgeTabs('));
  const tabs=[{id:1,url:PLAN_URL.replace('#/plan','#/team'),status:'complete',active:true},{id:2,url:PLAN_URL.replace('#/plan','#/media?page=1&size=50'),status:'complete'},{id:3,url:PLAN_URL,status:'complete',active:false},{id:4,url:PLAN_URL,status:'complete',active:false}];
  const stored={'flight-task-history-tab':3,'flight-task-sync-tab':4};const removed=[];let creates=0;
  const context=vm.createContext({evaluateBackgroundRead,PLAN_URL,readDjiTasks, evaluationValue:r=>r.result.value,debuggerSession:{acquire:async()=>true,release:async()=>{}},chrome:{debugger:{sendCommand:async()=>({result:{value:{url:PLAN_URL,tasks:[],cursor:null}}})},tabs:{query:async()=>tabs,getInGroup:async id=>tabs.find(t=>t.id===id),create:async()=>{creates++;throw Error('unexpected tab')},remove:async ids=>removed.push(...ids)},storage:{local:{get:async()=>stored,set:async v=>Object.assign(stored,v),remove:async keys=>[].concat(keys).forEach(k=>delete stored[k])}}}});
  context.djiWorkspace = createDjiWorkspace(context.chrome, { refresh: async () => {} });
  vm.runInContext(source.slice(source.indexOf('async function taskTabFor('), source.indexOf('const REPORT_MEDIA_ROOT')), context);
  vm.runInContext(sync,context);for(let i=0;i<3;i++)await vm.runInContext('syncDjiTasks({includeHistory:true,cursor:null})',context);
  assert.equal(creates,0);assert.deepEqual(removed,[]);assert.equal(stored['flight-report-media-tab'],undefined);
});

test('task sync reuses the existing managed plan without moving an active media or weather page', async () => {
  const source = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const sync = source.slice(source.indexOf('async function syncDjiTasks('), source.indexOf('async function bridgeTabs('));
  const tabs = [
    { id: 1, url: PLAN_URL.replace('#/plan', '#/media?page=1&size=50'), status: 'complete', active: true },
    { id: 2, url: PLAN_URL.replace('#/plan', '#/team'), status: 'complete', active: false },
    { id: 3, url: PLAN_URL, status: 'complete', active: false },
  ];
  const calls = [], saved = {};
  const context = vm.createContext({ evaluateBackgroundRead, PLAN_URL, readDjiTasks, evaluationValue: r => r.result.value,
    debuggerSession: { acquire: async () => true, release: async () => {} },
    chrome: { debugger: { sendCommand: async ({ tabId }, method) => { if (method === 'Runtime.evaluate') calls.push(tabId); return { result: { value: { url: PLAN_URL, tasks: [], cursor: null } } }; } },
      tabs: { query: async () => tabs, getInGroup: async id => tabs.find(t => t.id === id), create: async options => { assert.equal(options.active, false); const tab = { id: 4, url: options.url, status: 'complete' }; tabs.push(tab); return tab; }, remove: async () => {} },
      storage: { local: { get: async () => ({ ...saved }), set: async value => Object.assign(saved, value), remove: async () => {} } } } });
  context.djiWorkspace = createDjiWorkspace(context.chrome, { refresh: async () => {} });
  vm.runInContext(source.slice(source.indexOf('async function taskTabFor('), source.indexOf('const REPORT_MEDIA_ROOT')), context);
  vm.runInContext(sync, context);
  await vm.runInContext('syncDjiTasks({ includeHistory: false, cursor: null })', context);
  assert.deepEqual(calls, [3]);
  assert.equal(tabs.length, 3);
});

test('report list and photos keep their directory and release the same workspace for the next report', async () => {
  const source = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const stored = {}, tabs = [];
  const chrome = { storage: { local: {
    get: async () => structuredClone(stored),
    set: async values => Object.assign(stored, structuredClone(values)),
    remove: async keys => [].concat(keys).forEach(key => delete stored[key]),
  } }, tabs: {
    query: async () => tabs,
    create: async options => { const tab = { id: 10, status: 'complete', ...options }; tabs.push(tab); return tab; },
    getInGroup: async id => tabs.find(tab => tab.id === id),
    updateInGroup: async (id, update, accept) => {
      const tab = tabs.find(tab => tab.id === id);
      assert.ok(accept(tab));
      return Object.assign(tab, update);
    },
  } };
  const workspace = () => createDjiWorkspace(chrome, { refresh: async () => {} });
  const context = vm.createContext({ chrome, PLAN_URL, djiWorkspace: workspace() });
  const reportTabFor = vm.runInContext(source.slice(source.indexOf('const REPORT_MEDIA_ROOT'), source.indexOf('const debuggerSession =')) + '\nreportTabFor', context);
  const list = mediaKey => reportTabFor({ type: 'flight-dji-list', mediaKey });
  const photo = mediaKey => reportTabFor({ type: 'flight-dji-image', mediaKey });
  const first = await list('task-a');
  const root = first.tab.url;
  tabs[0].url = root + '&pid=57';
  context.djiWorkspace = workspace(); // service-worker suspension between listing and fetching a photo
  assert.equal((await photo('task-a')).tab.url, tabs[0].url);
  await assert.rejects(photo('task-b'), /目录已变化/);
  await assert.rejects(list('task-b'), /占用/);
  assert.ok(await context.djiWorkspace.release('media', 'task-a'));
  assert.equal((await list('task-b')).tab.url, root);
  assert.equal(await context.djiWorkspace.release('media', 'task-a'), false);
  assert.equal((await photo('task-b')).tab.id, first.tab.id);
  assert.equal(tabs.length, 1);
});

test('restarts history if new executions shift the pagination total', async()=>{
 const f=fixture({total:477});const r=await f.run({includeHistory:true,cursor:{apiVersion:1,page:7,total:476}});
 assert.equal(f.requests[1].page,2);assert.equal(r.cursor.total,477);
});

test('reports exact scan boundaries across bounded leases and omits them for latest-only refresh', async () => {
  const f=fixture({total:301});
  const first=await f.run();
  assert.deepEqual(JSON.parse(JSON.stringify(first.historyScan)),{startPage:2,nextPage:7,total:301});
  const last=await f.run({cursor:first.cursor});
  assert.deepEqual(JSON.parse(JSON.stringify(last.historyScan)),{startPage:7,nextPage:8,total:301});
  assert.equal(last.historyComplete,true);
  assert.equal((await f.run({includeHistory:false})).historyScan,null);
});
test('invalidates a scan when the platform total changes within a lease', async () => {
  const f=fixture({total:301,pageTotal:page=>page===1?301:302});
  const result=await f.run();
  assert.equal(result.historyComplete,false);assert.equal(result.historyScan,null);
  assert.equal(result.cursor.page,2);assert.match(result.historyError,/总数/);
  assert.equal(result.tasks.length,50);
});
test('does not declare a short final page complete', async () => {
  const f=fixture({total:51,pageRows:(rows,page)=>page===2?[]:rows});
  const result=await f.run();
  assert.equal(result.historyComplete,false);assert.equal(result.cursor.page,2);
  assert.match(result.historyError,/不完整/);
});

// Field contract verified against FlightHub plan-app index.c58c6fa0.js.
test('reads API wayline names for all historical pages without visible rows', async () => {
  const f = fixture({ total: 76, map: r => ({ ...r, wayline: { name: `航线-${r.name}` } }) });
  const result = await f.run();
  assert.equal(result.tasks.length, 76);
  assert.ok(result.tasks.every(t => t.routeName === `航线-${t.mission.missionName}`));
});
test('uses authoritative API route over DOM and joins multi-wayline progress in platform order', async () => {
  const item = domTaskRow(1, { route: '旧页面航线' });
  const document = { querySelectorAll: () => [item.row] };
  const single = fixture({ total: 1, document, map: r => ({ ...r, wayline: { name: '实际执行航线' } }) });
  assert.equal((await single.run()).tasks[0].routeName, '实际执行航线');
  const multi = fixture({ total: 1, map: r => ({ ...r, wayline_count: 2, wayline: { name: '首条航线' },
    wayline_progress: [{ name: '东侧航线' }, { name: '南侧航线' }] }) });
  assert.equal((await multi.run()).tasks[0].routeName, '东侧航线、南侧航线');
});
test('does not borrow DOM route or execution times from another task with the same plan name', async () => {
  const item = domTaskRow(2);
  const document = { querySelectorAll: () => [item.row] };
  const f = fixture({ total: 1, document });
  const task = (await f.run()).tasks[0];
  assert.equal(task.routeName, undefined);
  assert.equal(task.mission.endTime, Date.parse('2026-09-22T01:25:00Z'));
});

test('slow plan loads survive timeouts and worker restarts; status and sync share and consume each refreshed document once', async () => {
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function watchFlight(job)'), worker.indexOf('async function syncDjiRoutes()'));
  const tabs = [], stored = {}, refreshes = [], reads = [];
  const name = 'PM2.5超标巡查-20261202-09';
  const listeners = new Set();
  let now = 0, delay = 35000, completeAt;
  const advance = ms => {
    now += ms;
    if (tabs[0]?.status === 'loading' && now >= completeAt) {
      tabs[0].status = 'complete';
      for (const fn of listeners) fn(1, { status: 'complete' });
    }
  };
  const chrome = {
    storage: { local: { get: async () => ({ ...stored }), set: async items => Object.assign(stored, items), remove: async key => { delete stored[key]; } } },
    tabs: {
      getInGroup: async id => tabs.find(tab => tab.id === id), query: async () => tabs,
      onUpdated: { addListener: fn => listeners.add(fn), removeListener: fn => listeners.delete(fn) },
      create: async options => {
        const tab = { ...options, id: tabs.length + 1, status: 'loading' };
        tabs.push(tab); completeAt = now + delay; return tab;
      },
      reload: async id => {
        tabs[0].status = 'loading'; completeAt = now + delay;
        refreshes.push(id);
        for (const fn of listeners) fn(id, { status: 'loading' });
      },
    },
    debugger: { sendCommand: async ({ tabId }, method, params) => {
      if (method !== 'Runtime.evaluate') return;
      reads.push(tabId);
      const value = params.expression.startsWith('(' + readDjiTasks.toString()) ? { url: PLAN_URL, tasks: [] } : { url: PLAN_URL, name, status: '执行中' };
      return { result: { value } };
    } },
  };
  const { readFlightStatus } = await import('../extension/src/flight-plan.js');
  const manager = () => createDjiWorkspace(chrome, {
    now: () => now, pause: async ms => advance(ms), refresh: tab => reloadForRead(chrome, tab, 20000, 'workspace'),
  });
  const context = vm.createContext({ chrome, PLAN_URL, readDjiTasks, readFlightStatus, evaluationValue: r => r.result.value,
    debuggerSession: { acquire: async () => true, release: async () => {} }, evaluateBackgroundRead, djiWorkspace: manager() });
  vm.runInContext(worker.slice(worker.indexOf('async function taskTabFor('), worker.indexOf('const REPORT_MEDIA_ROOT')), context);
  const functions = vm.runInContext(source + ';({ watchFlight, syncDjiTasks })', context);
  const status = () => functions.watchFlight({ eventId: '00000000-0000-4000-8000-000000000001', name });
  await assert.rejects(functions.syncDjiTasks({}), /司空工作页加载超时/);
  assert.deepEqual(refreshes, []);
  advance(15000);  // cold document finished between leases
  context.djiWorkspace = manager();  // new extension worker, same ownership and pending document
  await status();
  assert.deepEqual(refreshes, []);
  await assert.rejects(functions.syncDjiTasks({}), /司空工作页加载超时/);
  assert.deepEqual(refreshes, [1]);
  await functions.syncDjiTasks({});  // reload finishes during this lease
  assert.deepEqual(refreshes, [1]);
  delay = 200;
  await status();  // previous document was consumed, restore a fresh list for status filters
  assert.equal(tabs.length, 1);
  assert.equal(tabs[0].active, false);
  assert.deepEqual(reads, [1, 1, 1]);
  assert.deepEqual(refreshes, [1, 1]);
});

test('submission lookup scans one additional history page without touching a draft or report progress', async () => {
  const f = fixture({ total: 160, document: { querySelectorAll: () => assert.fail('must not touch the draft') } });
  f.location.hash = '#/plan/create-plan';
  const options = { lookupName: '巡查-130' };
  const first = await f.run(options);
  assert.equal(first.nextPage, 3);
  assert.equal(first.endedTask, null);
  const second = await f.run({ ...options, page: first.nextPage });
  assert.equal(second.endedTask.taskId, row(130).uuid);
  assert.equal(second.endedTask.status, '执行成功');
  assert.equal(second.cursor, undefined);
  assert.deepEqual(f.requests.map(r => r.page), [1, 2, 1, 3]);
  assert.equal(f.location.hash, '#/plan/create-plan');
  assert.equal((await f.run({ ...options, page: 4 })).nextPage, 2);
});
test('duplicate, wrong dock and incomplete history cannot supply a terminal result', async () => {
  for (const map of [r => ({ ...r, name: '巡查-1' }), r => ({ ...r, sn: 'foreign' }), r => ({ ...r, prj_uuid: 'foreign' })]) {
    const result = await fixture({ total: 2, map }).run({ lookupName: '巡查-1' });
    assert.equal(result.conflict, true);
    assert.equal(result.endedTask, undefined);
  }
  const failed = await fixture({ total: 100, failurePage: 2 }).run({ lookupName: '巡查-75' });
  assert.equal(failed.apiUnavailable, true);
  assert.equal(failed.endedTask, undefined);
});
test('topology is optional, validates the exact airport, and cannot become a flight receipt', async () => {
  for (const online of [true, false, null]) {
    const f = fixture({ total: 0 });
    const api = f.context.fetch;
    let checks = 0;
    f.context.fetch = async (url, options) => {
      if (!url.endsWith('/topologies')) return api(url, options);
      assert.equal(options.method, 'GET');
      assert.equal(url, 'https://es-flight-api-cn.djigate.com/manage/api/v1/projects/' + project + '/topologies');
      checks++;
      const device = { device_sn: online === null ? 'wrong' : 'AHRXNBN00A029A', device_model: { key: '3-3-0' }, device_online_status: !!online };
      return { ok: true, json: async () => ({ code: 0, data: { list: [{ parents: [device] }] } }) };
    };
    await f.run({ lookupName: '巡查-1' });
    assert.equal(checks, 0);
    const result = await f.run({ lookupName: '巡查-1', checkDock: true });
    assert.equal(checks, 1);
    assert.equal(result.dockOnline, online);
    assert.equal(result.endedTask, null);
  }
});
