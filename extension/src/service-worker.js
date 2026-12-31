import { reloadForRead } from './page-load.js';
import { createDjiTabPurposes } from './tab-purposes.js';
import { createManagedChrome } from './managed-tabs.js';
const chrome = createManagedChrome(globalThis.chrome);
import { readOnlyJob, createReadScheduler } from './read-scheduler.js';
import { collectDjiWeather, openDjiWeather, WEATHER_READ_TIMEOUT_MS, WEATHER_URL } from './dji-weather.js';
import { mayRefreshBusinessPage, checkSiteHealth, captureHealth, openAirinsForHealth, openDjiForHealth, prioritizeHealthJobs } from './site-health.js';
import { readDjiTasks, reconcileFlightStatus } from './dji-tasks.js';
import { createDjiWorkspace } from './dji-workspace.js';
import { readDjiRoutes } from './dji-routes.js';
import { airinsReport, djiReport } from './flight-report.js';
import { captureAirinsChart } from './airins-chart.js';
import { airinsHistoryRouteMatches, captureAirinsMap, sendAirinsMap } from './airins-map.js';
import { djiPhotoPresentation, captureDjiPresentation } from './dji-photo-presentation.js';
import { SITE_PATTERNS, allowedUrl, evaluationValue, pageSnapshot } from "./bridge-core.js";
import { queryJiangsuHourly, normalizeHourly, prepareJiangsuForHealth, findJiangsuApi, enterJiangsuAnalysis } from "./jiangsu.js";
import { PLAN_URL, PLAN_RECIPE, validatePlanJob, validateSubmitJob, findPlanEntry, findPlanForm, planDraftGuard, eventFlightTab, retirePlanDraft, draftDisposition, matchesLegacyDraft, openPlanForm, fillFlightPlan, readFlightStatus, readFlightSubmissionIssue, stepError } from "./flight-plan.js";
import { ENDPOINT } from "./bridge-config.js";
import { REALTIME_URL, selectAirinsPm25 } from './airins-realtime.js';
import { createDebuggerSession } from './debugger-session.js';
import { evaluateBackgroundRead, withReadFocus } from './background-read.js';
import { createTabJanitor, SWEEP_ALARM, SWEEP_MINUTES } from './tab-janitor.js';
const djiWorkspace = createDjiWorkspace(chrome);
const djiTabPurposes = createDjiTabPurposes(chrome.storage);
const sessionReady = (async () => {
  const saved = await chrome.storage.local.get("bridgeSession");
  if (saved.bridgeSession) return saved.bridgeSession;
  const session = crypto.randomUUID();
  await chrome.storage.local.set({ bridgeSession: session });
  return session;
})();
let polling = false;
let rerunRequested = false;
let keepingAlive = false;
let keepAliveSupported = false;
let workspaceSchedulingSupported = false;
let capturing = false;
let activeReportCaptures = 0;
// Pages that live only for one job and are closed by that job.
const transientTabs = new Set();
let lastClientContact = 0;
const tabJanitor = createTabJanitor(chrome, {
  workspace: djiWorkspace,
  busy: () => capturing || readScheduler.active(),
  connected: () => Date.now() - lastClientContact < 90000,
  transient: () => [...transientTabs],
  exists: id => globalThis.chrome.tabs.get(id).then(() => true, () => false),
});
const readScheduler = createReadScheduler(executeJob, () => void heartbeat());
async function taskTabFor(role = 'tasks') {
  const tab = await djiWorkspace.acquire({ role, url: PLAN_URL, fresh: true });
  return djiWorkspace.waitReady(tab.id, PLAN_URL);
}
const REPORT_MEDIA_ROOT = PLAN_URL.replace('#/plan', '#/media?page=1&size=50');
const reportKey = job => typeof job?.mediaKey === 'string' && /^[\w:.-]{1,240}$/.test(job.mediaKey) ? job.mediaKey : null;
async function waitTab(tabId, timeout = 20000) {
  const deadline = Date.now() + timeout;
  let tab = await chrome.tabs.get(tabId).catch(() => null);
  while (tab && tab.status !== 'complete' && Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 200));
    tab = await chrome.tabs.get(tabId).catch(() => null);
  }
  if (!tab || tab.status !== 'complete') throw new Error('司空媒体页加载超时，请检查 Chrome');
  return tab;
}
async function reportTabFor(job) {
  const key = reportKey(job);
  if (!key) throw new Error('巡飞报告媒体任务缺少有效任务标识');
  if (job.type === 'flight-dji-image') {
    const state = await djiWorkspace.inspect();
    const tab = state?.tab;
    if (state?.role !== 'media' || state.key !== key || !tab || tab.pendingUrl ||
        tab.status !== 'complete' || !tab.url.startsWith(REPORT_MEDIA_ROOT.split('#')[0] + '#/media')) {
      throw new Error('报告媒体目录已变化，请重新匹配本次航次');
    }
    return { key, tab };
  }
  const tab = await djiWorkspace.acquire({ role: 'media', key, url: REPORT_MEDIA_ROOT, resetUrl: true, fresh: true });
  return { key, tab: await djiWorkspace.waitReady(tab.id, REPORT_MEDIA_ROOT) };
}
const debuggerSession = createDebuggerSession(chrome.debugger, allowedUrl);

async function post(path, body, timeoutMs = 8000) {
  const response = await fetch(`${ENDPOINT}/${path}`, {
    method: "POST", headers: { "Content-Type": "application/json", "X-Taizhou-Bridge": "1" },
    body: JSON.stringify({ session: await sessionReady, ...body }), signal: AbortSignal.timeout(timeoutMs),
  });
  if (!response.ok) throw new Error(`客户端连接失败 (${response.status})`);
  return response.json();
}
async function enterJiangsuBusiness(tabId) {
  const tab = await chrome.tabs.get(tabId);
  if (new URL(tab.url).origin !== 'http://61.155.4.60:18080') throw new Error('江苏大气站入口来源不匹配');
  const attached = await debuggerSession.acquire(tabId);
  try {
    const response = await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
      expression: `(${enterJiangsuAnalysis.toString()})()`, returnByValue: true,
    });
    if (evaluationValue(response)?.opened !== true) throw new Error('未能进入综合分析，请手动进入后重新验证');
  } finally { await debuggerSession.release(tabId, attached); }
}
async function closeCachedReportTab(job) {
  const key = reportKey(job);
  if (!key) throw new Error('巡飞报告媒体任务缺少有效任务标识');
  return { released: await djiWorkspace.release('media', key) };
}

async function capture(tabId, job) {
  if (job?.djiWorkspace && job.type === 'site-health') {
    return openDjiForHealth(chrome, djiWorkspace, captureOnce, { progress: job.healthProgress, deadline: job.expiresAt });
  }
  if (job?.djiWorkspace && job.type === 'capture') {
    const state = await djiWorkspace.inspect();
    if (!state?.tab || state.tab.id !== tabId) throw new Error('请选择当前司空工作页后再采集');
    if (state.role === 'flight' || state.role === 'media') throw new Error('司空工作页正被占用，请稍后采集');
  }
  if (job?.type === 'flight-dji-list' && job.closeOnly === true) return closeCachedReportTab(job);
  if (job?.type === 'site-health') return captureHealth(chrome, captureOnce, tabId, {progress:job.healthProgress, deadline:job.expiresAt, refreshFirst: job.refreshPage !== false, reloadPage: tab => reloadForRead(chrome, tab), canReload: () => !capturing});
  return captureOnce(tabId, job);
}
async function captureOnce(tabId, job) {
  const parallelReport = reportJob(job);
  const independentRead = readOnlyJob(job);
  if (!parallelReport && !independentRead && capturing) throw new Error("另一个采集正在执行，请稍后重试");
  if (!parallelReport && !independentRead) capturing = true;
  if (parallelReport) activeReportCaptures += 1;
  let targetTabId = tabId;
  const mediaKey = parallelReport ? reportKey(job) : null;
  const inWorkspace = parallelReport || job?.djiWorkspace || job?.type === 'dji-weather';
  const readTarget = async () => {
    const tab = inWorkspace ? await chrome.tabs.getInGroup(targetTabId) : await chrome.tabs.get(targetTabId);
    if (!tab) throw new Error('工作页已关闭或移出托管分组，请重新读取');
    return tab;
  };
  let retainMedia = false;
  let previousTab = null;
  let attached = false;
  let airChartTab = null;
  let photoObjectId;
  const callPhoto = async (fn, args = []) => evaluationValue(await chrome.debugger.sendCommand(
    {tabId: targetTabId}, 'Runtime.callFunctionOn', {objectId: photoObjectId, functionDeclaration: fn.toString(),
      arguments: args.map(value => ({value})), awaitPromise: true, returnByValue: true},
  ));
  try {
    if (job?.type === 'flight-airins' && job.captureChart) {
      if (!Number.isSafeInteger(job.missionId) || job.missionId <= 0) throw new Error('可飞任务编号无效');
      airChartTab = await chrome.tabs.create({url: `https://aai.airins.cn/sniff/HistoryCloud?missionId=${job.missionId}`, active:false});
      transientTabs.add(airChartTab.id);
      targetTabId = airChartTab.id;
      await waitTab(targetTabId);
      [previousTab] = await chrome.tabs.query({active:true,windowId:airChartTab.windowId}).catch(() => []);
    }
    if (parallelReport) {
      const owned = await reportTabFor(job);
      targetTabId = owned.tab.id;
    }
    const tab = await readTarget();
    if (!allowedUrl(tab.url)) throw new Error("仅支持三个已授权业务网站");
    if (tab.status !== "complete") throw new Error("页面尚未加载完成");
    if (job?.type === 'capture' && !inWorkspace && await mayRefreshBusinessPage(chrome, tab)) {
      await reloadForRead(chrome, tab);
      await new Promise(resolve => setTimeout(resolve, 1500));
      const current = await readTarget();
      if (current.url !== tab.url || current.pendingUrl || current.status !== 'complete') throw new Error('读取期间页面已切换，请重试');
    }
    if (job?.type === 'jiangsu-hourly' && job.refreshPage !== false) {
      if (new URL(tab.url).origin !== 'http://61.155.4.60:18080' || /[/#](login|signin)([/?#]|$)/i.test(tab.url)) throw new Error('江苏大气站页面已切换，请重新验证');
      await reloadForRead(chrome, tab);
    }
    attached = await debuggerSession.acquire(targetTabId);
    const flight = job?.type?.startsWith('flight-');
    const photoJob = job?.type === 'flight-dji-image';
    const expression = job?.type === "dji-weather" ? `(${collectDjiWeather.toString()})()` : flight ? `(${(job.type.startsWith('flight-dji') ? djiReport : airinsReport).toString()})(${JSON.stringify(job)}, ${djiPhotoPresentation.toString()})` : null;
    const readPage = () => evaluateBackgroundRead(chrome.debugger, targetTabId, {
      expression: (job?.type === "site-health" ? `Promise.race([(${checkSiteHealth.toString()})((${findJiangsuApi.toString()})), new Promise(resolve => setTimeout(() => resolve({url:location.href,state:"error",message:"验证超时，请检查网络后重试"}), 15000))])` : expression) || (job?.type === "jiangsu-hourly" ? `Promise.race([(${queryJiangsuHourly.toString()})(${JSON.stringify(job.startTime)}, ${JSON.stringify(job.endTime)}, (${findJiangsuApi.toString()})), new Promise((_, reject) => setTimeout(() => reject(new Error("江苏大气站查询超时")), 35000))])` : `(${pageSnapshot.toString()})()`), awaitPromise: true, returnByValue: !photoJob,
    }, job?.type === 'dji-weather' ? WEATHER_READ_TIMEOUT_MS : job?.type === 'site-health' ? 20000 : 80000);
    const data = photoJob ? await withReadFocus(chrome.debugger, targetTabId, async bounded => {
      const start = Date.now();
      const response = await readPage();
      photoObjectId = response.result?.objectId;
      const photo = photoObjectId && !response.exceptionDetails
        ? await bounded(() => callPhoto(function () { const {blob, ...metadata} = this; return metadata; }), 5000)
        : evaluationValue(response);
      if (!photo.capturePlan) throw new Error('未核对照片标注，未保存不完整图片');
      if (!allowedUrl(photo.url) || (await readTarget()).url !== photo.url || new URL(photo.url).origin !== new URL(tab.url).origin) {
        throw new Error('照片合成前页面发生跳转，请重试');
      }
      job.photoSteps.push({stage: 'read', attempt: 1, ms: Date.now() - start, status: 'ok'});
      photo.presentation = await captureDjiPresentation(chrome.debugger, targetTabId,
        {name: job.name, expiresAt: job.expiresAt, trace: job.photoSteps}, photo.capturePlan, djiPhotoPresentation);
      delete photo.capturePlan;
      return photo;
    }) : evaluationValue(await readPage());
    const current = await readTarget();
    // The owned HistoryCloud tab drops its mission query once the route mounts.
    const samePage = airChartTab
      ? [tab.url, data.url, current.url].every(url => airinsHistoryRouteMatches(url, job.missionId))
      : current.url === data.url;
    if (!allowedUrl(data.url) || !samePage || new URL(data.url).origin !== new URL(tab.url).origin) throw new Error("采集期间页面发生跳转，请重试");
    if (["site-health", "dji-weather"].includes(job?.type)) return data;
    if (flight) {
      if (airChartTab) {
        const tabsCall = promise => Promise.race([promise, new Promise(resolve => setTimeout(() => resolve(null), 2500))]).catch(() => null);
        try {
          // A hidden Chrome tab does not paint the expanded chart. Activate
          // only the page this job created, then restore the operator's tab.
          if (!previousTab || previousTab.id !== targetTabId) await tabsCall(chrome.tabs.update(targetTabId, {active:true}));
          // Expanding the curve closes the mission detail cards used to select the map layer.
          const map = await captureAirinsMap(chrome.debugger, targetTabId, data.missionId, data.points);
          data.chart = await captureAirinsChart(chrome.debugger, targetTabId, data, {allowMissingCanvas: job.allowMissingCanvas === true});
          data.chart.map = job.chunkMapOriginal
            ? await sendAirinsMap(map, (offset, chunk) => post('image-chunk', { id: job.id, offset, chunk }))
            : { ...map, dataUrl: map.originalDataUrl }; // Older clients require both fields.
        } finally {
          if (previousTab && previousTab.id !== targetTabId) await tabsCall(chrome.tabs.update(previousTab.id, {active:true}));
        }
        if (!airinsHistoryRouteMatches((await readTarget()).url, job.missionId)) throw new Error('可飞截图期间页面发生跳转');
      }
      if (photoJob) {
        // Whole base64 triples let the client concatenate chunks without re-encoding.
        const started = Date.now();
        const chunkSize = 3 * 1024 * 1024;
        for (let offset = 0; offset < data.byteLength; offset += chunkSize) {
          const chunk = await callPhoto(function (start, size) {
            return new Promise((resolve, reject) => {
              const reader = new FileReader();
              reader.onload = () => resolve(reader.result.split(',')[1]);
              reader.onerror = () => reject(new Error('读取司空照片分块失败'));
              reader.readAsDataURL(this.blob.slice(start, start + size));
            });
          }, [offset, chunkSize]);
          await post('photo-chunk', {id: job.id, offset: offset / 3 * 4, chunk});
        }
        if ((await readTarget()).url !== data.url) throw new Error('照片合成期间页面发生跳转，请重试');
        job.photoSteps.push({stage: 'transfer', attempt: 1, ms: Date.now() - started, status: 'ok'});
      }
      if (new TextEncoder().encode(JSON.stringify(data)).length > 66000000) throw new Error('巡飞资料超过单次传输限制');
      retainMedia = job.type === 'flight-dji-list' ? Array.isArray(data.files) && data.files.length > 0 : !job.closeAfter;
      return data;
    }
    if (job?.type === "jiangsu-hourly") return normalizeHourly(data);
    if (!data.text && data.tables.length === 0) throw new Error("页面没有可采集的正文或表格；请登录并打开具体业务页面");
    return data;
  } finally {
    if (photoObjectId) await chrome.debugger.sendCommand({tabId: targetTabId}, 'Runtime.releaseObject', {objectId: photoObjectId}).catch(() => {});
    try {
      await debuggerSession.release(targetTabId, attached);
    } finally {
      if (airChartTab) {
        await chrome.tabs.remove(airChartTab.id).catch(() => {});
        transientTabs.delete(airChartTab.id);
      }
      if (!parallelReport && !independentRead) capturing = false;
      if (parallelReport) activeReportCaptures = Math.max(0, activeReportCaptures - 1);
      if (mediaKey && !retainMedia) await djiWorkspace.release('media', mediaKey);
    }
  }
}
async function prepareFlight(job) {
  validatePlanJob(job);
  if (capturing) throw new Error("另一个任务正在执行，请稍后重试");
  capturing = true;
  let tabId;
  let attached = false;
  let reviewStarted = false;
  let prepared = false;
  const key = `flight-${job.eventId}`;
  const entryKey = `flight-entry-${job.eventId}`;
  const reviewKey = `flight-review-${job.eventId}`;
  const claim = `flight-submit-${job.eventId}`;
  let entry;
  const receipt = { eventId: job.eventId, name: job.name, submitted: false };
  const waiting = { ...receipt, status: 'waiting_for_entry', waitingForEntry: true };
  const review = async (detail, foreign = false) => {
    await chrome.storage.local.set({ [entryKey]: { tabId, phase: 'review', detail,
      legacy: entry?.legacy === true || (!entry && Number.isInteger(tabId)) } });
    if (foreign) await djiWorkspace.protectManual('flight', job.eventId, tabId);
    else await djiWorkspace.release('flight', job.eventId).catch(() => false);
    return { ...receipt, status: 'review_required', detail };
  };
  const checkJob = saved => {
    if (saved[claim]) throw new Error('此任务已经尝试提交，请到司空核查，禁止重复填写');
    if (saved[entryKey]?.phase === 'released') throw new Error('原任务已结束，已停止填写');
    if (saved[reviewKey]?.canceled) throw new Error('用户已取消本次作业');
    if (Number.isFinite(job.expiresAt) && Date.now() >= job.expiresAt - 2000) throw new Error('司空预填请求已过期，已停止填写');
  };
  try {
    const saved = await chrome.storage.local.get([key, entryKey, reviewKey, claim]);
    entry = saved[entryKey];
    tabId = saved[key];
    if (entry?.phase === 'released') return { ...receipt, status: 'review_required', detail: entry.detail };
    checkJob(saved);
    if (entry?.phase === 'review') return { ...receipt, status: 'review_required', detail: entry.detail };
    // Only this durable phase proves a failed acquisition preceded any entry
    // click. A lost record on a resumed job still requires manual review.
    const acquiring = entry?.phase === 'acquiring';
    if (acquiring && (tabId != null || saved[reviewKey])) return await review('原事件工作页记录不一致，请核查原计划');
    let original = await eventFlightTab(djiWorkspace, job.eventId, tabId);
    if (!original && !entry && job.legacyEntryUnopened && Number.isInteger(tabId)) {
      const lease = await djiWorkspace.inspect();
      if (lease?.tab?.id === tabId && lease.tab.url === PLAN_URL && !['flight', 'media'].includes(lease.role)) original = lease.tab;
    }
    if (entry && !acquiring && (!original || entry.tabId !== tabId)) return await review('原事件页面已关闭或移出托管分组');
    if (!entry && (Number.isInteger(tabId) || job.resumingPreparation) && !job.legacyEntryUnopened)
      return await review('无法确认原事件是否已打开草稿');
    if (Number.isInteger(tabId) && !original) return await review('原事件页面已关闭或移出托管分组');
    if (!entry && tabId == null && !saved[reviewKey]) {
      await chrome.storage.local.set({ [entryKey]: { phase: 'acquiring' } });
    }
    const tab = await djiWorkspace.acquire({ role: 'flight', key: job.eventId, url: PLAN_URL, active: true });
    if (original && tab.id !== original.id) return await review('原事件页面已变化');
    tabId = tab.id;
    if (!entry || acquiring) {
      entry = { tabId, phase: 'waiting' };
      await chrome.storage.local.set({ [key]: tabId, [entryKey]: entry });
    }
    const target = tab.pendingUrl || tab.url;
    const draftUrl = PLAN_URL + '/create-plan';
    const allowed = [PLAN_URL, draftUrl];
    if (target && target !== 'about:blank' && !allowed.includes(target)) {
      const transition = await djiWorkspace.inspect();
      if (entry.phase === 'waiting' && transition?.role === 'flight' && transition.key === job.eventId &&
          transition.loading && transition.fromUrl === target) return waiting;
      return await review('原计划页面已跳转，请确认司空登录和项目');
    }
    if (entry.phase === 'waiting' && target === draftUrl) return await review('原事件尚未点击新建，页面已打开其他草稿', true);
    if (tab.discarded && entry.phase === 'entered') return await review('原草稿页面已被浏览器回收');
    if (tab.discarded && allowed.includes(target)) await chrome.tabs.getInGroup(tabId, true);
    if (tab.discarded || tab.status !== 'complete' || tab.pendingUrl || !allowed.includes(tab.url)) {
      return entry.phase === 'waiting' ? waiting : { ...receipt, status: 'waiting_for_form', detail: '等待原计划草稿加载' };
    }
    const mayEnter = entry.phase === 'waiting';
    if (mayEnter) await djiWorkspace.waitReady(tabId, PLAN_URL);
    attached = await debuggerSession.acquire(tabId);
    if (mayEnter) {
      const probe = await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
        expression: `Boolean((${findPlanEntry.toString()})(${JSON.stringify(PLAN_URL)}))`, returnByValue: true,
      });
      if (evaluationValue(probe) !== true) return waiting;
    }
    checkJob(await chrome.storage.local.get([entryKey, reviewKey, claim]));
    if (!await eventFlightTab(djiWorkspace, job.eventId, tabId) || !await chrome.tabs.getInGroup(tabId, mayEnter)) return await review('原事件页面已移出托管分组');
    const expiresAt = Number.isFinite(job.expiresAt) ? job.expiresAt - 2000 : null;
    // A lost CDP receipt or worker restart cannot grant another entry click.
    if (mayEnter) {
      entry = { tabId, phase: 'entered' };
      await chrome.storage.local.set({ [entryKey]: entry });
    }
    const form = await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
      expression: `(${openPlanForm.toString()})(${JSON.stringify(PLAN_URL)}, ${JSON.stringify(job.name)}, ${JSON.stringify(expiresAt)}, (${findPlanEntry.toString()}), (${findPlanForm.toString()}), ${JSON.stringify(job.eventId)}, ${mayEnter}, (${planDraftGuard.toString()}))`,
      awaitPromise: true, returnByValue: true,
    });
    const opened = evaluationValue(form);
    if (opened === false && mayEnter) {
      entry = { tabId, phase: 'waiting' };
      await chrome.storage.local.set({ [entryKey]: entry });
      return waiting;
    }
    if (opened !== true) return await review('未能核对新建入口的点击回执');
    checkJob(await chrome.storage.local.get([entryKey, reviewKey, claim]));
    if (!await eventFlightTab(djiWorkspace, job.eventId, tabId) || !await chrome.tabs.getInGroup(tabId, true)) return await review('原事件页面已移出托管分组');
    if (!entry.sawForm) {
      entry = { ...entry, sawForm: true };
      await chrome.storage.local.set({ [entryKey]: entry });
    }
    const fields = [
      ['计划名称', job.name], ['任务类型', '普通任务', '普通任务'],
      ['执行航线', `${job.route} / 平台副本`],
      ['设备', `${PLAN_RECIPE.device} · ${PLAN_RECIPE.dock} · ${PLAN_RECIPE.aircraft}`, '选择设备'],
      ['任务精度', PLAN_RECIPE.precision, PLAN_RECIPE.precision],
      ['任务策略', PLAN_RECIPE.strategy, PLAN_RECIPE.strategy],
      ['多模态识别', '关闭'], ['自动断点续飞', '关闭'], ['智能规划最佳返航路线', '关闭'],
      ['最低返航高度（相对机场）', `${PLAN_RECIPE.returnHeight} 米`],
      ['航线飞行中失联', PLAN_RECIPE.lostLink, PLAN_RECIPE.lostLink],
      ['完成动作', PLAN_RECIPE.completion], ['媒体存储位置', PLAN_RECIPE.media],
    ].map(([label, value, check]) => ({ label, value, check: check || label }));
    if (job.autoSubmit) {
      await chrome.storage.local.set({ [reviewKey]: { tabId, startedAt: null, canceled: false } });
      reviewStarted = true;
      // The overlay is informational. Existing plan tabs can still contain an
      // older content script after a Chrome extension update; that must never
      // turn an automatic flight into a manual intervention.
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.start', eventId: job.eventId, name: job.name, autoSubmit: true, fields }).catch(() => {});
    }
    const response = await chrome.debugger.sendCommand({ tabId }, "Runtime.evaluate", {
      expression: `(${fillFlightPlan.toString()})(${JSON.stringify({...PLAN_RECIPE, route: job.route, routeId: job.routeId, folderPath: job.folderPath})}, ${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)}, false, undefined, {findPlanForm:(${findPlanForm.toString()}),getGuard:(${planDraftGuard.toString()}),eventId:${JSON.stringify(job.eventId)},expiresAt:${JSON.stringify(expiresAt)}})`,
      awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    checkJob(await chrome.storage.local.get([entryKey, reviewKey, claim]));
    const current = await eventFlightTab(djiWorkspace, job.eventId, tabId);
    if (result.status !== "ready" || result.submitted !== false || result.name !== job.name || current?.url !== result.url) throw new Error("司空填写回执不匹配，请检查页面");
    if (job.autoSubmit) {
      const review = (await chrome.storage.local.get([reviewKey]))[reviewKey];
      if (review?.canceled) throw new Error('用户已取消本次作业');
      if (!fields.every(field => result.verified?.includes(field.check))) throw new Error('司空核对面板字段未全部通过');
      await chrome.storage.local.set({ [reviewKey]: { ...review, startedAt: Date.now() } });
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.verified', eventId: job.eventId, verified: result.verified }).catch(() => {});
    }
    prepared = true;
    return { ...result, eventId: job.eventId };
  } catch (error) {
    const detail = String(error?.message || error);
    if (entry?.phase !== 'entered' || /禁止重复填写|用户已取消本次作业|原任务已结束/.test(detail)) throw error;
    if (/超时|请求已过期|尚未就绪|尚未加载|暂不可用|Debugger is not attached|Another debugger/i.test(detail))
      return { ...receipt, status: 'waiting_for_form', detail };
    let foreign = false;
    if (attached && ['原计划草稿归属已变化', '页面存在其他计划草稿，未覆盖'].includes(detail)) {
      const result = await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
        expression: `(${draftDisposition.toString()})(${JSON.stringify(PLAN_URL)},${JSON.stringify(job.eventId)},${JSON.stringify(job.name)})`,
        returnByValue: true,
      }).catch(() => null);
      foreign = result?.result?.value === 'foreign';
    }
    return await review(detail, foreign);
  } finally {
    if (!prepared && tabId && reviewStarted && await chrome.tabs.getInGroup(tabId).catch(() => null))
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.close', eventId: job.eventId }).catch(() => {});
    await debuggerSession.release(tabId, attached);
    capturing = false;
  }
}
async function submitFlight(job) {
  validateSubmitJob(job);
  const stopped = detail => ({ status: 'not_clicked', submitted: false, eventId: job.eventId, name: job.name, detail });
  const expired = () => Date.now() >= job.expiresAt;
  const timeout = '起飞提交期限已过，未点击确定，请核查原计划。';
  if (capturing) return stopped('另一个任务正在执行，未点击确定，请核查原计划。');
  capturing = true;
  let tabId;
  let attached = false;
  try {
    const key = `flight-${job.eventId}`;
    const claim = `flight-submit-${job.eventId}`;
    const entryKey = `flight-entry-${job.eventId}`;
    const reviewKey = `flight-review-${job.eventId}`;
    const saved = await chrome.storage.local.get([key, claim, entryKey, reviewKey]);
    if (saved[claim]) throw new Error('此任务已经尝试提交，请到司空核查，禁止重复提交');
    if (expired()) return stopped(timeout);
    const review = saved[reviewKey];
    if (review?.canceled) throw new Error('用户已取消本次作业');
    const tab = await eventFlightTab(djiWorkspace, job.eventId, saved[key]);
    if (!tab || tab.pendingUrl || tab.url !== `${PLAN_URL}/create-plan` || saved[entryKey]?.phase !== 'entered'
        || saved[entryKey].tabId !== tab.id) return stopped('原计划草稿不可用，请核查原任务');
    tabId = tab.id;
    if (review?.startedAt) {
      const remaining = Math.max(0, 30000 - (Date.now() - review.startedAt));
      if (remaining) await new Promise(resolve => setTimeout(resolve, remaining));
      const afterWait = (await chrome.storage.local.get([reviewKey]))[reviewKey];
      if (afterWait?.canceled) throw new Error('用户已取消本次作业');
    }
    const original = await eventFlightTab(djiWorkspace, job.eventId, tabId);
    if (original?.url !== tab.url || original.pendingUrl) return stopped('原计划草稿不可用，请核查原任务');
    if (expired()) return stopped(timeout);
    attached = await debuggerSession.acquire(tabId);
    // Automatic submission is governed by the native scheduler and the
    // verified form receipt. The content-script overlay may be absent on a
    // pre-update tab and is deliberately not a submission gate.
    // Persist BEFORE any potentially executing script. A lost receipt or worker
    // restart must never cause another click for the same event.
    if (expired()) return stopped(timeout);
    const attemptedAt = Date.now();
    await chrome.storage.local.set({ [claim]: { attemptedAt, name: job.name } });
    if (expired()) return stopped(timeout);
    // Transport errors and missing receipts are ambiguous even if their
    // message happens to contain words such as “取消” or “未发送”.
    const result = evaluationValue(await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
      expression: `(${fillFlightPlan.toString()})(${JSON.stringify({...PLAN_RECIPE, route: job.route, routeId: job.routeId, folderPath: job.folderPath})}, ${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)}, true, (${readFlightSubmissionIssue.toString()}), {receipt:true,findPlanForm:(${findPlanForm.toString()}),getGuard:(${planDraftGuard.toString()}),eventId:${JSON.stringify(job.eventId)},expiresAt:${JSON.stringify(job.expiresAt)}})`,
      awaitPromise: true, returnByValue: true,
    }));
    if (result.name === job.name && Number.isSafeInteger(result.clickedAt) && result.clickedAt >= attemptedAt
        && (result.status === 'submitted' || (result.status === 'click_unconfirmed' && result.eventId === job.eventId))) {
      await chrome.storage.local.set({ [claim]: { attemptedAt, name: job.name, clickedAt: result.clickedAt } }).catch(() => {});
      if (result.status === 'click_unconfirmed') throw new Error(result.detail || '点击确定后未取得回执');
    }
    if (result.status === 'not_clicked' && result.submitted === false && result.eventId === job.eventId &&
        result.name === job.name && typeof result.detail === 'string') return result;
    if (result.status !== 'submitted' || result.submitted !== true || result.name !== job.name || result.url !== PLAN_URL) throw new Error('起飞提交回执不匹配');
    await djiWorkspace.release('flight', job.eventId).catch(() => false);
    return result;
  } finally {
    if (tabId && chrome.tabs.sendMessage && await chrome.tabs.getInGroup(tabId).catch(() => null))
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.close', eventId: job.eventId }).catch(() => {});
    await debuggerSession.release(tabId, attached);
    capturing = false;
  }
}
async function openPreparedFlight(job) {
  if (!/^[a-f0-9-]{36}$/.test(job.eventId || '') || job.submit !== false) throw new Error('巡查任务编号无效');
  const key = `flight-${job.eventId}`;
  const entryKey = `flight-entry-${job.eventId}`;
  const saved = await chrome.storage.local.get([key, entryKey]);
  const lease = await djiWorkspace.inspect();
  const unavailable = '原计划草稿已关闭、移动或更换，请在司空任务列表核查原任务';
  let tab = lease?.tab;
  if (!tab || (lease.role === 'flight' && lease.key !== job.eventId)) throw new Error(unavailable);
  if (lease.role === 'flight') {
    if (tab.pendingUrl || ![PLAN_URL, PLAN_URL + '/create-plan'].includes(tab.url)
        || tab.id !== (saved[key] ?? saved[entryKey]?.tabId)) throw new Error(unavailable);
    if (tab.url !== PLAN_URL) {
      const attached = await debuggerSession.acquire(tab.id);
      try {
        const original = saved[entryKey] && !saved[entryKey].legacy
          ? `Boolean((${planDraftGuard.toString()})(${JSON.stringify(PLAN_URL)},${JSON.stringify(job.eventId)})?.clicked)`
          : `(${matchesLegacyDraft.toString()})(${JSON.stringify(PLAN_URL)},${JSON.stringify(job.name)})`;
        const result = await chrome.debugger.sendCommand({ tabId: tab.id }, 'Runtime.evaluate', {
          expression: original, returnByValue: true,
        });
        if (evaluationValue(result) !== true) throw new Error(unavailable);
      } finally { await debuggerSession.release(tab.id, attached); }
    }
  } else {
    const acquired = await djiWorkspace.acquire({ role: 'status', url: PLAN_URL, active: true });
    tab = await djiWorkspace.waitReady(acquired.id, PLAN_URL);
  }
  const current = await chrome.tabs.getInGroup(tab.id, true);
  if (!current || current.pendingUrl || current.url !== tab.url) throw new Error(unavailable);
  await chrome.windows.update(current.windowId, { focused: true });
  return { opened: true };
}

// Called only for an acknowledged cancellation or the native client's explicit
// release of this event. No other event may lose its current page.
async function releaseFlightWorkspace(eventId) {
  const lease = await djiWorkspace.inspect();
  if (capturing || lease?.role !== 'flight' || lease.key !== eventId) return false;
  const key = `flight-entry-${eventId}`;
  const saved = (await chrome.storage.local.get(key))[key];
  if (saved?.phase !== 'released') {
    await chrome.storage.local.set({ [key]: { ...saved, tabId: lease.tab?.id ?? saved?.tabId ?? null,
      phase: 'released', legacy: !saved || saved.legacy === true, detail: '本地任务已结束，请在司空核查原计划' } });
  }
  const tab = lease.tab;
  if (tab) await chrome.tabs.sendMessage(tab.id, { type: 'flight.review.close', eventId }).catch(() => {});
  if (tab?.url === PLAN_URL && !tab.pendingUrl && (saved?.sawForm || lease.sawDraft || !saved || saved.phase === 'waiting'))
    return djiWorkspace.release('flight', eventId);
  if (tab?.status === 'complete' && !tab.pendingUrl && [PLAN_URL, PLAN_URL + '/create-plan'].includes(tab.url)) {
    const attached = await debuggerSession.acquire(tab.id).catch(() => null);
    if (!attached) return tab.url === PLAN_URL && (!saved || saved.phase === 'waiting') ? djiWorkspace.release('flight', eventId) : false;
    try {
      const result = await chrome.debugger.sendCommand({ tabId: tab.id }, 'Runtime.evaluate', {
        expression: `((url,id) => {
          const disposition = (${draftDisposition.toString()})(url,id);
          if (disposition === 'foreign' || (disposition === 'operator' && !(${readFlightSubmissionIssue.toString()})(url))) return 'manual';
          return (${retirePlanDraft.toString()})(url,id,(${planDraftGuard.toString()}),(${readFlightSubmissionIssue.toString()}));
        })(${JSON.stringify(PLAN_URL)},${JSON.stringify(eventId)})`,
        returnByValue: true,
      });
      if (evaluationValue(result) === 'manual') return djiWorkspace.protectManual('flight', eventId, tab.id);
    } finally { await debuggerSession.release(tab.id, attached); }
  }
  return djiWorkspace.release('flight', eventId, { reconcile: true });
}

// Previews don't poll platform status. A manually finished draft returning
// to the list should unblock ordinary work even when no flight job is due.
async function releaseReturnedFlightWorkspace(lease) {
  if (capturing || lease?.role !== 'flight') return false;
  const { tab, key: id } = lease;
  if (!tab) return djiWorkspace.release('flight', id);
  if (tab.url !== PLAN_URL || tab.pendingUrl || tab.status !== 'complete') return false;
  if (!lease.sawDraft) {
    const entryKey = 'flight-entry-' + id;
    const claimKey = 'flight-submit-' + id;
    const saved = await chrome.storage.local.get([entryKey, claimKey]);
    const entry = saved[entryKey];
    if (!entry?.sawForm && !saved[claimKey] && !['review', 'released'].includes(entry?.phase)) return false;
  }
  return djiWorkspace.release('flight', id);
}
async function openAirinsRealtime(job) {
  let tab = Number.isInteger(job.tabId) && job.tabId >= 0
    ? await chrome.tabs.get(job.tabId).catch(() => null)
    : null;
  if (!tab || !allowedUrl(tab.url) || new URL(tab.url).origin !== 'https://aai.airins.cn') {
    tab = await chrome.tabs.create({ url: REALTIME_URL, active: true });
  } else if (!tab.url.startsWith(REALTIME_URL)) {
    tab = await chrome.tabs.update(tab.id, { url: REALTIME_URL, active: true });
  } else {
    await reloadForRead(chrome, tab);
    tab = await chrome.tabs.update(tab.id, { active: true });
  }
  await chrome.windows.update(tab.windowId, { focused: true });
  const deadline = Date.now() + 20000;
  while (tab.status !== 'complete' && Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 200));
    tab = await chrome.tabs.get(tab.id);
  }
  if (tab.status !== 'complete') throw new Error('可飞实时页面加载超时，请检查 Chrome');
  const attached = await debuggerSession.acquire(tab.id);
  try {
    const response = await chrome.debugger.sendCommand({ tabId: tab.id }, 'Runtime.evaluate', {
      expression: `(${selectAirinsPm25.toString()})(${JSON.stringify(tab.url)})`, awaitPromise: true, returnByValue: true,
    });
    const result = response?.result?.value;
    return { opened: true, selected: !!result?.selected, label: result?.label || null, url: tab.url };
  } finally {
    await debuggerSession.release(tab.id, attached);
  }
}
async function watchFlight(job) {
  if (!/^[a-f0-9-]{36}$/.test(job.eventId || '') || typeof job.name !== 'string') throw new Error('巡飞状态参数无效');
  const waiting = detail => ({ status: 'waiting_for_draft', eventId: job.eventId, name: job.name, detail });
  const draftKey = `flight-${job.eventId}`;
  const entryKey = `flight-entry-${job.eventId}`;
  const claim = 'flight-submit-' + job.eventId;
  const saved = await chrome.storage.local.get([draftKey, entryKey, claim]);
  const reconcile = job.reconcile === true && job.submit === false && job.expiredDraft !== true;
  if (reconcile && !/^((?:钾离子超标巡查|PM2\.5超标巡查)-\d{8}-\d{2}|手动巡查-\d{8}-\d{2}-[a-f0-9]{8})$/.test(job.name)) throw new Error('巡飞计划名称无效');
  if (reconcile && saved[claim]?.name && saved[claim].name !== job.name) throw new Error('插件提交记录与原计划名称不符');
  const lookup = async (tab, list) => {
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(${reconcileFlightStatus.toString()})(${JSON.stringify(tab.url)}, ${JSON.stringify(job.name)}, ${job.checkDock === true}, (${readDjiTasks.toString()}), ${list ? readFlightStatus.toString() : 'null'}, ${JSON.stringify(job.lookupPage ?? 2)})`,
      awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    const live = await chrome.tabs.getInGroup(tab.id);
    if (live?.url !== tab.url || live.pendingUrl || live.status !== 'complete' || result.url !== tab.url || result.name !== job.name) throw new Error('司空状态回执不匹配');
    const record = saved[claim];
    const matched = record && (!record.name || record.name === job.name);
    return { ...result, eventId: job.eventId, attemptedAt: matched ? record.attemptedAt : null,
      clickedAt: matched ? record.clickedAt : null, onDraft: !list };
  };
  const expiredDraft = job.expiredDraft === true && job.submit === false && !Object.hasOwn(saved, claim)
    && /^(钾离子超标巡查|PM2\.5超标巡查)-\d{8}-\d{2}$/.test(job.name);
  const lease = await djiWorkspace.inspect();
  if (lease?.role === 'manual' || (lease?.role === 'flight' && lease.key !== job.eventId)) {
    return waiting('当前司空页面保留着其他草稿，返回计划列表后将继续核查原任务');
  }
  if (lease?.role === 'flight' && lease.key === job.eventId) {
    const draft = lease.tab;
    if (draft?.pendingUrl || (draft && draft.status !== 'complete')) return waiting('司空原计划页面正在切换，稍后自动核查');
    if (draft?.url === PLAN_URL + '/create-plan') {
      // A modal can carry the only platform receipt. Leaving this SPA document
      // would lose the receipt and could abandon a still-editable manual draft.
      if (draft.id === saved[draftKey]) {
        const attached = await debuggerSession.acquire(draft.id);
        try {
          const response = await chrome.debugger.sendCommand({ tabId: draft.id }, 'Runtime.evaluate', {
            expression: `((url,id,name) => ({
              foreign: (${draftDisposition.toString()})(url,id,name) === 'foreign',
              issue: ${saved[entryKey] && !saved[entryKey].legacy ? `(${planDraftGuard.toString()})(url,id)?.clicked &&` : ''} (${readFlightSubmissionIssue.toString()})(url,name) || null
            }))(${JSON.stringify(PLAN_URL)},${JSON.stringify(job.eventId)},${JSON.stringify(job.name)})`,
            returnByValue: true,
          });
          const result = evaluationValue(response);
          if (result.foreign) await djiWorkspace.protectManual('flight', job.eventId, draft.id);
          else if (result.issue) throw new Error(result.issue);
          else if (reconcile) return await lookup(draft, false);
          else if (expiredDraft && saved[entryKey]?.tabId === draft.id && !saved[entryKey].legacy
              && ['review', 'entered'].includes(saved[entryKey].phase)) {
            // Only retire this exact untouched form. Never acknowledge a modal,
            // and let the next poll verify the committed list after navigation.
            const live = await chrome.tabs.getInGroup(draft.id);
            if (live?.url !== draft.url || live.pendingUrl || Object.hasOwn(await chrome.storage.local.get(claim), claim))
              return waiting('原计划页面或提交记录已变化，稍后重新核查');
            const retired = await chrome.debugger.sendCommand({ tabId: draft.id }, 'Runtime.evaluate', {
              expression: `(${retirePlanDraft.toString()})(${JSON.stringify(PLAN_URL)},${JSON.stringify(job.eventId)},(${planDraftGuard.toString()}),(${readFlightSubmissionIssue.toString()}),${JSON.stringify(job.name)})`,
              returnByValue: true,
            });
            if (evaluationValue(retired) === true) return waiting('已退出过期的自动草稿，等待核查司空计划列表');
          }
        } finally { await debuggerSession.release(draft.id, attached); }
      }
      return waiting('当前草稿仍在司空页面，返回计划列表后将自动按原计划名称核查');
    }
    if (!await djiWorkspace.release('flight', job.eventId, { expiredDraft, reconcile })) return waiting('司空原草稿仍被占用，稍后自动核查');
  }
  const acquired = await djiWorkspace.acquire({ role: 'status', url: PLAN_URL, fresh: !reconcile || job.checkDock === true });
  const tab = await djiWorkspace.waitReady(acquired.id, PLAN_URL);
  const attached = await debuggerSession.acquire(tab.id);
  try {
    if (reconcile) return await lookup(tab, true);
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(${readFlightStatus.toString()})(${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)})`,
      awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    const current = await chrome.tabs.getInGroup(tab.id);
    if (current?.url !== PLAN_URL || result.url !== PLAN_URL || result.name !== job.name) throw new Error('司空状态回执不匹配');
    const noSubmissionClaim = expiredDraft && result.planAbsent === true && current.status === 'complete' && !current.pendingUrl
      && !Object.hasOwn(await chrome.storage.local.get(claim), claim);
    return { ...result, eventId: job.eventId, noSubmissionClaim };
  } finally { await debuggerSession.release(tab.id, attached); }
}
async function syncDjiTasks(job) {
  const started = Date.now();
  const tab = await taskTabFor();
  const attached = await debuggerSession.acquire(tab.id);
  let result;
  try {
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(${readDjiTasks.toString()})(${JSON.stringify(tab.url)}, ${JSON.stringify({ cursor: job.cursor, includeHistory: job.includeHistory })})`,
      awaitPromise: true, returnByValue: true,
    }, Math.max(1000, Math.min(35000, 60000 - (Date.now() - started))));
    result = evaluationValue(response);
    if ((await chrome.tabs.getInGroup(tab.id))?.url !== tab.url || result.url !== PLAN_URL) throw new Error('司空任务同步期间页面已切换');
  } finally { await debuggerSession.release(tab.id, attached); }
  return { ...result, mediaTabId: null };
}
async function syncDjiRoutes() {
  const tab = await taskTabFor('routes');
  const attached = await debuggerSession.acquire(tab.id);
  try {
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(${readDjiRoutes.toString()})(${JSON.stringify(tab.url)})`, awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    if ((await chrome.tabs.getInGroup(tab.id))?.url !== tab.url || result.url !== PLAN_URL) throw new Error('司空航线同步期间页面已切换');
    return result;
  } finally { await debuggerSession.release(tab.id, attached); }
}
async function openBusinessSite(url) {
  if (!allowedUrl(url)) throw new Error('不支持的业务网站');
  if (new URL(url).origin === 'https://fh.dji.com') {
    const tab = await djiWorkspace.acquire({ role: 'open', url, active: true, resetUrl: true });
    await chrome.windows.update(tab.windowId, { focused: true });
    return { opened: true };
  }
  const reserved = transientTabs;
  const existing = (await chrome.tabs.query({ url: SITE_PATTERNS }))
    .find(tab => !reserved.has(tab.id) && !tab.pendingUrl && tab.url === url);
  let tab;
  if (existing) {
    tab = await chrome.tabs.update(existing.id, { active: true });
    if (!capturing) await chrome.tabs.reload(existing.id).catch(() => {});
  } else tab = await chrome.tabs.create({ url, active: true });
  await chrome.windows.update(tab.windowId, { focused: true });
  return { opened: true };
}
async function bridgeTabs() {
  const tabs = (await chrome.tabs.query({ url: SITE_PATTERNS }))
    .filter(tab => allowedUrl(tab.url)).sort((a, b) => a.index - b.index).slice(0, 100);
  const purposes = await djiTabPurposes(tabs);
  return tabs.map(({ id, title, url, status }) => ({ id, title: (title || '').slice(0, 1000), url, status, purpose: purposes.get(id) }));
}
async function workspaceActivity() {
  let state = await djiWorkspace.inspect();
  if (state?.role === 'flight' && await releaseReturnedFlightWorkspace(state)) state = await djiWorkspace.inspect();
  let owner = null;
  if (state?.role === 'flight') owner = { kind: 'draft', eventId: state.key };
  if (state?.role === 'media') owner = { kind: 'media', mediaKey: state.key };
  if (state?.role === 'manual') owner = { kind: 'manual' };
  // Chrome can continue an ordinary navigation after its reader's lease
  // ends. Keep the next job queued until the committed document is visible.
  const tab = state?.tab;
  const navigating = !owner && tab && (tab.status === 'loading' || tab.pendingUrl ||
    (state.navigationSent && state.fromUrl === tab.url));
  return { djiWorkspaceOwner: owner, activeWorkspace: !!navigating || readScheduler.activeWorkspace(),
    activeReadCount: readScheduler.activeReadCount() };
}

async function releaseWorkspaceOwner(owner) {
  if (owner?.kind === 'draft') return releaseFlightWorkspace(owner.eventId);
  if (owner?.kind === 'media') return djiWorkspace.release('media', owner.mediaKey);
  return false;
}
function reportJob(job) { return ['flight-dji-list', 'flight-dji-image'].includes(job?.type); }
async function keepAlive() {
  if (keepingAlive || !keepAliveSupported) return;
  keepingAlive = true;
  try {
    // No CDP operations and no job claims while the existing batch runs.
    await post('heartbeat', { version: chrome.runtime.getManifest().version, tabs: await bridgeTabs(), busy: true, singleJob: true,
      ...await workspaceActivity() });
  } catch {
    // A transient failure must not cancel or replay a potentially submitted job.
  } finally { keepingAlive = false; }
}
async function executeJob(job) {
  if (job.type !== 'dji-submit' && Number.isFinite(job.expiresAt) && Date.now() >= job.expiresAt) return null;
  if (!["open-business-site", "dji-tasks", "dji-routes", "dji-weather", "dji-submit", "dji-open-prepared", "dji-status", "site-health", "jiangsu-health", "airins-health-open", "dji-health-open", "capture", "jiangsu-hourly", "dji-prepare", "flight-missions", "flight-airins", "flight-dji-list", "flight-dji-image", "airins-realtime"].includes(job.type) || !Number.isInteger(job.tabId)) return null;
  let result;
  if (job.type === 'flight-dji-image') job.photoSteps = [];
  const healthProgress = async stage => {
    try { await post('health-progress', {id:job.id,stage}, 1000); } catch { /* Diagnostics must not block validation. */ }
  };
  const healthCapture = (tabId, innerJob) => capture(tabId, {...innerJob, healthProgress, expiresAt:job.expiresAt});
  try {
    if (typeof job.eventId === 'string') await tabJanitor.touchFlight(job.eventId);
    if (job.type === 'open-business-site') result = { data: await openBusinessSite(job.url) };
    else result = { data: job.type === "dji-tasks" ? await syncDjiTasks(job) : job.type === "dji-routes" ? await syncDjiRoutes(job) : job.type === "dji-weather" ? await openDjiWeather(djiWorkspace, capture) : job.type === "dji-submit" ? await submitFlight(job) : job.type === "dji-open-prepared" ? await openPreparedFlight(job) : job.type === "dji-status" ? await watchFlight(job) : job.type === "dji-prepare" ? await prepareFlight(job) : job.type === "airins-realtime" ? await openAirinsRealtime(job) : job.type === 'airins-health-open' ? await openAirinsForHealth(chrome, healthCapture, {progress:healthProgress}) : job.type === 'dji-health-open' ? await openDjiForHealth(chrome, djiWorkspace, captureOnce, {progress:healthProgress, deadline: job.expiresAt}) : job.type === 'jiangsu-health' ? await prepareJiangsuForHealth(chrome, healthCapture, {}, enterJiangsuBusiness) : await capture(job.tabId, {...job, healthProgress}) };
  } catch (error) {
    result = { error: (error.message || String(error)).split("\n")[0].slice(0, 300) };
  }
  try { await post("complete", { id: job.id, ...result, photoSteps: job.photoSteps }); } catch { /* Never replay a job. */ }
  return result;
}
async function heartbeat() {
  if (polling) { rerunRequested = true; await keepAlive(); return; }
  polling = true;
  let preparedSite = false;
  try {
    const tabs = await bridgeTabs();
    await debuggerSession.maintain(tabs);
    const response = await post("heartbeat", { version: chrome.runtime.getManifest().version, tabs, singleJob: true,
      parallelReads: workspaceSchedulingSupported, busy: workspaceSchedulingSupported ? readScheduler.busy() : readScheduler.active(),
      ...await workspaceActivity() });
    workspaceSchedulingSupported = response.djiWorkspaceSupported === true;
    keepAliveSupported = response.keepAliveSupported === true;
    lastClientContact = Date.now();
    if (response.releaseDjiWorkspaceOwner && await releaseWorkspaceOwner(response.releaseDjiWorkspaceOwner).catch(() => false)) rerunRequested = true;
    if (response.parallelReadsSupported && (workspaceSchedulingSupported || response.jobs?.length === 1)) {
      readScheduler.dispatch(response.jobs || []);
      await chrome.action.setBadgeText({ text: '' });
      await chrome.action.setTitle({ title: '桌面客户端已连接' });
      return;
    }
    // Return to native scheduling after every job so newly queued weather can
    // pass background work. Older clients retain the legacy batch protocol.
    if (response.singleJobSupported && response.jobs?.length) rerunRequested = true;
    const jobs = prioritizeHealthJobs(response.jobs || [], tabs);
    for (const job of jobs) {
      const result = await executeJob(job);
      if (['airins-health-open', 'dji-health-open', 'jiangsu-health'].includes(job.type) && result?.data) preparedSite = true;
    }
    await chrome.action.setBadgeText({ text: "" });
    await chrome.action.setTitle({ title: "桌面客户端已连接" });
  } catch {
    await chrome.action.setBadgeText({ text: "!" });
    await chrome.action.setBadgeBackgroundColor({ color: "#a66a3f" });
    await chrome.action.setTitle({ title: "桌面客户端未连接，请启动客户端" });
  } finally {
    polling = false;
    if (preparedSite || rerunRequested) {
      rerunRequested = false;
      void heartbeat();
    }
  }
}
let startupScheduled = false;
function start() {
  if (startupScheduled) return;
  startupScheduled = true;
  void chrome.alarms.create("desktop-heartbeat", { periodInMinutes: 0.5 });
  // Finish startup cleanup before claiming jobs that create or migrate tabs.
  void djiWorkspace.inspect().then(() => tabJanitor.sweep({ startup: true }))
    .catch(() => {}).finally(() => void heartbeat());
  void chrome.alarms.clear("airins-chart-sweep");
  void chrome.alarms.create(SWEEP_ALARM, { periodInMinutes: SWEEP_MINUTES });
}
chrome.runtime.onInstalled.addListener(start);
chrome.runtime.onStartup.addListener(start);
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "desktop-heartbeat") void heartbeat();
  if (alarm.name === SWEEP_ALARM) void tabJanitor.sweep().catch(() => {});
});
chrome.debugger.onDetach.addListener((source, reason) => { if (source.tabId !== undefined) debuggerSession.detached(source.tabId, reason); });
chrome.action.onClicked.addListener(() => { debuggerSession.resume(); void heartbeat(); });
// Only the extension's own pages can request status. Content scripts cannot request arbitrary CDP evaluation.
chrome.runtime.onMessage.addListener((message, sender, respond) => {
  if (sender.id !== chrome.runtime.id) return false;
  if (message?.type === "page.ready") { respond({ ok: true }); }
  else if (message?.type === "bridge.status") { respond({ ok: true, capturing: capturing || activeReportCaptures > 0 || readScheduler.active() }); }
  else if (message?.type === 'flight.review.cancel' && sender.tab?.id) {
    if (!/^[a-f0-9-]{36}$/.test(message.eventId || '') || sender.url !== `${PLAN_URL}/create-plan`) {
      respond({ ok: false, error: '司空计划页面不匹配' }); return false;
    }
    const key = `flight-review-${message.eventId}`;
    void chrome.storage.local.get(key).then(async stored => {
      if (stored[key]?.tabId !== sender.tab.id || !await eventFlightTab(djiWorkspace, message.eventId, sender.tab.id)) {
        respond({ ok: false, error: '核对任务已结束' }); return;
      }
      try {
        await post('cancel-flight', { eventId: message.eventId });
        await chrome.storage.local.set({ [key]: { ...stored[key], canceled: true, canceledAt: Date.now() } });
        // Cancellation has already reached the desktop client and is durable.
        void releaseFlightWorkspace(message.eventId).then(released => { if (released) void heartbeat(); }).catch(() => {});
        respond({ ok: true });
      } catch (error) {
        respond({ ok: false, error: error.message || '取消任务失败' });
      }
    }).catch(() => respond({ ok: false, error: '取消任务失败' }));
    return true;
  }
  else respond({ ok: false, error: "Unsupported message" });
  return false;
});
setInterval(() => void heartbeat(), 15000);
start();
