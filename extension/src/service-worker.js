import { reloadForRead } from './page-load.js';
import { createManagedChrome } from './managed-tabs.js';
const chrome = createManagedChrome(globalThis.chrome);
import { readOnlyJob, createReadScheduler } from './read-scheduler.js';
import { collectDjiWeather, openDjiWeather, WEATHER_READ_TIMEOUT_MS, WEATHER_URL } from './dji-weather.js';
import { mayRefreshBusinessPage, checkSiteHealth, captureHealth, openAirinsForHealth, openDjiForHealth, prioritizeHealthJobs } from './site-health.js';
import { readDjiTasks } from './dji-tasks.js';
import { createTaskTabManager, waitForTaskList } from './task-tab.js';
import { readDjiRoutes } from './dji-routes.js';
import { airinsReport, djiReport } from './flight-report.js';
import { captureAirinsChart } from './airins-chart.js';
import { airinsHistoryRouteMatches, captureAirinsMap, sendAirinsMap } from './airins-map.js';
import { djiPhotoPresentation, captureDjiPresentation } from './dji-photo-presentation.js';
import { SITE_PATTERNS, allowedUrl, evaluationValue, pageSnapshot } from "./bridge-core.js";
import { queryJiangsuHourly, normalizeHourly, prepareJiangsuForHealth, findJiangsuApi, enterJiangsuAnalysis } from "./jiangsu.js";
import { PLAN_URL, PLAN_RECIPE, validatePlanJob, validateSubmitJob, fillFlightPlan, readFlightStatus, readFlightSubmissionIssue, stepError } from "./flight-plan.js";
import { ENDPOINT } from "./bridge-config.js";
import { REALTIME_URL, selectAirinsPm25 } from './airins-realtime.js';
import { createDebuggerSession } from './debugger-session.js';
import { evaluateBackgroundRead } from './background-read.js';
import { createTabJanitor, SWEEP_ALARM, SWEEP_MINUTES } from './tab-janitor.js';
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
let capturing = false;
let activeReportCaptures = 0;
// Pages that live only for one job and are closed by that job.
const transientTabs = new Set();
let lastClientContact = 0;
const tabJanitor = createTabJanitor(chrome, {
  busy: () => capturing,
  connected: () => Date.now() - lastClientContact < 90000,
  transient: () => [...transientTabs],
  exists: id => globalThis.chrome.tabs.get(id).then(() => true, () => false),
});
const readScheduler = createReadScheduler(executeJob, () => void heartbeat());
const taskTabFor = createTaskTabManager(chrome, { refresh: tab => reloadForRead(chrome, tab) });
const monitorTabFor = createTaskTabManager(chrome, { key: 'flight-monitor-tab', refresh: tab => reloadForRead(chrome, tab) });
const reportTabs = new Map();
const reportTabInflight = new Map();
const REPORT_MEDIA_ROOT = 'https://fh.dji.com/organization/b9fb201d-b230-433d-a1d5-e47736ca06f0/project/c7ea6bbc-110d-4dc9-ac75-4653ebbbca49#/media?page=1&size=50';
const REPORT_TAB_PREFIX = 'flight-report-tab:';
const REPORT_TAB_TTL_MS = 2 * 60 * 60 * 1000;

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
  const inflight = reportTabInflight.get(key);
  if (inflight) return inflight;
  const task = (async () => {
  const savedKey = REPORT_TAB_PREFIX + key;
  const stored = (await chrome.storage.local.get(savedKey))[savedKey];
  const existing = reportTabs.get(key) || (Number.isInteger(stored) ? stored : stored?.tabId);
  if (Number.isInteger(existing)) {
    const tab = await chrome.tabs.get(existing).catch(() => null);
    if (tab?.url?.startsWith('https://fh.dji.com/') && tab.url.includes('#/media')) {
      // A discarded or wedged media page never reaches "complete". Replace it
      // below instead of failing every retry on the same dead page.
      const loaded = await waitTab(tab.id).then(() => true, () => false);
      if (loaded) {
        if (job.type === 'flight-dji-list') {
          if (tab.url.split('#')[0] !== REPORT_MEDIA_ROOT.split('#')[0]) throw new Error('报告媒体页已离开泰州项目，请重新打开');
          await reloadForRead(chrome, tab);
        }
        reportTabs.set(key, existing);
        await chrome.storage.local.set({ [savedKey]: { tabId: existing, lastUsedAt: Date.now() } });
        return { key, tab };
      }
    }
    // The persisted id belongs to a report tab that was navigated away from
    // the media page. It is still ours, so remove it instead of accumulating
    // another hidden renderer on every retry.
    await chrome.tabs.remove(existing).catch(() => {});
  }
  reportTabs.delete(key);
  await chrome.storage.local.remove(savedKey);
  const tab = await chrome.tabs.create({ url: REPORT_MEDIA_ROOT, active: false });
  try {
    await waitTab(tab.id);
  } catch (error) {
    await chrome.tabs.remove(tab.id).catch(() => {});
    throw error;
  }
  reportTabs.set(key, tab.id);
  await chrome.storage.local.set({ [savedKey]: { tabId: tab.id, lastUsedAt: Date.now() } });
  return { key, tab };
  })();
  reportTabInflight.set(key, task);
  try { return await task; }
  finally { if (reportTabInflight.get(key) === task) reportTabInflight.delete(key); }
}
async function closeReportTab(key, tabId) {
  if (!key) return;
  const current = reportTabs.get(key);
  if (Number.isInteger(tabId) && (current == null || current === tabId)) {
    await chrome.tabs.remove(tabId).catch(() => {});
  }
  if (current === tabId || current == null) reportTabs.delete(key);
  await chrome.storage.local.remove(REPORT_TAB_PREFIX + key);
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
  const stored = (await chrome.storage.local.get(REPORT_TAB_PREFIX + key))[REPORT_TAB_PREFIX + key];
  const saved = reportTabs.get(key) || (Number.isInteger(stored) ? stored : stored?.tabId);
  const tab = Number.isInteger(saved) ? await chrome.tabs.get(saved).catch(() => null) : null;
  await closeReportTab(key, tab?.url?.startsWith('https://fh.dji.com/') && tab.url.includes('#/media') ? saved : undefined);
  return { closed: true };
}

async function cleanupExpiredReportTabs() {
  const all = await chrome.storage.local.get(null).catch(() => ({}));
  const now = Date.now();
  for (const [key, value] of Object.entries(all)) {
    if (!key.startsWith(REPORT_TAB_PREFIX) || !value) continue;
    // Integer records are from the pre-TTL implementation. They have no
    // reliable age, so treat them as orphan candidates during the next worker
    // start; an in-flight report can safely be requeued with a fresh tab.
    const legacy = Number.isInteger(value);
    const tabId = legacy ? value : value?.tabId;
    if (!Number.isInteger(tabId)) continue;
    if (!legacy && (!Number.isFinite(value.lastUsedAt) || now - value.lastUsedAt <= REPORT_TAB_TTL_MS)) continue;
    await chrome.tabs.remove(tabId).catch(() => {});
    await chrome.storage.local.remove(key).catch(() => {});
    for (const [mediaKey, current] of reportTabs) if (current === tabId) reportTabs.delete(mediaKey);
  }
}

async function capture(tabId, job) {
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
  let mediaKey = null;
  let completed = false;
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
      mediaKey = owned.key;
    }
    const tab = await chrome.tabs.get(targetTabId);
    if (!allowedUrl(tab.url)) throw new Error("仅支持三个已授权业务网站");
    if (tab.status !== "complete") throw new Error("页面尚未加载完成");
    if (job?.type === 'capture' && await mayRefreshBusinessPage(chrome, tab)) {
      await reloadForRead(chrome, tab);
      await new Promise(resolve => setTimeout(resolve, 1500));
      const current = await chrome.tabs.get(targetTabId);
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
    const response = await evaluateBackgroundRead(chrome.debugger, targetTabId, {
      expression: (job?.type === "site-health" ? `Promise.race([(${checkSiteHealth.toString()})((${findJiangsuApi.toString()})), new Promise(resolve => setTimeout(() => resolve({url:location.href,state:"error",message:"验证超时，请检查网络后重试"}), 15000))])` : expression) || (job?.type === "jiangsu-hourly" ? `Promise.race([(${queryJiangsuHourly.toString()})(${JSON.stringify(job.startTime)}, ${JSON.stringify(job.endTime)}, (${findJiangsuApi.toString()})), new Promise((_, reject) => setTimeout(() => reject(new Error("江苏大气站查询超时")), 35000))])` : `(${pageSnapshot.toString()})()`), awaitPromise: true, returnByValue: !photoJob,
    }, job?.type === 'dji-weather' ? WEATHER_READ_TIMEOUT_MS : job?.type === 'site-health' ? 20000 : 80000);
    if (photoJob) photoObjectId = response.result?.objectId;
    const data = photoObjectId && !response.exceptionDetails
      ? await callPhoto(function () { const {blob, ...metadata} = this; return metadata; })
      : evaluationValue(response);
    const current = await chrome.tabs.get(targetTabId);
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
          data.chart = await captureAirinsChart(chrome.debugger, targetTabId, data);
          data.chart.map = job.chunkMapOriginal
            ? await sendAirinsMap(map, (offset, chunk) => post('image-chunk', { id: job.id, offset, chunk }))
            : { ...map, dataUrl: map.originalDataUrl }; // Older clients require both fields.
        } finally {
          if (previousTab && previousTab.id !== targetTabId) await tabsCall(chrome.tabs.update(previousTab.id, {active:true}));
        }
        if (!airinsHistoryRouteMatches((await chrome.tabs.get(targetTabId)).url, job.missionId)) throw new Error('可飞截图期间页面发生跳转');
      }
      if (photoJob) {
        if (!data.capturePlan) throw new Error('未核对照片标注，未保存不完整图片');
        data.presentation = await captureDjiPresentation(chrome.debugger, targetTabId, {name: job.name}, data.capturePlan, djiPhotoPresentation);
        delete data.capturePlan;
        // Whole base64 triples let the client concatenate chunks without re-encoding.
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
        if ((await chrome.tabs.get(targetTabId)).url !== data.url) throw new Error('照片合成期间页面发生跳转，请重试');
      }
      if (new TextEncoder().encode(JSON.stringify(data)).length > 66000000) throw new Error('巡飞资料超过单次传输限制');
      completed = true;
      if (job.type === 'flight-dji-list' && (!Array.isArray(data.files) || data.files.length === 0)) await closeReportTab(mediaKey, targetTabId);
      return data;
    }
    if (job?.type === "jiangsu-hourly") return normalizeHourly(data);
    if (!data.text && data.tables.length === 0) throw new Error("页面没有可采集的正文或表格；请登录并打开具体业务页面");
    return data;
  } finally {
    if (photoObjectId) await chrome.debugger.sendCommand({tabId: targetTabId}, 'Runtime.releaseObject', {objectId: photoObjectId}).catch(() => {});
    try { await debuggerSession.release(targetTabId, attached); }
    finally {
      if (airChartTab) {
        await chrome.tabs.remove(airChartTab.id).catch(() => {});
        transientTabs.delete(airChartTab.id);
      }
    }
    if (parallelReport && (!completed || job.closeAfter)) await closeReportTab(mediaKey, targetTabId);
    if (!parallelReport && !independentRead) capturing = false;
    if (parallelReport) activeReportCaptures = Math.max(0, activeReportCaptures - 1);
  }
}
async function prepareFlight(job) {
  validatePlanJob(job);
  if (capturing) throw new Error("另一个任务正在执行，请稍后重试");
  capturing = true;
  let tabId;
  let attached = false;
  let prepared = false;
  try {
    const key = `flight-${job.eventId}`;
    const saved = (await chrome.storage.local.get(key))[key];
    let tab = saved && await chrome.tabs.get(saved).catch(() => null);
    if (tab && ![PLAN_URL, `${PLAN_URL}/create-plan`].includes(tab.url)) throw new Error("原计划页面已跳转，请关闭该标签页后重试");
    if (!tab) {
      tab = await chrome.tabs.create({ url: PLAN_URL, active: true });
      await chrome.storage.local.set({ [key]: tab.id });
    } else await chrome.tabs.update(tab.id, { active: true });
    tabId = tab.id;
    const deadline = Date.now() + 20000;
    while (tab.status !== "complete" && Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 200));
      tab = await chrome.tabs.get(tabId);
    }
    if (tab.status !== "complete") throw new Error("司空页面加载超时，请检查 Chrome");
    if (![PLAN_URL, `${PLAN_URL}/create-plan`].includes(tab.url)) throw new Error("请先登录司空，再重试填写");
    attached = await debuggerSession.acquire(tabId);
    const reviewKey = `flight-review-${job.eventId}`;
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
      // The overlay is informational. Existing plan tabs can still contain an
      // older content script after a Chrome extension update; that must never
      // turn an automatic flight into a manual intervention.
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.start', eventId: job.eventId, name: job.name, autoSubmit: true, fields }).catch(() => {});
    }
    const response = await chrome.debugger.sendCommand({ tabId }, "Runtime.evaluate", {
      expression: `(${fillFlightPlan.toString()})(${JSON.stringify({...PLAN_RECIPE, route: job.route, routeId: job.routeId, folderPath: job.folderPath})}, ${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)})`,
      awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    const current = await chrome.tabs.get(tabId);
    if (result.status !== "ready" || result.submitted !== false || result.name !== job.name || current.url !== result.url) throw new Error("司空填写回执不匹配，请检查页面");
    if (job.autoSubmit) {
      const review = (await chrome.storage.local.get([reviewKey]))[reviewKey];
      if (review?.canceled) throw new Error('用户已取消本次作业');
      if (!fields.every(field => result.verified?.includes(field.check))) throw new Error('司空核对面板字段未全部通过');
      await chrome.storage.local.set({ [reviewKey]: { ...review, startedAt: Date.now() } });
      await chrome.tabs.sendMessage(tabId, { type: 'flight.review.verified', eventId: job.eventId, verified: result.verified }).catch(() => {});
    }
    prepared = true;
    return result;
  } finally {
    if (!prepared && tabId && job.autoSubmit) await chrome.tabs.sendMessage(tabId, { type: 'flight.review.close', eventId: job.eventId }).catch(() => {});
    await debuggerSession.release(tabId, attached);
    capturing = false;
  }
}
async function submitFlight(job) {
  validateSubmitJob(job);
  // Serialised into the page with fillFlightPlan. Keeping them inside this
  // function means the page needs nothing but what the expression carries.
  function stepErrorForSubmission(message, sent = false) { return Object.assign(new Error(message), { sent }); }
  function submissionOutcome(error, fallback) {
    if (error && typeof error === 'object' && typeof error.sent !== 'boolean') error.sent = fallback;
    // The bridge protocol carries only the message, so the flag also travels
    // as a fixed suffix the native client can read without guessing.
    if (error && typeof error === 'object' && error.sent === false && !/；未发送起飞请求$/.test(error.message || '')) {
      error.message = `${error.message || '司空提交失败'}；未发送起飞请求`;
    }
    return error;
  }
  if (capturing) throw new Error('另一个任务正在执行，起飞请求未执行');
  capturing = true;
  let tabId;
  let attached = false;
  try {
    const key = `flight-${job.eventId}`;
    const claim = `flight-submit-${job.eventId}`;
    const saved = await chrome.storage.local.get([key, claim]);
    if (saved[claim]) throw new Error('此任务已经尝试提交，请到司空核查，禁止重复提交');
    const tab = Number.isInteger(saved[key]) ? await chrome.tabs.get(saved[key]).catch(() => null) : null;
    if (!tab || tab.url !== `${PLAN_URL}/create-plan`) throw new Error('原计划草稿不可用，未提交');
    tabId = tab.id;
    await chrome.tabs.update(tabId, { active: true });
    attached = await debuggerSession.acquire(tabId);
    const reviewKey = `flight-review-${job.eventId}`;
    const review = (await chrome.storage.local.get([reviewKey]))[reviewKey];
    if (review?.canceled) throw new Error('用户已取消本次作业');
    if (review?.startedAt) {
      const remaining = Math.max(0, 30000 - (Date.now() - review.startedAt));
      if (remaining) await new Promise(resolve => setTimeout(resolve, remaining));
      const afterWait = (await chrome.storage.local.get([reviewKey]))[reviewKey];
      if (afterWait?.canceled) throw new Error('用户已取消本次作业');
    }
    // Automatic submission is governed by the native scheduler and the
    // verified form receipt. The content-script overlay may be absent on a
    // pre-update tab and is deliberately not a submission gate.
    // Persist BEFORE any potentially executing script. A lost receipt or worker
    // restart must never cause another click for the same event.
    await chrome.storage.local.set({ [claim]: { attemptedAt: Date.now() } });
    // A submitted flight must never be reported as "nothing was sent": the
    // native client uses that flag to decide whether the same hour may retry.
    let response;
    try {
      response = await chrome.debugger.sendCommand({ tabId }, 'Runtime.evaluate', {
        expression: `(${fillFlightPlan.toString()})(${JSON.stringify({...PLAN_RECIPE, route: job.route, routeId: job.routeId, folderPath: job.folderPath})}, ${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)}, true, (${readFlightSubmissionIssue.toString()}), {stepError:(${stepErrorForSubmission.toString()})})`,
        awaitPromise: true, returnByValue: true,
      });
    } catch (error) {
      // Chrome reports an uncaught page error without the flag, which is the
      // same situation as a lost receipt: the click may have happened.
      throw submissionOutcome(error, true);
    }
    let result;
    try { result = evaluationValue(response); }
    catch (error) { throw submissionOutcome(error, true); }
    if (result.status !== 'submitted' || result.submitted !== true || result.name !== job.name || result.url !== PLAN_URL) throw new Error('起飞提交回执不匹配');
    return result;
  } finally {
    if (tabId && chrome.tabs.sendMessage) await chrome.tabs.sendMessage(tabId, { type: 'flight.review.close', eventId: job.eventId }).catch(() => {});
    await debuggerSession.release(tabId, attached);
    capturing = false;
  }
}
async function openPreparedFlight(job) {
  if (!/^[a-f0-9-]{36}$/.test(job.eventId || '') || job.submit !== false) throw new Error('巡查任务编号无效');
  const key = `flight-${job.eventId}`;
  const saved = (await chrome.storage.local.get(key))[key];
  const tab = Number.isInteger(saved) ? await chrome.tabs.get(saved).catch(() => null) : null;
  if (!tab || ![PLAN_URL, `${PLAN_URL}/create-plan`].includes(tab.url)) throw new Error('原计划草稿页面已关闭或跳转，请在司空中核查；未创建新草稿');
  await chrome.tabs.update(tab.id, { active: true });
  await chrome.windows.update(tab.windowId, { focused: true });
  return { opened: true };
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
  // Recover the concrete platform reason for an earlier lost submit receipt.
  // Only inspect this event's original draft and exact plan name; never retry it.
  const draftKey = `flight-${job.eventId}`;
  const draftId = (await chrome.storage.local.get(draftKey))[draftKey];
  const draft = Number.isInteger(draftId) ? await chrome.tabs.get(draftId).catch(() => null) : null;
  if (draft?.url === `${PLAN_URL}/create-plan`) {
    const attached = await debuggerSession.acquire(draft.id);
    try {
      const response = await chrome.debugger.sendCommand({ tabId: draft.id }, 'Runtime.evaluate', {
        expression: `(${readFlightSubmissionIssue.toString()})(${JSON.stringify(PLAN_URL)}, ${JSON.stringify(job.name)})`,
        returnByValue: true,
      });
      const issue = evaluationValue(response);
      if (typeof issue === 'string' && issue) throw new Error(issue);
    } finally { await debuggerSession.release(draft.id, attached); }
  }
  const tab = await monitorTabFor();
  const attached = await debuggerSession.acquire(tab.id);
  try {
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(${readFlightStatus.toString()})(${JSON.stringify(job.name)}, ${JSON.stringify(PLAN_URL)})`,
      awaitPromise: true, returnByValue: true,
    });
    const result = evaluationValue(response);
    const current = await chrome.tabs.get(tab.id);
    if (current.url !== PLAN_URL || result.url !== PLAN_URL || result.name !== job.name) throw new Error('司空状态回执不匹配');
    return result;
  } finally { await debuggerSession.release(tab.id, attached); }
}
async function syncDjiTasks(job) {
  const started = Date.now();
  const tab = await taskTabFor();
  const attached = await debuggerSession.acquire(tab.id);
  let result;
  try {
    const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
      expression: `(async () => { await (${waitForTaskList.toString()})(${JSON.stringify(tab.url)}); return (${readDjiTasks.toString()})(${JSON.stringify(tab.url)}, ${JSON.stringify({ cursor: job.cursor, includeHistory: job.includeHistory })}); })()`,
      awaitPromise: true, returnByValue: true,
    }, Math.max(1000, Math.min(35000, 60000 - (Date.now() - started))));
    result = evaluationValue(response);
    if ((await chrome.tabs.get(tab.id)).url !== tab.url || result.url !== PLAN_URL) throw new Error('司空任务同步期间页面已切换');
  } finally { await debuggerSession.release(tab.id, attached); }
  return { ...result, mediaTabId: null };
}
async function syncDjiRoutes() {
  const project = PLAN_URL.split('#')[0];
  const tabs = await chrome.tabs.query({ url: 'https://fh.dji.com/*' });
  const candidates = tabs.filter(tab => tab.status === 'complete' && tab.url?.split('#')[0] === project)
    .sort((a, b) => Number(b.active) - Number(a.active) || a.id - b.id);
  if (!candidates.length) throw new Error('请先登录并打开泰州项目，航线同步会复用该页面');
  let lastError;
  for (const tab of candidates) {
    let attached = false;
    try {
      attached = await debuggerSession.acquire(tab.id);
      const response = await evaluateBackgroundRead(chrome.debugger, tab.id, {
        expression: `(${readDjiRoutes.toString()})(${JSON.stringify(tab.url)})`,
        awaitPromise: true, returnByValue: true,
      });
      const result = evaluationValue(response);
      if ((await chrome.tabs.get(tab.id)).url !== tab.url || result.url !== PLAN_URL) throw new Error('司空航线同步期间页面已切换');
      return result;
    } catch (error) {
      lastError = error;
    } finally { await debuggerSession.release(tab.id, attached); }
  }
  throw lastError || new Error('司空航线同步失败，请重新验证司空登录状态');
}
// "打开网站" used to add one more page per click. Bring the page the App
// already manages to the front and refresh it, so a white page is repaired
// instead of being left behind next to a new copy.
async function openBusinessSite(url) {
  if (!allowedUrl(url)) throw new Error('不支持的业务网站');
  const reserved = new Set([...transientTabs, ...reportTabs.values()]);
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
  return (await chrome.tabs.query({ url: SITE_PATTERNS })).filter(tab => allowedUrl(tab.url)).slice(0, 100)
    .map(({ id, title, url, status }) => ({ id, title: (title || '').slice(0, 1000), url, status }));
}
function reportJob(job) { return ['flight-dji-list', 'flight-dji-image'].includes(job?.type); }
async function keepAlive() {
  if (keepingAlive || !keepAliveSupported) return;
  keepingAlive = true;
  try {
    // No CDP operations and no job claims while the existing batch runs.
    await post('heartbeat', { version: chrome.runtime.getManifest().version, tabs: await bridgeTabs(), busy: true });
  } catch {
    // A transient failure must not cancel or replay a potentially submitted job.
  } finally { keepingAlive = false; }
}
async function executeJob(job) {
  if (Number.isFinite(job.expiresAt) && Date.now() >= job.expiresAt) return null;
  if (!["open-business-site", "dji-tasks", "dji-routes", "dji-weather", "dji-submit", "dji-open-prepared", "dji-status", "site-health", "jiangsu-health", "airins-health-open", "dji-health-open", "capture", "jiangsu-hourly", "dji-prepare", "flight-missions", "flight-airins", "flight-dji-list", "flight-dji-image", "airins-realtime"].includes(job.type) || !Number.isInteger(job.tabId)) return null;
  let result;
  const healthProgress = async stage => {
    try { await post('health-progress', {id:job.id,stage}, 1000); } catch { /* Diagnostics must not block validation. */ }
  };
  const healthCapture = (tabId, innerJob) => capture(tabId, {...innerJob, healthProgress, expiresAt:job.expiresAt});
  try {
    if (typeof job.eventId === 'string') await tabJanitor.touchFlight(job.eventId);
    if (job.type === 'dji-status') await tabJanitor.touchMonitor();
    if (job.type === 'open-business-site') result = { data: await openBusinessSite(job.url) };
    else result = { data: job.type === "dji-tasks" ? await syncDjiTasks(job) : job.type === "dji-routes" ? await syncDjiRoutes(job) : job.type === "dji-weather" ? await openDjiWeather(chrome, capture) : job.type === "dji-submit" ? await submitFlight(job) : job.type === "dji-open-prepared" ? await openPreparedFlight(job) : job.type === "dji-status" ? await watchFlight(job) : job.type === "dji-prepare" ? await prepareFlight(job) : job.type === "airins-realtime" ? await openAirinsRealtime(job) : job.type === 'airins-health-open' ? await openAirinsForHealth(chrome, healthCapture, {progress:healthProgress}) : job.type === 'dji-health-open' ? await openDjiForHealth(chrome, healthCapture, {progress:healthProgress}) : job.type === 'jiangsu-health' ? await prepareJiangsuForHealth(chrome, healthCapture, {}, enterJiangsuBusiness) : await capture(job.tabId, {...job, healthProgress}) };
  } catch (error) {
    result = { error: (error.message || String(error)).split("\n")[0].slice(0, 300) };
    // A white or frozen FlightHub page fails every read the same way. Refresh
    // the App's own page now so the client's next retry meets a fresh one.
    if (job.type === 'dji-tasks' || job.type === 'dji-status') await tabJanitor.recover(job.type, result.error).catch(() => {});
  }
  try { await post("complete", { id: job.id, ...result }); } catch { /* Never replay a job. */ }
  return result;
}
async function heartbeat() {
  if (polling) { rerunRequested = true; await keepAlive(); return; }
  polling = true;
  let preparedSite = false;
  try {
    const tabs = await bridgeTabs();
    await debuggerSession.maintain(tabs);
    const response = await post("heartbeat", { version: chrome.runtime.getManifest().version, tabs, singleJob: true, busy: readScheduler.active() });
    lastClientContact = Date.now();
    if (response.parallelReadsSupported) {
      readScheduler.dispatch(response.jobs || []);
      await chrome.action.setBadgeText({ text: '' });
      await chrome.action.setTitle({ title: '桌面客户端已连接' });
      return;
    }
    keepAliveSupported = response.keepAliveSupported === true;
    // Return to native scheduling after every job so newly queued weather can
    // pass background work. Older clients retain the legacy batch protocol.
    if (response.singleJobSupported && response.jobs?.length) rerunRequested = true;
    const jobs = prioritizeHealthJobs(response.jobs || [], tabs);
    const serial = jobs.filter(job => !reportJob(job));
    const parallel = jobs.filter(reportJob);
    for (const job of serial) {
      const result = await executeJob(job);
      if (['airins-health-open', 'dji-health-open', 'jiangsu-health'].includes(job.type) && result?.data) preparedSite = true;
    }
    if (parallel.length) await Promise.all(parallel.map(executeJob));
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
function start() {
  void chrome.alarms.create("desktop-heartbeat", { periodInMinutes: 0.5 });
  // Close finished and leftover background pages at worker start and every
  // few minutes afterwards, so a slow Windows Chrome never accumulates them.
  void cleanupExpiredReportTabs().then(() => tabJanitor.sweep({ startup: true })).catch(() => {});
  void chrome.alarms.clear("airins-chart-sweep");
  void chrome.alarms.create(SWEEP_ALARM, { periodInMinutes: SWEEP_MINUTES });
  void heartbeat();
}
chrome.runtime.onInstalled.addListener(start);
chrome.runtime.onStartup.addListener(start);
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "desktop-heartbeat") void heartbeat();
  if (alarm.name === SWEEP_ALARM) void cleanupExpiredReportTabs().then(() => tabJanitor.sweep()).catch(() => {});
});
// The periodic bridge heartbeat coalesces tab changes during page loads.
chrome.tabs.onRemoved.addListener((tabId) => {
  void (async () => {
    for (const [key, current] of reportTabs) {
      if (current !== tabId) continue;
      reportTabs.delete(key);
      await chrome.storage.local.remove(REPORT_TAB_PREFIX + key).catch(() => {});
    }
  })();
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
      if (!stored[key] || stored[key].tabId !== sender.tab.id) { respond({ ok: false, error: '核对任务已结束' }); return; }
      try {
        await post('cancel-flight', { eventId: message.eventId });
        await chrome.storage.local.set({ [key]: { ...stored[key], canceled: true, canceledAt: Date.now() } });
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
