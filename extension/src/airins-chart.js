// Runs only in a report-owned HistoryCloud tab opened for one mission.
// Use the site's rendered chart, never redraw samples or read application stores.
export async function airinsChart(job) {
  if (location.origin !== 'https://aai.airins.cn' || location.pathname.replace(/\/+$/, '') !== '/sniff/HistoryCloud') throw new Error('可飞图表页面不匹配');
  const visible = el => !!el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden' && getComputedStyle(el).display !== 'none';
  const first = (selector, root = document) => [...root.querySelectorAll(selector)].find(visible);
  const normalize = text => (text || '').normalize('NFKC').replace(/\s/g, '');
  const busy = () => first('.rendering-mask,.el-loading-mask,.image-preview-dialog');
  const pause = () => new Promise(resolve => setTimeout(resolve, 250));
  const missingCanvas = '可飞 PM2.5 曲线画布尚未加载';
  // The expanded chart is mounted separately from the map's parameter cards.
  // Vue can replace its selector and canvas as the selected channel changes.
  function readPanel() {
    const panel = first('.charts-expand-right');
    const selector = panel && first('.param-check', panel);
    const metric = normalize(selector?.textContent);
    const unit = panel && first('.unit-check', panel);
    const chart = panel && first('.history-charts-expand', panel);
    let pending;
    if (!panel) pending = '可飞曲线面板尚未展开';
    else if (!metric || metric === 'N/A') pending = '可飞曲线参数尚未加载';
    else if (metric !== 'PM2.5') pending = '可飞当前图表不是 PM2.5，当前参数为 ' + metric;
    else if (!unit) pending = '可飞 PM2.5 曲线单位尚未加载';
    else if (normalize(unit.textContent).replace(/[()]/g, '') !== 'μg/m3') pending = '可飞 PM2.5 曲线单位不匹配，当前为 ' + unit.textContent.trim();
    else if (!chart || !first('canvas', chart)) pending = missingCanvas;
    return { panel, selector, metric, chart, pending };
  }
  if (job.phase === 'prepare') {
    let reason, nextClick = 0, missingTicks = 0;
    for (let tick = 0; tick < (job.resized ? 48 : 80); tick++, await pause()) {
      if (busy()) { missingTicks = 0; reason = '可飞地图预览或加载遮罩尚未关闭'; continue; }
      const { panel, selector, metric, pending } = readPanel();
      reason = pending;
      missingTicks = pending === missingCanvas ? missingTicks + 1 : 0;
      if (!panel) {
        const toggle = first('button.charts-show-control-btn');
        if (tick >= nextClick && toggle && !toggle.disabled && !toggle.matches('.active,.disabled-btn') && first('.history-charts canvas')) {
          toggle.click();
          nextClick = tick + 8;
        }
        continue;
      }
      const dismiss = first('.chart-keyboard-guide__dismiss');
      if (dismiss) { dismiss.click(); reason = '可飞曲线操作提示尚未关闭'; continue; }
      if (!pending) return { prepared: true };
      // A narrow viewport can prevent mounting the canvas altogether, before
      // the normal screenshot bounds check has a chance to run.
      if (missingTicks >= 8 && !job.resized) return { needsReflow: true };
      if (!metric || metric === 'N/A' || metric === 'PM2.5') continue;
      const menu = document.getElementById(selector.getAttribute('aria-controls')) || first('.extend-chart-sensor-dropdown');
      const item = [...(menu?.querySelectorAll('[role="menuitem"]') || [])].find(el => visible(el) && normalize(el.textContent) === 'PM2.5');
      if (item) {
        item.click();
        nextClick = tick + 8;
      } else if (tick >= nextClick && selector.getAttribute('aria-expanded') !== 'true') {
        selector.click();
        nextClick = tick + 8;
      }
    }
    if (!job.allowMissingCanvas || !job.resized || reason !== missingCanvas || missingTicks < 8) throw new Error(reason);
  }
  const { panel, chart, pending } = readPanel();
  const noCanvas = job.phase === 'prepare' && pending === missingCanvas;
  if (pending && !noCanvas) throw new Error(pending);
  const times = [...panel.querySelectorAll('.charts-info .time span')].map(el => Date.parse(el.textContent.trim().replace(' ', 'T') + '+08:00'));
  const countRow = [...(panel.closest('.charts-expand') || document).querySelectorAll('.task-info-item')].find(el => visible(el) && el.querySelector('.item-label')?.textContent.trim() === '数据量');
  const count = Number(countRow?.querySelector('.item-val')?.textContent.replace(/,/g, '').trim());
  const extrema = [...panel.querySelectorAll('.charts-info > span')].map(el => Number(el.textContent.trim() || NaN));
  if (times.length !== 2 || times[0] !== job.startTime || times[1] !== job.endTime || count !== job.pointCount
      || extrema.length !== 2 || !extrema.every(Number.isFinite) || Math.abs(extrema[0] - job.maximum) > 0.11 || Math.abs(extrema[1] - job.minimum) > 0.11) {
    throw new Error('可飞图表时段、点数或浓度与本航次原始采样不一致');
  }
  if (first('.chart-keyboard-guide')) throw new Error('可飞曲线操作提示尚未关闭');
  if (document.fonts?.status === 'loading' || busy()) throw new Error('可飞图表仍在加载');
  if (noCanvas) return { verifiedWithoutCanvas: true };
  const box = panel.getBoundingClientRect();
  if (box.width < 500 || box.height < 150 || box.left < 0 || box.top < 0 || box.right > innerWidth + 1 || box.bottom > innerHeight + 1) throw new Error('可飞曲线显示区域不完整，请放大浏览器窗口');
  const clip = {x: Math.floor(box.left + scrollX), y: Math.floor(box.top + scrollY), width: Math.floor(box.width), height: Math.floor(box.height), scale: 1};
  const canvases = [...chart.querySelectorAll('canvas')].filter(visible);
  if (!canvases.length || canvases.some(c => !c.width || !c.height)) throw new Error('可飞曲线画布为空');
  const signature = JSON.stringify([clip, panel.textContent, count, ...canvases.map(c => c.toDataURL('image/png'))]);
  return {clip, signature};
}

export async function captureAirinsChart(debuggerApi, tabId, air, {allowMissingCanvas = false} = {}) {
  const times = air.points.map(p => p.time), values = air.points.map(p => p.pm25).filter(v => Number.isFinite(v));
  if (!values.length) throw new Error('可飞 PM2.5 无有效数值，无法核对图表');
  const expected = {missionId: air.missionId, startTime: Math.min(...times), endTime: Math.max(...times), pointCount: times.length,
    maximum: Math.max(...values), minimum: Math.min(...values)};
  const deadline = Date.now() + 35000;
  const command = async (method, params, cleanup = false) => {
    const remaining = cleanup ? 2000 : Math.min(30000, deadline - Date.now());
    if (remaining <= 0) throw new Error('可飞图表截图超时');
    let timer;
    try { return await Promise.race([
      debuggerApi.sendCommand({tabId}, method, params),
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('可飞图表截图超时')), remaining); }),
    ]); } finally { clearTimeout(timer); }
  };
  let resized = false;
  const reflow = async () => {
    resized = true;
    await command('Emulation.setDeviceMetricsOverride', {width: 1600, height: 900, deviceScaleFactor: 1, mobile: false});
  };
  const inspect = async phase => {
    const response = await command('Runtime.evaluate', {expression: `(${airinsChart.toString()})(${JSON.stringify({...expected, phase, resized, allowMissingCanvas})})`, awaitPromise:true, returnByValue:true});
    if (response.exceptionDetails || !response.result?.value) throw new Error(response.exceptionDetails?.exception?.description || '可飞图表读取失败');
    return response.result.value;
  };
  // Chrome can suspend painting in a hidden tab. The platform's expanded
  // chart is only painted while the renderer is visible, so a background tab
  // leaves an unpainted panel even though CDP can evaluate and screenshot it.
  // This tab was created by the extension for this read; briefly activate it
  // so the operator's work tab is never navigated, then restore their tab.
  // Worker-side tab updates are bounded: a suspended Chrome service can leave
  // an awaited call hanging and would otherwise consume the whole capture.
  const tabsCall = promise => Promise.race([promise, new Promise(resolve => setTimeout(() => resolve(null), 2500))]).catch(() => null);
  let previous;
  const focus = async () => {
    const tabsApi = globalThis.chrome?.tabs;
    if (!tabsApi) return;
    const tab = await tabsCall(tabsApi.get(tabId));
    if (!tab) return;
    const current = await tabsCall(tabsApi.query({active:true,windowId:tab.windowId}));
    previous = (current || []).find(old => old.id !== tabId) || previous;
    if (!tab.active) await tabsCall(tabsApi.update(tabId, {active:true}));
  };
  const restore = async () => {
    const tabsApi = globalThis.chrome?.tabs;
    if (!tabsApi || !previous) return;
    const old = await tabsCall(tabsApi.get(previous.id));
    if (old) await tabsCall(tabsApi.update(old.id, {active:true}));
  };
  const prepare = async () => {
    let state = await inspect('prepare');
    if (state.needsReflow && !resized) {
      await reflow();
      state = await inspect('prepare');
    }
    if (allowMissingCanvas && resized && state.verifiedWithoutCanvas) {
      return {...expected, method:'airins-verified-no-canvas', sourceChannel:'ad_9', capturedAt:Date.now(), width:0, height:0, dataUrl:''};
    }
  };
  await focus();
  try {
    await command('Emulation.setFocusEmulationEnabled', {enabled:true});
    const verified = await prepare();
    if (verified) return verified;
    let plan, last, stable = 0, lastError, reselected = false;
    for (let i = 0; i < 48 && Date.now() < deadline; i++) {
      await new Promise(resolve => setTimeout(resolve, 250));
      try {
        const next = await inspect('inspect');
        stable = next.signature === last ? stable + 1 : 0;
        last = next.signature;
        lastError = null;
        if (stable >= 2) { plan = next; break; }
      } catch (e) {
        lastError = e; last = null; stable = 0;
        // The site's fixed-width sidebar can leave less than 500px for the
        // curve. Resize only this disposable tab and let the chart reflow.
        if (/显示区域不完整/.test(e.message) && !resized) {
          await reflow();
        } else if (/面板尚未展开|当前参数为|操作提示|曲线画布尚未加载/.test(e.message) && !reselected) {
          reselected = true;
          const verified = await prepare();
          if (verified) return verified;
        }
      }
    }
    if (!plan) throw lastError || new Error('可飞曲线尚未稳定');
    const {data} = await command('Page.captureScreenshot', {format:'png', fromSurface:true, captureBeyondViewport:true, clip:plan.clip});
    if (!data || data.length > 16000000) throw new Error('可飞曲线截图为空或超过12 MB');
    const header = Uint8Array.from(atob(data.slice(0,32)), c => c.charCodeAt(0));
    const view = new DataView(header.buffer);
    if (header.length !== 24 || view.getUint32(0) !== 0x89504e47 || view.getUint32(12) !== 0x49484452) throw new Error('可飞截图不是有效PNG');
    const width = view.getUint32(16), height = view.getUint32(20);
    if (width < 500 || height < 150 || width * height > 20000000 || Math.abs(width - height * plan.clip.width / plan.clip.height) > 3) throw new Error('可飞截图尺寸不符');
    if ((await inspect('inspect')).signature !== plan.signature) throw new Error('可飞曲线在截图期间发生变化');
    return {...expected, method:'airins-page-screenshot', sourceChannel:'ad_9', capturedAt:Date.now(), width, height, dataUrl:`data:image/png;base64,${data}`};
  } finally {
    if (resized) await command('Emulation.clearDeviceMetricsOverride', {}, true).catch(() => {});
    await command('Emulation.setFocusEmulationEnabled', {enabled:false}, true).catch(() => {});
    await restore();
  }
}
