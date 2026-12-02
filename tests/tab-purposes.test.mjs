import test from 'node:test';
import assert from 'node:assert/strict';
import { createDjiTabPurposes } from '../extension/src/tab-purposes.js';
import { PLAN_URL } from '../extension/src/flight-plan.js';

const eventKey = 'flight-12345678-1234-1234-1234-123456789abc';
const tab = (id, route) => ({ id, url: PLAN_URL.replace('#/plan', route) });
test('maps each managed ID using its ownership and current route, including old media IDs and redirected tabs', async () => {
  const records = { [eventKey]: 1, 'flight-task-sync-tab': 2, 'flight-monitor-tab': 7, weatherTabId: 3,
    'flight-report-tab:private-task': 4, 'flight-report-tab:another-task': { tabId: 5, lastUsedAt: 100 },
    bridgeSession: 'private-session', 'flight-review-12345678-1234-1234-1234-123456789abc': { tabId: 9 },
  };
  let reads = 0, changed;
  const purposes = createDjiTabPurposes({
    onChanged: { addListener: listener => { changed = listener; } },
    local: { getKeys: async () => Object.keys(records), get: async keys => {
      assert.ok(!keys.includes('bridgeSession'));
      reads++;
      return Object.fromEntries(keys.map(key => [key, records[key]]));
    } },
  });
  const tabs = [tab(1, '#/plan/create-plan'), tab(2, '#/plan'), tab(3, '#/login?next=private'), tab(4, '#/media'),
    tab(5, '#/media'), tab(6, '#/plan'), tab(7, '#/plan'), tab(8, '#/login'), tab(9, '#/media'),
    { id: 10, url: 'https://aai.airins.cn/sniff' }];
  const roles = await purposes(tabs);
  assert.deepEqual([...roles.values()], ['巡查计划作业（计划草稿页）', '任务同步与状态核查', '机场天气采集（当前为登录页）',
    '报告媒体采集', '报告媒体采集', '用途未确认（计划列表页）', '旧版任务状态核查', '用途未确认（当前为登录页）', '用途未确认（媒体库页）']);
  changed({ 'flight-monitor-tab': { newValue: 2 }, 'flight-report-tab:private-task': {} }, 'local');
  const updated = await purposes(tabs);
  assert.equal(updated.get(2), '任务同步与状态核查');
  assert.equal(updated.get(4), '用途未确认（媒体库页）');
  assert.equal(updated.get(7), '用途未确认（计划列表页）');
  changed({ 'flight-monitor-tab': { newValue: 1 } }, 'local');
  assert.equal((await purposes(tabs)).get(1), '巡查计划作业（计划草稿页）');
  assert.equal((await purposes([{ id: 2, url: 'https://fh.dji.com/organization/other/project/other#/plan' }])).get(2), '用途未确认（计划列表页）');
  assert.equal(reads, 1);
});

test('the workspace purpose follows its new activity and takes precedence over historical owners', async () => {
  const initial = { 'dji-workspace': { tabId: 2, role: 'tasks' }, [eventKey]: 2, weatherTabId: 2 };
  let change;
  const purposes = createDjiTabPurposes({
    onChanged: { addListener: fn => { change = fn; } }, local: { get: async () => initial },
  });
  assert.equal((await purposes([tab(2, '#/plan')])).get(2), '司空共享工作页 · 任务同步');
  change({ 'dji-workspace': { newValue: { tabId: 2, role: 'media' } } }, 'local');
  assert.equal((await purposes([tab(2, '#/media?pid=2')])).get(2), '司空共享工作页 · 报告媒体采集');
  assert.equal((await purposes([tab(2, '#/plan/create-plan')])).get(2), '司空共享工作页 · 等待人工处理（计划草稿页）');
  change({ 'dji-workspace': { newValue: { tabId: 2, role: 'flight' } } }, 'local');
  assert.equal((await purposes([tab(2, '#/plan/create-plan')])).get(2), '司空共享工作页 · 巡查计划作业（计划草稿页）');
});
