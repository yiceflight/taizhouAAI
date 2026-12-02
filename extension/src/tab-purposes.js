import { PLAN_URL } from './flight-plan.js';
import { DJI_WORKSPACE, OLD_MONITOR_TAB, PLAN_READ_TAB } from './dji-workspace.js';

const projectPath = new URL(PLAN_URL).pathname;

function owner(key) {
  if (key === DJI_WORKSPACE) return '司空共享工作页';
  if (key === PLAN_READ_TAB) return '任务同步与状态核查';
  if (key === OLD_MONITOR_TAB) return '旧版任务状态核查';
  if (key === 'weatherTabId') return '机场天气采集';
  if (key.startsWith('flight-report-tab:')) return '报告媒体采集';
  if (/^flight-[a-f0-9-]{36}$/.test(key)) return '巡查计划作业';
  return null;
}

// Read only the extension's own ownership records. Chrome can wake the worker
// for many heartbeats; keep tab IDs in memory and apply subsequent changes.
export function createDjiTabPurposes(storage) {
  const owners = new Map();
  const changedDuringLoad = new Set();
  let loading;
  function update(key, value) {
    const role = owner(key);
    if (!role) return;
    const id = Number.isInteger(value) ? value : value?.tabId;
    if (Number.isInteger(id)) owners.set(key, { id, role, use: key === DJI_WORKSPACE ? value.role : null });
    else owners.delete(key);
  }
  let initialized = false;
  storage.onChanged.addListener((changes, area) => {
    if (area !== 'local') return;
    for (const [key, change] of Object.entries(changes)) {
      if (!owner(key)) continue;
      if (!initialized) changedDuringLoad.add(key);
      update(key, change.newValue);
    }
  });
  async function load() {
    const local = storage.local;
    const keys = local.getKeys ? (await local.getKeys()).filter(owner) : null;
    for (const [key, value] of Object.entries(await local.get(keys))) {
      if (!changedDuringLoad.has(key)) update(key, value);
    }
    initialized = true;
    changedDuringLoad.clear();
  }
  return async tabs => {
    if (!tabs.some(tab => tab.url.startsWith('https://fh.dji.com/'))) return new Map();
    if (!loading) loading = load().catch(() => { loading = undefined; });
    await loading;
    const byId = new Map();
    for (const { id, role } of owners.values()) {
      if (!byId.has(id)) byId.set(id, new Set());
      byId.get(id).add(role);
    }
    const result = new Map();
    for (const { id, url } of tabs) {
      if (!url.startsWith('https://fh.dji.com/')) continue;
      const parsed = new URL(url);
      const path = parsed.hash.slice(1).split('?')[0];
      const login = /(^|\/)(login|signin)(\/|$)/i.test(path) || /(^|\/)(login|signin)(\/|$)/i.test(parsed.pathname);
      const roles = byId.get(id) || new Set();
      // The read-tab manager leaves an old key when its page was repurposed.
      // Classify its present route and any matching owner before a stale ID.
      if (!login && parsed.pathname.replace(/\/$/, '') !== projectPath.replace(/\/$/, '')) roles.clear();
      if (!login) {
        if (path !== '/plan') {
          roles.delete('旧版任务状态核查');
          roles.delete('任务同步与状态核查');
        }
        if (path !== '/team') roles.delete('机场天气采集');
        if (!/^\/media(?:\/|$)/.test(path)) roles.delete('报告媒体采集');
        if (path !== '/plan' && path !== '/plan/create-plan') roles.delete('巡查计划作业');
      }
      if (roles.has('任务同步与状态核查')) roles.delete('旧版任务状态核查');
      let label;
      if (roles.has('司空共享工作页')) {
        const purpose = { idle: '空闲', tasks: '任务同步', status: '状态核查', routes: '航线同步', weather: '机场天气采集',
          media: '报告媒体采集', flight: '巡查计划作业', health: '登录状态核查', open: '手动打开', manual: '等待人工处理' };
        label = '司空共享工作页 · ' + (path === '/plan/create-plan' && owners.get(DJI_WORKSPACE)?.use !== 'flight'
          ? '等待人工处理' : purpose[owners.get(DJI_WORKSPACE)?.use] || '用途未确认');
      } else if (roles.size > 1) label = '存在多项托管归属';
      else if (roles.size) label = [...roles][0];
      else label = '用途未确认';
      if (login) label += '（当前为登录页）';
      else if (path === '/plan/create-plan') label += '（计划草稿页）';
      else if (!roles.size && path === '/plan') label += '（计划列表页）';
      else if (!roles.size && /^\/media(?:\/|$)/.test(path)) label += '（媒体库页）';
      else if (!roles.size && path === '/team') label += '（机场页）';
      result.set(id, label);
    }
    return result;
  };
}
