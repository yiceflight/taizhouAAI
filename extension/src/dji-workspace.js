import { PLAN_URL } from './flight-plan.js';
import { reloadForRead } from './page-load.js';
// Pre-workspace releases persisted separate IDs for task synchronization and status.
export const PLAN_READ_TAB = 'flight-task-sync-tab';
export const PLAN_LOADING_TAB = 'flight-plan-loading-tab';
export const OLD_MONITOR_TAB = 'flight-monitor-tab';

export const DJI_WORKSPACE = 'dji-workspace';
const project = PLAN_URL.split('#')[0];
const DRAFT = PLAN_URL + '/create-plan';
const TEAM = project + '#/team';
const mediaRoot = project + '#/media';
const media = url => url === mediaRoot || (typeof url === 'string' && url.startsWith(mediaRoot + '?'));
const login = url => /^https:\/\/fh\.dji\.com\//.test(url || '') && /[/#](login|signin)([/?#]|$)/i.test(url);
const target = tab => tab?.pendingUrl || tab?.url;
const normalPage = url => url === PLAN_URL || url === TEAM || media(url);
const exclusive = role => role === 'flight' || role === 'media';
const flightRecord = /^flight-([a-f0-9-]{36})$/;
const reportPrefix = 'flight-report-tab:';
const oldPages = new Map([[PLAN_READ_TAB, PLAN_URL], [OLD_MONITOR_TAB, PLAN_URL], ['weatherTabId', TEAM]]);
const recordId = value => Number.isInteger(value) ? value : value?.tabId;
const permitted = (role, url) => role === 'open' ? normalPage(url) : role === 'media' ? media(url) : role === 'weather' ? url === TEAM
  : ['tasks', 'status', 'routes', 'health', 'flight'].includes(role) && url === PLAN_URL;
const sameRoute = (url, expected) => url === expected || (media(expected) && media(url));

function occupied(detail) {
  const error = new Error('司空工作页正被占用，' + detail);
  error.code = 'DJI_WORKSPACE_BUSY';
  return error;
}

function legacyPage(all, tabs) {
  const byId = new Map(tabs.map(tab => [tab.id, tab]));
  const entries = Object.entries(all);
  const flights = entries.flatMap(([key, id]) => {
    const event = key.match(flightRecord)?.[1];
    const tab = byId.get(id);
    if (!event || !tab) return [];
    const entry = all['flight-entry-' + event];
    const url = target(tab);
    const cold = (!url || url === 'about:blank') && tab.status === 'loading';
    if (url !== DRAFT && !((url === PLAN_URL || cold) && entry?.tabId === id &&
        ['waiting', 'entered'].includes(entry.phase) && !all['flight-submit-' + event] && !all['flight-review-' + event]?.canceled)) return [];
    return [{ tab, role: 'flight', key: event, url: PLAN_URL }];
  });
  const draft = tabs.filter(tab => target(tab) === DRAFT).sort((a, b) => Number(b.active) - Number(a.active) || a.id - b.id)[0];
  if (draft) {
    const owners = flights.filter(candidate => candidate.tab.id === draft.id && all['flight-entry-' + candidate.key]?.phase !== 'waiting');
    return owners.length === 1 ? { ...owners[0], sawDraft: true } : { tab: draft, role: 'manual', url: DRAFT };
  }
  if (flights.length) return flights[0];
  for (const [key, value] of entries.sort((a, b) => (b[1]?.lastUsedAt || 0) - (a[1]?.lastUsedAt || 0))) {
    const tab = byId.get(recordId(value));
    if (key.startsWith(reportPrefix) && tab && media(target(tab)))
      return { tab, role: 'media', key: key.slice(reportPrefix.length), url: target(tab), lastUsedAt: value?.lastUsedAt };
  }
  for (const [key, url] of oldPages) {
    const tab = byId.get(all[key]);
    if (tab && (target(tab) === url || login(target(tab)) || (tab.status === 'loading' && (!target(tab) || target(tab) === 'about:blank'))))
      return { tab, role: url === TEAM ? 'weather' : 'tasks', url, loading: all[PLAN_LOADING_TAB] === tab.id };
  }
  // Older site-health pages have no saved owner. Query is scoped to the
  // extension's group. Do not acquire a different project or a custom form.
  const spare = tabs.filter(tab => normalPage(target(tab)) || login(target(tab)))
    .sort((a, b) => Number(!!a.active) - Number(!!b.active) || Number(target(b) === PLAN_URL) - Number(target(a) === PLAN_URL) || a.id - b.id)[0];
  return spare ? { tab: spare, role: 'idle', url: normalPage(target(spare)) ? target(spare) : PLAN_URL } : null;
}

// Chrome storage is authoritative after MV3 suspension. Only flight and media
// ownership survive between jobs, ordinary access is serialized by the bridge.
export function createDjiWorkspace(chrome, {
  now = Date.now, pause = ms => new Promise(resolve => setTimeout(resolve, ms)),
  refresh = tab => reloadForRead(chrome, tab, 20000, 'workspace'),
} = {}) {
  const local = chrome.storage.local;
  let queue = Promise.resolve();
  const serial = action => {
    const result = queue.then(action);
    queue = result.catch(() => {});
    return result;
  };
  const save = state => local.set({ [DJI_WORKSPACE]: state });
  const getState = async () => (await local.get(DJI_WORKSPACE))[DJI_WORKSPACE];

  async function adopt(candidate) {
    const { tab, role, key = null, url, lastUsedAt } = candidate;
    const state = { tabId: tab.id, role, key, url, loading: !!(candidate.loading || tab.pendingUrl || tab.status === 'loading'), lastUsedAt: lastUsedAt ?? now() };
    if (candidate.sawDraft) state.sawDraft = true;
    await save(state);
    return { ...state, tab };
  }
  async function manual(tab) {
    return adopt({ tab, role: 'manual', url: DRAFT });
  }
  async function current() {
    const state = await getState();
    if (Number.isInteger(state?.tabId)) {
      const tab = await chrome.tabs.getInGroup(state.tabId);
      if (state.fromUrl && tab && !tab.pendingUrl && (tab.url === state.url || (state.role === 'flight' && tab.url === DRAFT))) {
        delete state.fromUrl;
        delete state.navigationSent;
        await save(state);
      }
      if (tab && state.role === 'manual' && !tab.pendingUrl && tab.status === 'complete' && (normalPage(tab.url) || login(tab.url))) {
        return adopt({ tab, role: 'idle', url: login(tab.url) ? PLAN_URL : tab.url });
      }
      if (tab && target(tab) === DRAFT && state.role !== 'manual') {
        if (state.role !== 'flight') return manual(tab);
        // Entry is persisted before clicking. If it still says "waiting",
        // the operator opened this form independently of the original event.
        const name = 'flight-entry-' + state.key;
        const entry = (await local.get(name))[name];
        if (entry?.phase === 'acquiring' || (entry?.tabId === tab.id && entry.phase === 'waiting')) return manual(tab);
      }
      if (tab || exclusive(state.role)) return { ...state, tab };
      await local.remove(DJI_WORKSPACE);
    }
    const all = await local.get(null);
    const candidate = legacyPage(all, await chrome.tabs.query({}));
    if (!candidate) return null;
    return adopt(candidate);
  }

  function validate(request) {
    if (!permitted(request.role, request.url)) throw new Error('司空工作页用途或泰州项目地址无效');
    if (request.role === 'flight' && !/^[a-f0-9-]{36}$/.test(request.key || '')) throw new Error('巡飞事件编号无效');
    if (request.role === 'media' && !/^[\w:.-]{1,240}$/.test(request.key || '')) throw new Error('报告媒体任务标识无效');
  }
  async function acquire(request) {
    validate(request);
    const { role, active = false, fresh = false, resetUrl = false } = request;
    const key = exclusive(role) ? request.key : null;
    const saved = await current();
    if (exclusive(saved?.role) && (role !== saved.role || key !== saved.key))
      throw occupied(saved.role === 'flight' ? '等待本次巡查计划处理完成' : '等待本次报告媒体读取完成');
    let tab = saved?.tab;
    const sameOwner = exclusive(role) && role === saved?.role && key === saved.key;
    if (!tab && sameOwner) throw new Error('司空原工作页已关闭或移出托管分组，请核查原任务');
    if (!tab) {
      tab = await chrome.tabs.create({ url: request.url, active });
      await save({ tabId: tab.id, role, key, url: request.url, loading: true, lastUsedAt: now() });
      return tab;
    }
    const previous = target(tab);
    const blank = !previous || previous === 'about:blank';
    const waiting = tab.status === 'loading' || tab.pendingUrl || (blank && saved.loading);
    const sameFlight = role === 'flight' && sameOwner;
    if (previous === DRAFT && !sameFlight) throw occupied('请先处理或关闭当前计划草稿');
    const stillAtSource = saved.fromUrl && previous === saved.fromUrl && !tab.pendingUrl;
    if (stillAtSource && saved.navigationSent) {
      if (role === saved.role && key === saved.key && request.url === saved.url) return tab;
      throw occupied('正在切换上一次请求的页面，请稍后重试');
    }
    const resumingNavigation = stillAtSource && !saved.navigationSent;
    if (sameFlight && !resumingNavigation) {
      // Return the original page untouched. The event guard diagnoses foreign
      // drafts, login or user navigation, including pending/discarded documents.
      return tab;
    }
    if (login(previous)) {
      if (role === 'open' || role === 'health') return active ? chrome.tabs.getInGroup(tab.id, true) : tab;
      throw new Error('司空登录已失效，请在现有工作页完成登录后重试');
    }
    // A completed SPA route can differ from the last reader's saved route.
    // Reuse only known project views, never a draft or an exclusive lease.
    const recoverView = !exclusive(saved.role) && saved.role !== 'manual' && !saved.key
      && tab.status === 'complete' && !tab.pendingUrl && normalPage(previous) && normalPage(saved.url);
    const currentAllowed = recoverView || (saved.role === 'manual' || role === 'open') && normalPage(previous)
      || sameRoute(previous, saved.url) || resumingNavigation || (blank && saved.loading);
    if (!currentAllowed) throw occupied('当前工作页与预期不符，请返回原页面、关闭或移出托管分组');
    if (waiting && !sameRoute(saved.url, request.url)) throw occupied('正在加载上一次请求的页面，请稍后重试');

    // Report pagination and the current folder are part of its lease.
    const url = role === 'media' && sameOwner && media(previous) && !resetUrl ? previous : request.url;
    const navigate = !blank && previous !== url;
    const load = !!(saved.loading || navigate || tab.status === 'loading' || tab.pendingUrl || tab.discarded);
    const state = { tabId: tab.id, role, key, url, loading: load, lastUsedAt: now() };
    if (navigate) state.fromUrl = previous;
    if (navigate && fresh) state.refreshAfterNavigation = true;
    else if (saved.refreshAfterNavigation && saved.url === url) state.refreshAfterNavigation = true;
    if (navigate || (active && !tab.active)) {
      // Publish the owner and source route before requesting a change. A
      // suspended worker can finish this exact navigation on the next probe.
      await save(state);
      tab = await chrome.tabs.updateInGroup(tab.id, { ...(navigate ? { url } : {}), ...(active ? { active: true } : {}) },
        candidate => target(candidate) === previous && (!recoverView || (!candidate.pendingUrl && candidate.status === 'complete')));
      if (!tab) throw occupied('工作页已移动或切换，请重新核查');
      if (navigate) state.navigationSent = true;
    }
    if (!navigate && !blank && !tab.pendingUrl && (tab.discarded || (fresh && !load && tab.status === 'complete'))) {
      state.loading = true;
      await save(state);
      try {
        await refresh(tab);
      } catch (error) {
        // The command can fail before Chrome starts the navigation. An
        // actual pending/loading tab is also detected independently on retry.
        await save({ ...state, loading: false });
        throw error;
      }
    }
    await save(state);
    return tab;
  }

  async function waitReady(tabId, url, { timeoutMs = 20000 } = {}) {
    const initial = await getState();
    if (initial?.tabId !== tabId || !sameRoute(url, initial.url)) throw occupied('原工作页已切换');
    const deadline = now() + timeoutMs;
    do {
      const tab = await chrome.tabs.getInGroup(tabId);
      if (!tab) throw new Error('司空工作页已关闭或移出托管分组，请刷新任务');
      const actual = target(tab);
      if (login(actual)) throw new Error('司空登录已失效，请在现有工作页完成登录后重试');
      if (actual && actual !== 'about:blank' && actual !== initial.fromUrl && actual !== url) throw occupied('工作页已切换，请重新核查');
      if (tab.status === 'complete' && !tab.discarded && !tab.pendingUrl && tab.url === url) {
        const ready = await serial(async () => {
          const state = await getState();
          if (state?.tabId !== tabId || state.role !== initial.role || state.key !== initial.key || state.url !== initial.url)
            throw occupied('原工作页的用途已切换');
          if (state.refreshAfterNavigation) {
            delete state.refreshAfterNavigation;
            delete state.fromUrl;
            delete state.navigationSent;
            await save({ ...state, loading: true });
            try { await refresh(tab); }
            catch (error) { await save({ ...state, loading: false }); throw error; }
            return false;
          }
          if (state.loading) {
            delete state.fromUrl;
            delete state.navigationSent;
            await save({ ...state, loading: false });
          }
          if (tab.autoDiscardable) await chrome.tabs.updateInGroup(tabId, { autoDiscardable: false }, item => target(item) === tab.url);
          return true;
        });
        if (ready) return tab;
      }
      await pause(200);
    } while (now() < deadline);
    throw new Error('司空工作页加载超时，请检查网络后重试');
  }

  async function release(role, key, { expiredDraft = false, reconcile = false } = {}) {
    const state = await current();
    if (!state || state.role !== role || state.key !== key || !exclusive(role)) return false;
    const tab = state.tab;
    const leftDraft = (expiredDraft || reconcile) && role === 'flight' && tab?.status === 'complete' && normalPage(tab.url);
    if (tab && (tab.pendingUrl || (role === 'flight' ? tab.url !== PLAN_URL && !leftDraft : !normalPage(tab.url)))) return false;
    if (role === 'flight') {
      await local.remove(['flight-' + key, 'flight-seen-' + key]);
    } else await local.remove(reportPrefix + key);
    if (!tab) await local.remove(DJI_WORKSPACE);
    else {
      // A previous release could leave several *original* event drafts open.
      // Hand the slot to the next such event, never open a replacement draft.
      const all = await local.get(null);
      const otherFlights = new Set(Object.entries(all).filter(([name, id]) => flightRecord.test(name) && id !== tab.id).map(([, id]) => id));
      const next = otherFlights.size ? legacyPage(all, (await chrome.tabs.query({})).filter(t => otherFlights.has(t.id))) : null;
      if (next?.role === 'flight') {
        await adopt(next);
        await chrome.tabs.removeInGroup(tab.id, current => !current.active && !current.pendingUrl && current.url === tab.url).catch(() => false);
      } else await save({ tabId: tab.id, role: 'idle', key: null, url: tab.url, loading: tab.status !== 'complete', lastUsedAt: now() });
    }
    return true;
  }
  // The caller has checked the document token and identified another draft.
  // Access to the operator's page is retained only for read-only diagnostics.
  async function protectManual(role, key, tabId) {
    const state = await getState();
    if (state?.role !== role || state.key !== key || state.tabId !== tabId) return false;
    const tab = await chrome.tabs.getInGroup(tabId);
    if (!tab || tab.pendingUrl || tab.url !== DRAFT) return false;
    await manual(tab);
    return true;
  }
  return { acquire: request => serial(() => acquire(request)), inspect: () => serial(current), waitReady,
    release: (role, key, options) => serial(() => release(role, key, options)),
    protectManual: (role, key, tabId) => serial(() => protectManual(role, key, tabId)),
    retireLegacy: (tabId, accept) => serial(async () => {
      if ((await getState())?.tabId === tabId) return false;
      return chrome.tabs.removeInGroup(tabId, accept);
    }) };
}
