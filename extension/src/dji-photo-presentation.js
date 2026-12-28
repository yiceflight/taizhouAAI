import { withReadFocus } from './background-read.js';

// Serialized into the report-owned media tab. Read only the displayed photo
// and its annotation layers; never infer temperature from image colours.
export async function djiPhotoPresentation(job) {
  const marker = 'data-taizhou-photo-capture';
  if (job.phase === 'restore') {
    for (const el of document.querySelectorAll(`[${marker}]`)) {
      const saved = JSON.parse(el.getAttribute(marker));
      if (saved.id !== job.captureId) continue;
      if (saved.style === null) el.removeAttribute('style');
      else el.setAttribute('style', saved.style);
      el.removeAttribute(marker);
    }
    return null;
  }
  const visible = el => {
    if (!el || !el.getClientRects().length) return false;
    for (let node = el; node; node = node.parentElement) {
      const style = getComputedStyle(node);
      if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse' || Number(style.opacity) === 0) return false;
    }
    return true;
  };
  const stem = job.name.replace(/\.(jpe?g|png)$/i, '');
  // FlightHub renders spherical photos in krpano, not its flat photo viewer.
  // The camera original covers the entire sphere. A viewport screenshot would
  // preserve only the current heading and discard most of the image.
  const panoramas = [...document.querySelectorAll('.show-area .krpano-wrapper')].filter(visible);
  if (panoramas.length) {
    const area = panoramas[0].closest('.show-area');
    const columns = [...area.querySelectorAll('.detail-desc .column')];
    const field = label => {
      const matches = columns.filter(column => column.querySelector('.name')?.textContent.trim() === label);
      return matches.length === 1 ? matches[0].querySelector('.desc')?.textContent.trim() : null;
    };
    const size = field('照片分辨率')?.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
    if (panoramas.length !== 1 || !visible(panoramas[0].querySelector('canvas'))
        || field('照片名称')?.replace(/\.(jpe?g|png)$/i, '') !== stem
        || !/^全景图(?:_|$)/.test(field('媒体类型') || '')
        || !size || Number(size[1]) !== job.width || Number(size[2]) !== job.height) {
      throw new Error('司空全景预览与当前文件或原图尺寸不匹配');
    }
    const rows = area.querySelectorAll('.detail-desc-tag-row');
    if (rows.length !== 1 || rows[0].children.length || rows[0].textContent.trim()
        || [...area.querySelectorAll('.ant-spin-spinning')].some(visible)) {
      throw new Error('全景图标注尚未核实为空，无法仅使用原图');
    }
    return {method:'dji-panorama-original-v1', width:job.width, height:job.height,
      annotationCount:0, labels:[], signature:JSON.stringify([stem, size[1], size[2], 'panorama-no-tags'])};
  }
  const candidates = [...document.querySelectorAll('.photo-wrapper')].filter(el => visible(el)
    && el.closest('.detail-content')?.querySelector('.photo-name')?.textContent.trim() === stem);
  if (candidates.length !== 1) throw new Error('司空照片预览尚未与当前文件对应，未保存缺少标注的图片');
  const photo = candidates[0], detail = photo.closest('.detail-content');
  if (document.fonts?.status === 'loading' || [...detail.querySelectorAll('.ant-spin-spinning')].some(visible)) throw new Error('司空照片或标注仍在加载');
  const img = photo.querySelector('.viewer-canvas > img');
  const doodles = photo.querySelector('.doodle-list-container');
  if (!visible(img) || !img.complete || !img.naturalWidth || !doodles) throw new Error('司空照片或标注图层尚未加载完成');
  if (img.naturalWidth !== job.width || img.naturalHeight !== job.height) throw new Error('司空预览不是本张完整尺寸照片，未保存不完整标注图');
  const rect = img.getBoundingClientRect(), frame = photo.getBoundingClientRect();
  const inside = (a, b) => a.left >= b.left - 1 && a.top >= b.top - 1 && a.right <= b.right + 1 && a.bottom <= b.bottom + 1;
  if (rect.width <= 0 || rect.height <= 0 || !inside(rect, frame)
      || !inside(rect, {left: 0, top: 0, right: innerWidth, bottom: innerHeight})
      || Math.abs(rect.width / rect.height - job.width / job.height) > 0.002) {
    throw new Error('司空照片被缩放、旋转或裁切，请恢复完整照片后重试');
  }
  const layers = [doodles, photo.querySelector('.hotspot-wrapper')].filter(Boolean);
  const marks = [...doodles.children].filter(visible);
  const tagRow = detail.parentElement?.querySelector('.detail-desc-tag-row');
  const expectedText = tagRow?.querySelector('.tag-sum')?.textContent.trim();
  // FlightHub renders an empty, mounted tag row for zero tags (no "0" badge).
  // A missing row or an unrecognized nonempty row is still an unknown count.
  const emptyRow = tagRow && tagRow.children.length === 0 && !tagRow.textContent.trim();
  const expected = expectedText && /^\d+$/.test(expectedText) ? Number(expectedText) : emptyRow ? 0 : null;
  if (expected === null) throw new Error('尚未取得司空标注数量，无法确认标注完整性');
  if (marks.length !== expected || marks.length !== doodles.children.length) throw new Error('司空标注数量与页面记录不一致，请等待全部标注显示后重试');
  if (!visible(doodles)) throw new Error('司空标注被隐藏，未保存缺少标注的图片');
  const hotspots = [...(layers[1]?.querySelector('.uranus-hot-spot-container-wrapper')?.children ?? [])].filter(visible);
  if (hotspots.length !== (layers[1]?.querySelector('.uranus-hot-spot-container-wrapper')?.children.length ?? 0)) throw new Error('司空热点标注被隐藏，未保存缺少标注的图片');
  const annotationCount = marks.length + hotspots.length;
  if (annotationCount > 1000) throw new Error('单张照片标注超过 1000 项');
  const labels = [...doodles.querySelectorAll('.text'), ...hotspots].filter(visible)
    .map(el => el.textContent.trim()).filter(Boolean);
  // Measure painted content rather than the 24px point-icon layout box that
  // surrounds FlightHub's 16px SVG. Ignore empty SVG/canvas layout boxes.
  const painted = [];
  for (const layer of layers) for (const el of layer.querySelectorAll('.text, .point-icon, svg, canvas')) {
    if (!visible(el) || (el.matches('.point-icon') && el.querySelector('svg,canvas'))) continue;
    const box = el.getBoundingClientRect();
    if (box.width > 0 && box.height > 0) painted.push(box);
  }
  const density = job.width / rect.width;
  const padding = {left: 0, top: 0, right: 0, bottom: 0};
  for (const box of painted) {
    // Leave room for the site's white text outline and SVG edge antialiasing.
    padding.left = Math.max(padding.left, Math.ceil((rect.left - box.left + 2) * density));
    padding.top = Math.max(padding.top, Math.ceil((rect.top - box.top + 2) * density));
    padding.right = Math.max(padding.right, Math.ceil((box.right - rect.right + 2) * density));
    padding.bottom = Math.max(padding.bottom, Math.ceil((box.bottom - rect.bottom + 2) * density));
  }
  const geometry = job.phase === 'capture-inspect' ? job.captureGeometry : {
    width: job.width + padding.left + padding.right, height: job.height + padding.top + padding.bottom,
    imageRect: {x: padding.left, y: padding.top, width: job.width, height: job.height},
  };
  if (!geometry || geometry.width > job.width * 3 || geometry.height > job.height * 3
      || geometry.width * geometry.height > 100000000) throw new Error('照片标注范围异常，无法完整合成');
  // Keep CSS bounds independent of the output pixel ratio.
  const clip = {x: rect.x + scrollX - geometry.imageRect.x / density,
    y: rect.y + scrollY - geometry.imageRect.y / density,
    width: geometry.width / density, height: geometry.height / density, scale: 1};
  if (job.phase === 'capture-inspect') {
    // DOM transforms can yield -1e-14 at an edge that is mathematically zero.
    if (clip.x < 0 && clip.x > -0.001) clip.x = 0;
    if (clip.y < 0 && clip.y > -0.001) clip.y = 0;
    const area = {left: clip.x - scrollX, top: clip.y - scrollY,
      right: clip.x - scrollX + clip.width, bottom: clip.y - scrollY + clip.height};
    if (!inside(area, {left: 0, top: 0, right: innerWidth, bottom: innerHeight})
        || painted.some(box => !inside(box, area))) throw new Error('标注画面未完整进入合成区域，请重试');
  }
  const elements = layers.flatMap(layer => [layer, ...layer.querySelectorAll('*')]);
  // Test points in original-image coordinates. Moving or scaling the entire
  // viewer is harmless, moving a temperature point relative to the photo isn't.
  const points = [...doodles.querySelectorAll('.point-icon'), ...hotspots].filter(visible).map(el => {
    const box = (el.querySelector('svg,canvas') || el).getBoundingClientRect();
    return [(box.left + box.width / 2 - rect.left) * density,
      (box.top + box.height / 2 - rect.top) * job.height / rect.height];
  });
  if (job.points && (points.length !== job.points.length || points.some((point, i) =>
    point.some((value, axis) => Math.abs(value - job.points[i][axis]) > 0.5)))) {
    throw new Error('司空标注点在原图上的位置已改变，请核对后重试');
  }
  const appearance = elements.map(el => {
    const style = getComputedStyle(el), box = el.getBoundingClientRect();
    return [box.x, box.y, box.width, box.height, style.display, style.visibility, style.opacity, style.color,
      style.fill, style.stroke, style.strokeWidth, style.background, style.font, style.textShadow, style.transform,
      style.filter, style.clipPath, style.overflow, style.zIndex];
  });
  // Render bookkeeping (data-* and attribute order) can change on repaint.
  // Keep the tree, text, SVG paths/references and computed visual properties.
  const markup = elements.map(el => [el.tagName, el.children.length, el.textContent,
    [...el.attributes].filter(a => !a.name.startsWith('data-')).map(a => [a.name, a.value]).sort()]);
  const digest = async value => {
    const bytes = new TextEncoder().encode(JSON.stringify(value));
    return [...new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))]
      .map(v => v.toString(16).padStart(2, '0')).join('');
  };
  const [source, annotations, structure, layout] = await Promise.all([
    digest([stem, img.currentSrc || img.src, job.width, job.height]),
    digest([expected, annotationCount, labels, elements.filter(el => el.matches('path,polyline,polygon,use'))
      .map(el => [el.tagName, el.getAttribute('d'), el.getAttribute('points'), el.getAttribute('href'), el.getAttribute('xlink:href')])]),
    digest(markup), digest([clip, appearance]),
  ]);
  const identity = source + annotations;
  const signature = identity + structure + layout;
  if (job.identity && job.identity !== identity) {
    throw new Error(job.identity.startsWith(source) ? '司空标注数量、文字或图形已改变，请核对后重试' : '司空预览照片来源已改变，请重新匹配');
  }
  if (job.signature && job.signature !== signature) {
    return {unstable: true, identity, reason: job.signature.startsWith(identity + structure) ? '位置或样式' : '图层结构'};
  }
  if (job.phase === 'prepare') {
    // A delayed digest may complete after the worker has already restored the page.
    if (Date.now() >= job.phaseDeadline) throw new Error('标注准备已过期');
    if (!/^[a-f0-9-]{36}$/.test(job.captureId)) throw new Error('照片合成任务编号无效');
    const saveStyle = el => {
      if (!el.hasAttribute(marker)) el.setAttribute(marker, JSON.stringify({id: job.captureId, style: el.getAttribute('style')}));
    };
    const hide = el => {
      if (!visible(el)) return;
      // FlightHub keeps #ai-point in a zero-size SVG sprite under <body>.
      // Hiding that resource also hides every visible <use> of its symbols.
      const box = el.getBoundingClientRect();
      if (box.width === 0 && box.height === 0 && el.querySelector('symbol,defs')) return;
      saveStyle(el);
      el.style.setProperty('visibility', 'hidden', 'important');
    };
    // Keep layout and the site's own SVG/text rendering unchanged. Hide only
    // surrounding UI (including banners that can cover the photo's top edge).
    for (let node = photo; node && node !== document.body; node = node.parentElement) {
      for (const sibling of node.parentElement?.children ?? []) if (sibling !== node) hide(sibling);
    }
    for (const el of photo.children) if (!el.matches('.viewer-js-container,.doodle-list-container,.hotspot-wrapper')) hide(el);
    for (const el of photo.querySelectorAll('.viewer-footer,.viewer-tooltip,.viewer-button')) hide(el);
    if (geometry.width !== job.width || geometry.height !== job.height) {
      // Uniformly fit the entire photo + annotations into the existing frame.
      // Only local presentation styles change: no reparenting, DOM cloning or
      // changes to the site's saved annotations. Original pixel density is
      // restored by the worker's screenshot scale.
      const scale = Math.min(1, frame.width / clip.width, frame.height / clip.height);
      const x = (frame.width - clip.width * scale) / 2 - (clip.x - scrollX - frame.left) * scale;
      const y = (frame.height - clip.height * scale) / 2 - (clip.y - scrollY - frame.top) * scale;
      saveStyle(photo);
      photo.style.setProperty('transition', 'none', 'important');
      photo.style.setProperty('transform-origin', '0 0', 'important');
      photo.style.setProperty('transform', `translate(${x}px, ${y}px) scale(${scale})`, 'important');
      for (const el of [photo, ...layers]) {
        saveStyle(el);
        el.style.setProperty('overflow', 'visible', 'important');
      }
    }
    const captured = await djiPhotoPresentation({...job, phase: 'capture-inspect', identity, points: job.points ?? points, signature: null, captureGeometry: geometry});
    return {...captured, sourceSignature: signature};
  }
  return {method: 'dji-viewer-capture-v2', ...geometry, annotationCount, labels, clip, points, identity, signature,
    pixelRatio: globalThis.devicePixelRatio || 1};
}

// The renderer reports a scale hint, but only the PNG dimensions are authoritative.
// A timeout rejects the wait, not the CDP command. Never reuse a late result.
const captureStages = {
  inspect: ['重新测量', 12000], prepare: ['准备标注图层', 15000],
  screenshot: ['截取标注画面', 35000], recalibrate: ['按实测比例重拍', 35000],
  normalize: ['校正像素尺寸', 15000], 'capture-inspect': ['复核标注', 15000],
  restore: ['恢复预览', 6000],
};
class CaptureTimeout extends Error {}
// A Chrome window's actual screenshot ratio may differ from its reported DPR.
// Keep only the last verified ratio per debugger, never any image or URL.
const lastScale = new WeakMap();

export async function captureDjiPresentation(api, tabId, job, plan, inspect, uuid = () => crypto.randomUUID(), timeoutMs = Infinity, normalize = normalizeDjiCapture) {
  // Reserve time for restoring the tab, sending the original and returning the receipt.
  const deadline = Number.isFinite(job.expiresAt) ? job.expiresAt - 18000 : Date.now() + 120000;
  return withReadFocus(api, tabId, async () => {
    for (let attempt = 1; attempt <= 3; attempt++) {
      const run = async (stage, operation) => {
        const [title, limit] = captureStages[stage];
        const start = Date.now();
        const budget = Math.min(timeoutMs, limit, stage === 'restore' ? Infinity : deadline - start);
        const step = {stage, attempt, ms: 0, status: 'ok'};
        job.trace?.push(step);
        let timer;
        try {
          const expired = () => new CaptureTimeout('司空标注合成超时（' + title + '，第' + attempt + '次）：' + job.name);
          if (budget <= 0) throw expired();
          return await Promise.race([operation(start + budget), new Promise((_, reject) => {
            timer = setTimeout(() => reject(expired()), budget);
          })]);
        } catch (error) {
          step.status = error instanceof CaptureTimeout ? 'timeout' : 'error';
          throw error;
        } finally {
          clearTimeout(timer);
          step.ms = Math.max(0, Date.now() - start);
        }
      };
      let result;
      try {
        result = await captureAttempt(api, tabId, job, plan, inspect, uuid(), run, normalize, attempt > 1);
      } catch (error) {
        if (!(error instanceof CaptureTimeout) || attempt === 3 || deadline - Date.now() < 15000) throw error;
        continue;
      }
      if (!result.unstable) return result;
      if (!plan.identity || result.identity !== plan.identity) throw new Error('司空照片来源或标注内容发生变化，请重新核对照片');
      if (attempt === 3 || deadline - Date.now() < 15000) {
        throw new Error('司空照片标注' + result.reason + '持续变化，已停止合成。请保持预览不动后重试：' + job.name);
      }
    }
  });
}

async function captureAttempt(api, tabId, job, plan, inspect, captureId, run, normalize, retry) {
  const target = {tabId};
  const evaluate = (phase, extra = {}) => run(phase, async phaseDeadline => {
    const params = phase === 'restore' ? {phase, captureId} : {
      name: job.name, identity: plan.identity, signature: plan.signature, points: plan.points,
      width: plan.imageRect?.width ?? plan.width, height: plan.imageRect?.height ?? plan.height,
      phase, phaseDeadline, captureId, ...extra,
    };
    const response = await api.sendCommand(target, 'Runtime.evaluate', {
      expression: '(' + inspect.toString() + ')(' + JSON.stringify(params) + ')',
      awaitPromise: true, returnByValue: true,
    });
    if (response.exceptionDetails) {
      const message = response.exceptionDetails.exception?.description || '司空标注画面校验失败';
      throw new Error(message.split('\n')[0].replace(/^Error:\s*/, '') + '（' + job.name + '）');
    }
    return response.result?.value;
  });
  let needsRestore = false;
  try {
    if (retry) {
      // Re-measure only the current viewer after restoring the previous try.
      // Never re-open the file or reuse a screenshot from an unstable attempt.
      const identity = plan.identity;
      for (let i = 0; i < 4; i++) {
        await new Promise(resolve => setTimeout(resolve, 250));
        const fresh = await evaluate('inspect', {signature: null, identity});
        if (!fresh || fresh.identity !== identity || fresh.method !== plan.method) throw new Error('司空照片或标注内容已改变，未保存图片');
        if (i && fresh.signature !== plan.signature) return {unstable: true, identity, reason: '画面'};
        plan = {...fresh, points: plan.points};
      }
    }
    const metadata = {method: plan.method, width: plan.width, height: plan.height,
      imageRect: plan.imageRect, annotationCount: plan.annotationCount, labels: plan.labels, capturedAt: Date.now(), dataUrl: null};
    needsRestore = plan.annotationCount > 0;
    const prepared = await evaluate(needsRestore ? 'prepare' : 'inspect');
    if (prepared?.unstable) return prepared;
    if (!prepared || (plan.annotationCount ? prepared.sourceSignature : prepared.signature) !== plan.signature
        || prepared.width !== plan.width || prepared.height !== plan.height) throw new Error('司空标注画面校验失败');
    if (plan.annotationCount) {
      const dimensions = data => {
        if (!data || data.length > 48000000) throw new Error('标注合成图为空或超过捕获限制');
        const header = Uint8Array.from(atob(data.slice(0, 32)), c => c.charCodeAt(0));
        const view = new DataView(header.buffer);
        if (header.length !== 24 || view.getUint32(0) !== 0x89504e47 || view.getUint32(4) !== 0x0d0a1a0a
            || view.getUint32(12) !== 0x49484452) throw new Error('标注合成图不是有效 PNG');
        const width = view.getUint32(16), height = view.getUint32(20);
        if (!width || !height || width * height > 100000000) throw new Error('标注合成图尺寸无效');
        return {data, width, height};
      };
      const take = (stage, scale) => run(stage, async () => dimensions((await api.sendCommand(target, 'Page.captureScreenshot', {
        format: 'png', fromSurface: true, captureBeyondViewport: retry, clip: {...prepared.clip, scale},
        optimizeForSpeed: plan.width * plan.height < 8000000,
      })).data));
      const previous = lastScale.get(api);
      let ratio = previous?.tabId === tabId && previous.dpr === prepared.pixelRatio && !retry
        ? previous.ratio : prepared.pixelRatio;
      const density = plan.width / prepared.clip.width;
      let result = await take('screenshot', density / ratio);
      // A uniform scale mismatch is a browser pixel-ratio difference. A
      // different aspect ratio indicates clipping and must still fail closed.
      if (Math.abs(result.width - result.height * prepared.clip.width / prepared.clip.height) > 2) {
        throw new Error('标注合成图比例与照片区域不符，未保存裁切图');
      }
      if (Math.abs(result.width - plan.width) > 2 || Math.abs(result.height - plan.height) > 2) {
        ratio = result.width * ratio / plan.width;
        result = await take('recalibrate', density / ratio);
      }
      if (result.width !== plan.width || result.height !== plan.height) {
        // Fractional CSS bounds are rounded by Chrome before/after scaling.
        // Normalize only this tiny rounding error, never enlarge a thumbnail.
        if (Math.abs(result.width - plan.width) > 2 || Math.abs(result.height - plan.height) > 2) {
          throw new Error(`标注合成图尺寸与原图不符（${result.width}×${result.height} / ${plan.width}×${plan.height}），未保存裁切或缩略图`);
        }
        result = await run('normalize', async () => dimensions(await normalize(result.data, plan.width, plan.height)));
        if (result.width !== plan.width || result.height !== plan.height) throw new Error('标注合成图像素尺寸校正失败');
      }
      if (result.data.length > 48000000) throw new Error('标注合成图超过 36 MB，未退回无标注原图');
      const verified = await evaluate('capture-inspect', {signature: prepared.signature,
        captureGeometry: {width: prepared.width, height: prepared.height, imageRect: prepared.imageRect}});
      if (verified?.unstable) return verified;
      if (!verified || verified.signature !== prepared.signature) throw new Error('司空标注画面在合成时发生变化');
      lastScale.set(api, {tabId, dpr: prepared.pixelRatio, ratio});
      metadata.dataUrl = `data:image/png;base64,${result.data}`;
    }
    return metadata;
  } finally {
    if (needsRestore) {
      // Restoration is idempotent and scoped to this attempt. Never start a new
      // capture on top of an unconfirmed set of temporary styles.
      try { await evaluate('restore'); }
      catch (error) {
        if (!(error instanceof CaptureTimeout)) throw error;
        try { await evaluate('restore'); }
        catch (second) { throw new Error('司空预览恢复未确认，已停止截图：' + second.message); }
      }
    }
  }
}

// Service-worker canvas: keep the entire captured image and all its annotations
// when normalizing Chrome's at-most-two-pixel rounding difference.
export async function normalizeDjiCapture(data, width, height) {
  const bytes = Uint8Array.from(atob(data), c => c.charCodeAt(0));
  const bitmap = await createImageBitmap(new Blob([bytes], {type: 'image/png'}));
  try {
    const canvas = new OffscreenCanvas(width, height);
    const context = canvas.getContext('2d');
    if (!context) throw new Error('无法校正标注合成图尺寸');
    context.drawImage(bitmap, 0, 0, width, height);
    const output = new Uint8Array(await (await canvas.convertToBlob({type: 'image/png'})).arrayBuffer());
    if (output.length > 36000000) throw new Error('标注合成图超过 36 MB');
    let binary = '';
    for (let i = 0; i < output.length; i += 32768) binary += String.fromCharCode(...output.subarray(i, i + 32768));
    return btoa(binary);
  } finally { bitmap.close(); }
}
