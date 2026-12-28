// Airins' history page can remove the query string after it has mounted
// the Vue route (and some builds add a trailing slash).  A missing query is
// safe here because the tab is created by the report worker for this exact
// mission immediately before capture; an explicit, different mission id is
// still rejected so a stale page can never be used silently.
export function airinsHistoryRouteMatches(url, missionId) {
  try {
    const parsed = new URL(url);
    if (parsed.origin !== 'https://aai.airins.cn' || parsed.pathname.replace(/\/+$/, '') !== '/sniff/HistoryCloud') return false;
    const pageMissionId = parsed.searchParams.get('missionId');
    return pageMissionId == null || pageMissionId === String(missionId);
  } catch {
    return false;
  }
}

export async function airinsMap(job) {
  // Runtime.evaluate serializes this function and executes it in the page.
  // Keep the route guard inside the serialized function; module-level helpers
  // are not available in that isolated execution context.
  const historyRouteMatches = (url, missionId) => {
    try {
      const parsed = new URL(url);
      if (parsed.origin !== 'https://aai.airins.cn' || parsed.pathname.replace(/\/+$/, '') !== '/sniff/HistoryCloud') return false;
      const pageMissionId = parsed.searchParams.get('missionId');
      return pageMissionId == null || pageMissionId === String(missionId);
    } catch {
      return false;
    }
  };
  if (!historyRouteMatches(location.href, job.missionId)) throw new Error('轨迹图航次不匹配');
  if (!Array.isArray(job.pm25Values) || !job.pm25Values.some(v => Number.isFinite(v) && v >= 0)) {
    throw new Error('缺少本航次 PM2.5 原始浓度，无法核对地图颜色');
  }
  const visible = el => el && el.getClientRects().length > 0
    && getComputedStyle(el).display !== 'none' && getComputedStyle(el).visibility !== 'hidden';
  const normal = text => (text || '').replace(/₂/g, '2').replace(/₅/g, '5').replace(/μ/g, 'µ').replace(/\s/g, '');
  const expected = 'PM2.5(µg/m³)';
  const deadline = Date.now() + 30000;
  const pause = () => new Promise(resolve => setTimeout(resolve, 250));
  async function wait(read, message, limit = 80) {
    for (let i = 0; i < limit && Date.now() < deadline; i++) {
      if (!historyRouteMatches(location.href, job.missionId)) throw new Error('轨迹图航次不匹配');
      const result = read();
      if (result) return result;
      await pause();
    }
    throw new Error(message);
  }
  const firstVisible = selector => [...document.querySelectorAll(selector)].find(visible);
  const busy = () => !!firstVisible('.rendering-mask,.el-loading-mask');
  const mainMap = () => firstVisible('canvas.mapboxgl-canvas');
  const title = () => [...document.querySelectorAll('.charts-box:not(.expand-charts) .top')]
    .find(el => visible(el) && normal(el.querySelector('.sensor-select')?.textContent) === expected);
  const selected = () => normal(firstVisible('.sensor-select-collection')?.textContent) === expected;
  const pointCloud = () => firstVisible('.flex-center-layer-mode')?.textContent.includes('点云');
  const preview = () => firstVisible('.image-preview-content img');
  const dialogOpen = () => preview() || firstVisible('.image-preview-dialog');
  async function closePreview() {
    if (!dialogOpen()) return;
    const close = firstVisible('.image-preview-dialog .cancel-button,.image-preview-close');
    if (!close) throw new Error('无法关闭可飞地图导出预览');
    close.click();
    await wait(() => !dialogOpen(), '可飞地图旧预览未关闭', 12);
  }

  function readLegend() {
    const legend = firstVisible('.bar-line');
    const labels = [...(legend?.querySelectorAll('.value') || [])].map(el => el.textContent.trim());
    if (labels.length !== 2 || labels.some(v => !v || !Number.isFinite(Number(v)))) return null;
    const [low, high] = labels.map(Number);
    if (high <= low) return null;
    const bar = legend.querySelector('.bar-line-item');
    const gradient = bar && getComputedStyle(bar).backgroundImage;
    const colors = [...(gradient || '').matchAll(/rgb\((\d+),\s*(\d+),\s*(\d+)\)/g)].map(m => m.slice(1).map(Number));
    if (colors.length < 2) return null;
    if (/linear-gradient\((?:270deg|to left),/.test(gradient)) colors.reverse();
    const last = colors.length - 1;
    const bins = new Set(job.pm25Values.filter(v => Number.isFinite(v) && v >= 0)
      .map(v => Math.max(0, Math.min(last, Math.floor((v - low) / (high - low) * last)))));
    return { labels, colors: [...bins].map(i => colors[i]) };
  }

  // Check only for painted PM points. The exported PNG composites markers and
  // antialiases the track differently, so exact pixel overlap is not meaningful.
  const probe = document.createElement('canvas');
  const ctx = probe.getContext('2d', { willReadFrequently: true });
  if (!ctx) throw new Error('无法核对可飞地图渲染');
  function paintedArea(image, legend) {
    const w = image.naturalWidth || image.width, h = image.naturalHeight || image.height;
    const scale = Math.min(1, 640 / Math.max(w, h));
    probe.width = Math.max(1, Math.round(w * scale));
    probe.height = Math.max(1, Math.round(h * scale));
    const { width, height } = probe;
    ctx.imageSmoothingEnabled = false;
    ctx.drawImage(image, 0, 0, width, height);
    if (image === mainMap()) {
      for (const overlay of image.parentElement.querySelectorAll('canvas.mapbox-overlay-canvas')) {
        if (!visible(overlay) || !overlay.width || !overlay.height) continue;
        const box = image.getBoundingClientRect(), rect = overlay.getBoundingClientRect();
        if (!box.width || !box.height) continue;
        ctx.globalAlpha = Number(getComputedStyle(overlay).opacity || 1);
        ctx.drawImage(overlay, (rect.left - box.left) * width / box.width,
          (rect.top - box.top) * height / box.height, rect.width * width / box.width, rect.height * height / box.height);
        ctx.globalAlpha = 1;
      }
    }
    const { data } = ctx.getImageData(0, 0, width, height);
    let count = 0, left = width, right = 0, top = height, bottom = 0;
    for (let i = 0; i < data.length; i += 4) {
      if (data[i + 3] < 128 || Math.max(data[i], data[i + 1], data[i + 2]) < 150) continue;
      if (!legend.colors.some(([r, g, b]) => Math.abs(r - data[i]) <= 45
        && Math.abs(g - data[i + 1]) <= 45 && Math.abs(b - data[i + 2]) <= 45)) continue;
      const x = (i / 4) % width, y = Math.floor(i / 4 / width);
      left = Math.min(left, x); right = Math.max(right, x);
      top = Math.min(top, y); bottom = Math.max(bottom, y);
      count++;
    }
    if (count < 4 || count === width * height) return null;
    return { left: left / width, right: (right + 1) / width, top: top / height, bottom: (bottom + 1) / height };
  }

  await closePreview();
  if (firstVisible('.history-charts-expand')) {
    firstVisible('button.charts-show-control-btn')?.click();
    await wait(() => !firstVisible('.history-charts-expand'), '可飞曲线面板未收起');
  }
  let lastError;
  for (let attempt = 0; attempt < 3 && Date.now() < deadline; attempt++) {
    try {
      // Vue can replace both the card and the canvas as the mission mounts.
      // Only click the header (the curve would recenter the map). Retry a lost
      // click after two idle seconds, leaving an already selected layer alone.
      let idle = 0, unselected = 0, previousMap;
      const { button, legend, area } = await wait(() => {
        const map = mainMap(), header = title();
        if (!map?.width || !map.height || !header || busy()) {
          idle = 0;
          return false;
        }
        if (!selected()) {
          idle = 0;
          if (unselected++ % 8 === 0) header.click();
          return false;
        }
        unselected = 0;
        const button = firstVisible('button.image-preview-control');
        if (map !== previousMap) { idle = 0; previousMap = map; }
        if (!pointCloud() || !button || button.disabled) {
          idle = 0;
          return false;
        }
        if (++idle < 6) return false;
        const legend = readLegend();
        const area = legend && paintedArea(map, legend);
        return area && { button, legend, area };
      }, '可飞 PM2.5 地图、点云图层或导出按钮未就绪');
      button.click();
      let previousSource;
      const img = await wait(() => {
        const el = preview();
        if (busy() || !el?.complete || !el.naturalWidth || !el.naturalHeight) {
          previousSource = undefined;
          return false;
        }
        if (previousSource === el.src) return el;
        previousSource = el.src;
        return false;
      }, '可飞导出图像未加载完成', 32);
      const { naturalWidth: width, naturalHeight: height, src: source } = img;
      if (!source.startsWith('data:image/png;base64,') || width < 200 || height < 200 || width * height > 20000000) {
        throw new Error('可飞导出图像格式或尺寸无效');
      }
      if (!selected() || !pointCloud()) throw new Error('可飞导出时地图已切换图层');
      const exported = paintedArea(img, legend);
      if (!exported) throw new Error('可飞导出预览尚未绘制本航次 PM2.5 点云');
      if (exported.left > area.right || exported.right < area.left || exported.top > area.bottom || exported.bottom < area.top) {
        throw new Error('可飞导出预览的点云位置与地图完全分离');
      }
      return { method: 'airins-pm25-card-export-v2', missionId: job.missionId, sourceChannel: 'ad_9', capturedAt: Date.now(),
        width, height, originalWidth: width, originalHeight: height, crop: { x: 0, y: 0, width, height },
        paddingRatio: 0.1, legendLabels: legend.labels, recoveryAttempt: attempt, originalDataUrl: source };
    } catch (error) {
      if (!historyRouteMatches(location.href, job.missionId)) throw error;
      lastError = error;
    } finally {
      await closePreview();
    }
  }
  throw lastError || new Error('可飞 PM2.5 地图导出超时');
}

// Keep the map out of the completion body so the chart and sampling rows
// retain their own transfer budget. Offsets count base64 characters.
export async function sendAirinsMap(map, sendChunk) {
  const { originalDataUrl, ...metadata } = map;
  const prefix = 'data:image/png;base64,';
  const length = originalDataUrl.length - prefix.length;
  if (!originalDataUrl.startsWith(prefix) || length <= 0 || length % 4 || length > 48_000_000) {
    throw new Error('可飞轨迹图原图无效或超过 36 MB');
  }
  const padding = originalDataUrl.endsWith('==') ? 2 : Number(originalDataUrl.endsWith('='));
  const byteLength = length / 4 * 3 - padding;
  const chunkSize = 4 * 1024 * 1024;
  for (let offset = 0; offset < length; offset += chunkSize) {
    await sendChunk(offset, originalDataUrl.slice(prefix.length + offset, prefix.length + offset + chunkSize));
  }
  return { ...metadata, byteLength };
}

export async function captureAirinsMap(debuggerApi, tabId, missionId, points) {
  const pm25Values = [...new Set(points.map(p => p.pm25).filter(v => Number.isFinite(v) && v >= 0))];
  const response=await debuggerApi.sendCommand({tabId},'Runtime.evaluate',{
    expression:`(${airinsMap.toString()})(${JSON.stringify({missionId, pm25Values})})`,awaitPromise:true,returnByValue:true});
  if(response.exceptionDetails || !response.result?.value)throw new Error(response.exceptionDetails?.exception?.description || '浓度轨迹图导出失败');
  return response.result.value;
}
