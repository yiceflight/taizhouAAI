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
  if (visible(document.querySelector('.history-charts-expand'))) {
    document.querySelector('button.charts-show-control-btn')?.click();
  }
  const title = await wait(() => {
    const matches = [...document.querySelectorAll('.charts-box:not(.expand-charts) .top')].filter(el =>
      visible(el) && normal(el.querySelector('.sensor-select span')?.textContent) === 'PM2.5');
    return matches.length === 1 && matches[0];
  }, '未找到可飞左侧 PM2.5 参数卡');
  const map = await wait(() => [...document.querySelectorAll('canvas.mapboxgl-canvas')]
    .find(el => visible(el) && el.width > 0 && el.height > 0), '可飞地图画布未就绪');
  const cardSelected = () => {
    // Airins highlights the primary map's active card with #23374d.
    const card = title.closest('.charts-box');
    // The site's inline selection marker survives browser theme overrides.
    const color = normal(card.style.backgroundColor || getComputedStyle(card).backgroundColor);
    return visible(title) && (color === 'rgb(35,55,77)' || color === '#23374d')
      && normal(title.querySelector('.sensor-select')?.textContent) === expected;
  };
  const mapMetric = () => normal([...document.querySelectorAll('.sensor-select-collection')].find(visible)?.textContent);
  const isBusy = () => [...document.querySelectorAll('.rendering-mask,.el-loading-mask')].some(visible);
  const pointCloud = () => [...document.querySelectorAll('.flex-center-layer-mode')].find(visible)?.textContent.includes('点云');
  function readLegend() {
    const legend = [...document.querySelectorAll('.bar-line')].find(visible);
    const bar = legend?.querySelector('.bar-line-item');
    const gradient = bar && getComputedStyle(bar).backgroundImage;
    const stops = [...(gradient || '').matchAll(/rgb\((\d+),\s*(\d+),\s*(\d+)\)/g)];
    const labels = [...(legend?.querySelectorAll('.value') || [])].map(el => el.textContent.trim());
    if (stops.length < 2 || labels.length !== 2 || labels.some(value => !value || !Number.isFinite(Number(value)))
      || Number(labels[1]) <= Number(labels[0])) return null;
    // The platform CSS lists its discrete colors right-to-left (270deg).
    const colors = stops.map(match => match.slice(1).map(Number));
    if (/linear-gradient\((?:270deg|to left),/.test(gradient)) colors.reverse();
    else if (!/linear-gradient\((?:90deg|to right),/.test(gradient)) return null;
    return { colors, labels };
  }
  // Sample the same main map and optional independent overlay canvases that
  // Airins composites for its preview. Avoid PNG encoding full-size WebGL
  // canvases on each poll. Legend pixels are evidence of a painted layer;
  // they are never used to crop or reconstruct the route.
  const probe = document.createElement('canvas');
  const scale = Math.min(1, 640 / Math.max(map.width, map.height));
  probe.width = Math.max(1, Math.round(map.width * scale));
  probe.height = Math.max(1, Math.round(map.height * scale));
  const ctx = probe.getContext('2d', { willReadFrequently: true });
  if (!ctx) throw new Error('无法核对可飞地图渲染');
  ctx.imageSmoothingEnabled = false;
  // Anti-aliasing and opacity blend point colors with the satellite imagery.
  // Compare saturated hue bands, not the unblended RGB of a legend swatch.
  function hueBand(r, g, b) {
    const top = Math.max(r, g, b), spread = top - Math.min(r, g, b);
    if (top < 130 || spread < 75) return -1;
    const hue = top === r ? (g - b) / spread : top === g ? 2 + (b - r) / spread : 4 + (r - g) / spread;
    return (Math.round(hue * 6) + 36) % 36;
  }
  const nearby = band => [(band + 35) % 36, band, (band + 1) % 36];
  const swatchKey = (r, g, b) => ((r >> 3) << 10) | ((g >> 3) << 5) | (b >> 3);
  // A satellite basemap may contain many brown roofs, fields and map icons
  // with the same hue as a point color. Prefer connected painted samples
  // that also match the legend's RGB, including routes crossing tile edges.
  function connectedSwatches(candidates, pixels) {
    const counts = new Map();
    let size = 0;
    const width = probe.width, minSpan = Math.max(8, Math.ceil(Math.min(width, probe.height) * 0.025));
    for (const start of candidates) {
      const component = [start];
      candidates.delete(start);
      let minX = width, maxX = 0, minY = probe.height, maxY = 0;
      for (let j = 0; j < component.length; j++) {
        const pos = component[j], x = pos % width, y = Math.floor(pos / width);
        minX = Math.min(minX, x); maxX = Math.max(maxX, x);
        minY = Math.min(minY, y); maxY = Math.max(maxY, y);
        for (let dy = -1; dy <= 1; dy++) {
          for (let dx = Math.max(-1, -x); dx <= Math.min(1, width - 1 - x); dx++) {
            const next = pos + dy * width + dx;
            if (candidates.delete(next)) component.push(next);
          }
        }
      }
      if (component.length < minSpan || Math.max(maxX - minX, maxY - minY) + 1 < minSpan) continue;
      for (const pos of component) {
        const key = pixels.get(pos * 4);
        counts.set(key, (counts.get(key) || 0) + 1);
      }
      size += component.length;
    }
    return { size, counts };
  }
  function readFrame(image, colors) {
    ctx.clearRect(0, 0, probe.width, probe.height);
    ctx.drawImage(image, 0, 0, probe.width, probe.height);
    if (image === map) {
      for (const overlay of map.parentElement.querySelectorAll('canvas.mapbox-overlay-canvas')) {
        if (!visible(overlay) || !overlay.width || !overlay.height) continue;
        const box = map.getBoundingClientRect(), rect = overlay.getBoundingClientRect();
        if (!box.width || !box.height) continue;
        ctx.globalAlpha = Number(getComputedStyle(overlay).opacity || 1);
        ctx.drawImage(overlay, (rect.left - box.left) * probe.width / box.width,
          (rect.top - box.top) * probe.height / box.height, rect.width * probe.width / box.width, rect.height * probe.height / box.height);
        ctx.globalAlpha = 1;
      }
    }
    const keys = new Set(colors.flatMap(rgb => nearby(hueBand(...rgb))));
    const swatches = new Set(colors.map(rgb => swatchKey(...rgb)));
    const { data } = ctx.getImageData(0, 0, probe.width, probe.height);
    const pixels = new Map(), counts = new Map(), candidates = new Set();
    let hash = 2166136261;
    for (let i = 0; i < data.length; i += 4) {
      if (data[i + 3] < 128) continue;
      const key = hueBand(data[i], data[i + 1], data[i + 2]);
      if (!keys.has(key)) continue;
      pixels.set(i, key);
      counts.set(key, (counts.get(key) || 0) + 1);
      if (swatches.has(swatchKey(data[i], data[i + 1], data[i + 2]))) candidates.add(i / 4);
      hash = Math.imul(hash ^ i, 16777619) ^ key;
    }
    const minimum = Math.max(4, probe.width * probe.height * 0.0002);
    if (pixels.size < minimum || pixels.size >= data.length / 4) return null;
    const exact = connectedSwatches(candidates, pixels);
    // Thin, translucent or antialiased tracks can lack exact swatches.
    const track = exact.size >= minimum ? exact : { size: pixels.size, counts };
    return { hash, pixels, track };
  }
  function verifyConcentrations(frame, legend) {
    const [low, high] = legend.labels.map(Number);
    const last = legend.colors.length - 1;
    // Airins point-cloud LINE mode floors the normalized value to a discrete
    // color stop and clamps concentrations outside the displayed range.
    const expectedKeys = new Set();
    for (const value of job.pm25Values) {
      if (!Number.isFinite(value) || value < 0) continue;
      const bin = Math.max(0, Math.min(last, Math.floor((value - low) / (high - low) * last)));
      expectedKeys.add(hueBand(...legend.colors[bin]));
    }
    const supported = new Set([...expectedKeys].flatMap(nearby));
    let matchingPixels = 0;
    for (const [key, count] of frame.track.counts) {
      if (supported.has(key)) matchingPixels += count;
    }
    // Some basemap symbols and blended edge pixels can share a legend color.
    return { plausible: matchingPixels >= Math.max(4, frame.track.size * 0.75),
      singleColor: expectedKeys.size === 1,
      multipleSourceColors: [...expectedKeys].filter(band =>
        nearby(band).some(key => (frame.track.counts.get(key) || 0) >= Math.max(4, frame.track.size * 0.01))).length > 1 };
  }
  function sameFrame(a, b) {
    if (!a || !b) return false;
    let shared = 0;
    for (const [i, color] of a.pixels) if (b.pixels.get(i) === color) shared++;
    // The preview additionally paints DOM markers. Allow limited occlusion.
    return shared >= Math.max(a.pixels.size, b.pixels.size) * 0.9;
  }
  const oldLegend = readLegend();
  const before = oldLegend && readFrame(map, oldLegend.colors);
  const alreadySelected = cardSelected() && mapMetric() === expected;
  title.click(); // Bubble to the left card, without locking a sample on its curve.
  await wait(() => cardSelected() && mapMetric() === expected, '可飞左侧参数卡与主地图未同时选中 PM2.5 质量浓度');
  const preview = () => [...document.querySelectorAll('.image-preview-content img')].find(visible);
  async function closePreview() {
    if (!preview() && ![...document.querySelectorAll('.image-preview-dialog')].some(visible)) return;
    const close = [...document.querySelectorAll('.image-preview-dialog .cancel-button,.image-preview-close')].find(visible);
    if (!close) throw new Error('无法关闭可飞地图导出预览');
    close.click();
    await wait(() => !preview(), '可飞地图旧预览未关闭', 8);
  }
  const ready = () => cardSelected() && mapMetric() === expected && pointCloud() && !isBusy();
  let lastError;
  for (let attempt = 0; attempt < 3 && Date.now() < deadline; attempt++) {
    await closePreview();
    let previous, stable = 0;
    const paint = await wait(() => {
      const legend = ready() && readLegend();
      const frame = legend && readFrame(map, legend.colors);
      const evidence = frame && verifyConcentrations(frame, legend);
      const unchanged = before && frame && before.hash === frame.hash;
      // A motionless old layer can outlive both the selected label and card.
      // Equal pictures are legitimate when both channels have the same shade.
      if (!evidence?.plausible || (unchanged && !evidence.singleColor && (!alreadySelected || !evidence.multipleSourceColors))) {
        previous = undefined;
        stable = 0;
        return false;
      }
      stable = previous === frame.hash ? stable + 1 : 0;
      previous = frame.hash;
      return stable >= 5 && { frame, legend };
    }, '未核实可飞 PM2.5 浓度点云已重新渲染，请检查图层后重试');
    try {
      const button = [...document.querySelectorAll('button.image-preview-control')].find(visible);
      if (!button || button.disabled) throw new Error('可飞图像导出按钮不可用');
      button.click();
      const img = await wait(() => {
        const el = preview();
        return el?.complete && el.naturalWidth > 0 && el;
      }, '可飞导出图像未加载完成', 12);
      const { naturalWidth: width, naturalHeight: height, src: source } = img;
      if (!source.startsWith('data:image/png;base64,') || width < 200 || height < 200 || width * height > 20000000) {
        throw new Error('可飞导出图像格式或尺寸无效');
      }
      const exportedFrame = readFrame(img, paint.legend.colors);
      if (!ready() || !sameFrame(paint.frame, exportedFrame) || !verifyConcentrations(exportedFrame, paint.legend).plausible) {
        throw new Error('可飞导出预览与当前 PM2.5 点云渲染不一致');
      }
      return { method: 'airins-pm25-card-export-v2', missionId: job.missionId, sourceChannel: 'ad_9', capturedAt: Date.now(),
        width, height, originalWidth: width, originalHeight: height, crop: { x: 0, y: 0, width, height },
        paddingRatio: 0.1, legendLabels: paint.legend.labels, recoveryAttempt: attempt, originalDataUrl: source };
    } catch (error) {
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
