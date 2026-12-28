import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { parseHTML } from 'linkedom';
import { airinsHistoryRouteMatches, airinsMap, captureAirinsMap, sendAirinsMap } from '../extension/src/airins-map.js';

const historyUrl = 'https://aai.airins.cn/sniff/HistoryCloud';
// Two 320×240 PNGs of the same horizontal track on a gray background.
const redTrackPng = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAUAAAADwAQMAAABL4y8oAAAABlBMVEUwMDD/BwOYxw3VAAAAMElEQVR42u3MsQ3AIADAsIjL+zl8gDqwIOw5SgEAAADAQXPrqxp/XzeEAAAAAPCQBdanHm2q27DzAAAAAElFTkSuQmCC';
const greenTrackPng = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAUAAAADwAQMAAABL4y8oAAAABlBMVEUwMDAYzEYa0nBqAAAAMElEQVR42u3MsQ3AIADAsIjL+zl8gDqwIOw5SgEAAADAQXPrqxp/XzeEAAAAAPCQBdanHm2q27DzAAAAAElFTkSuQmCC';

test('accepts the mounted HistoryCloud page and rejects a different mission or origin', () => {
  for (const suffix of ['?missionId=42', '/?missionId=42', '']) {
    assert.equal(airinsHistoryRouteMatches(historyUrl + suffix, 42), true);
  }
  assert.equal(airinsHistoryRouteMatches(historyUrl + '?missionId=7', 42), false);
  assert.equal(airinsHistoryRouteMatches('https://example.test/sniff/HistoryCloud?missionId=42', 42), false);
});

const gradient = 'linear-gradient(270deg,' + [
  [255,7,3], [255,35,18], [255,66,35], [255,96,52], [255,127,68], [254,141,75], [253,148,75],
  [252,154,76], [251,160,77], [246,180,80], [242,201,82], [236,221,84], [232,241,88], [212,251,86],
  [180,252,82], [149,253,78], [117,254,73], [92,254,74], [78,252,82], [62,248,90], [24,204,70],
].map(rgb => 'rgb(' + rgb.join(', ') + ')').join(',') + ')';

// Execute the same serialized function that the extension injects into Chrome.
// The selected label and the map's paint can update on different ticks.
function fixture({
  url = historyUrl + '?missionId=42', repaint = true, blankRoute = false,
  initialPm = false, oldTrack = 'green', pmTrack = 'red', pm25Values = [55, 60], basemapIcons = false,
  previewIcons = basemapIcons, previewOffset = 0, previewCoverage = 1, dotted = false, previewLoading = false,
} = {}) {
  const { document, window } = parseHTML(`<html><body>
    <section class="charts-box" id="so2">
      <div class="top"><div class="sensor-select"><span>SO₂</span><span>(ppm)</span></div></div>
      <div class="history-charts"><canvas></canvas></div>
    </section>
    <section class="charts-box" id="pm25">
      <div class="top"><div class="sensor-select"><span>PM₂.₅</span><span>(µg/m³)</span></div></div>
      <div class="history-charts"><canvas></canvas></div>
    </section>
    <section class="charts-box" id="pm10">
      <div class="top"><div class="sensor-select"><span>PM₁₀</span><span>(µg/m³)</span></div></div>
      <div class="history-charts"><canvas></canvas></div>
    </section>
    <div class="sensor-select-collection">SO₂ (ppm)</div>
    <div class="flex-center-layer-mode">3D 点云</div>
    <div class="bar-line"><div class="bar-line-item"></div>
      <div class="bar-line-text"><span class="value">0</span><span class="value">500</span></div>
    </div>
    <div class="mapboxgl-map"><div class="mapboxgl-canvas-container"><canvas class="mapboxgl-canvas" width="320" height="240"></canvas></div></div>
    <button class="image-preview-control"></button>
    <div class="image-preview-dialog" hidden><div class="image-preview-content"><img></div>
      <button class="image-preview-close"></button></div>
  </body></html>`);
  const actions = [];
  const state = { ticks: 0, renderAt: Infinity, layer: initialPm ? 'PM2.5' : 'SO₂', track: oldTrack };
  if (initialPm) {
    document.querySelector('.sensor-select-collection').textContent = 'PM₂.₅ (µg/m³)';
    document.querySelector('.value:last-child').textContent = '50';
  }
  const map = document.querySelector('canvas.mapboxgl-canvas');
  const image = document.querySelector('.image-preview-content img');
  const modal = image.closest('.image-preview-dialog');
  const close = document.querySelector('.image-preview-close');
  for (const element of document.querySelectorAll('*')) {
    element.getClientRects = () => element.closest('[hidden]') ? [] : [{}];
  }
  map.width = 320;
  map.height = 240;
  map.toDataURL = () => 'frame:' + state.layer;
  Object.assign(image, { complete: true, naturalWidth: 320, naturalHeight: 240, src: pmTrack === 'red' ? redTrackPng : greenTrackPng });

  // LinkeDOM does not paint canvases. Expose the same scaled pixel strip as
  // the PNG, with independent sources for the live map and exported image.
  const createElement = document.createElement.bind(document);
  document.createElement = (tag, options) => {
    const el = createElement(tag, options);
    if (tag !== 'canvas') return el;
    let source;
    el.getContext = () => ({
      clearRect() { source = null; },
      drawImage(next) { source = next; },
      getImageData(_x, _y, width, height) {
        const track = source === image ? (image.src === greenTrackPng ? 'green' : 'red') : state.track;
        const color = track === 'red' ? [255, 7, 3] : [24, 204, 70];
        const data = new Uint8ClampedArray(width * height * 4);
        for (let y = 0; y < height; y++) {
          for (let x = 0; x < width; x++) {
            const row = y - (source === image ? previewOffset : 0);
            const visiblePoint = source !== image || ((row - 115) * 241 + x - 40) * 17 % 1446 < Math.round(previewCoverage * 1446);
            const inTrack = !blankRoute && visiblePoint && x * 320 >= 40 * width && x * 320 < 281 * width
              && row * 240 >= 115 * height && row * 240 < 121 * height && (!dotted || x % 6 < 3);
            const i = 4 * (y * width + x);
            // Warm satellite details can outnumber the route's colored pixels.
            const icon = (source === image ? previewIcons : basemapIcons) && x % 14 < 4 && y % 14 < 4;
            data[i] = inTrack ? color[0] : icon ? 174 : 48;
            data[i + 1] = inTrack ? color[1] : icon ? 135 : 48;
            data[i + 2] = inTrack ? color[2] : icon ? 80 : 48;
            data[i + 3] = 255;
          }
        }
        return { data, width, height };
      },
    });
    return el;
  };
  document.querySelector('#pm25 .top').addEventListener('click', () => {
    actions.push('select PM2.5 header');
    document.querySelector('.sensor-select-collection').textContent = 'PM₂.₅ (µg/m³)';
    document.querySelector('.value:last-child').textContent = '50';
    if (repaint) state.renderAt = state.ticks + 3;
  });
  for (const canvas of document.querySelectorAll('.charts-box canvas')) {
    canvas.addEventListener('click', () => actions.push('open time curve'));
  }
  document.querySelector('.image-preview-control').addEventListener('click', () => {
    actions.push('export ' + state.layer);
    modal.removeAttribute('hidden');
    close.removeAttribute('hidden');
    if (previewLoading) modal.classList.add('el-loading-mask');
  });
  close.addEventListener('click', () => {
    actions.push('close preview');
    modal.setAttribute('hidden', '');
    close.setAttribute('hidden', '');
  });
  const context = {
    document, location: new URL(url), URL, MouseEvent: window.Event,
    getComputedStyle: el => ({
      backgroundColor: el.closest('.charts-box')?.id === (initialPm || actions.includes('select PM2.5 header') ? 'pm25' : 'so2') ? 'rgb(35, 55, 77)' : 'transparent',
      display: el.getClientRects().length ? 'block' : 'none',
      visibility: 'visible',
      backgroundImage: gradient,
    }),
    setTimeout(fn) {
      state.ticks++;
      state.onTick?.();
      modal.classList.remove('el-loading-mask');
      if (state.ticks >= state.renderAt) {
        state.layer = 'PM2.5';
        state.track = pmTrack;
      }
      queueMicrotask(fn);
    },
  };
  const job = { missionId: 42, pm25Values };
  const evaluate = expression => vm.runInNewContext(expression, context);
  return { document, actions, state, evaluate, run: () => evaluate(`(${airinsMap.toString()})(${JSON.stringify(job)})`) };
}

test('clicks the left PM2.5 card header, waits for its map and exports the whole image', async () => {
  const f = fixture();
  const map = await f.run();
  assert.deepEqual(f.actions, ['select PM2.5 header', 'export PM2.5', 'close preview']);
  assert.equal(map.method, 'airins-pm25-card-export-v2');
  assert.equal(map.missionId, 42);
  assert.equal(map.sourceChannel, 'ad_9');
  assert.deepEqual(Array.from(map.legendLabels), ['0', '50']);
  assert.equal(map.dataUrl, undefined);
  assert.equal(map.originalDataUrl, redTrackPng);
  assert.deepEqual({ ...map.crop }, { x: 0, y: 0, width: 320, height: 240 });
});

test('selects PM2.5 by its label even when the browser theme changes card colors', async () => {
  const f = fixture();
  const card = f.document.querySelector('#pm25');
  card.querySelector('.top').addEventListener('click', () => {
    card.style.backgroundColor = 'rgb(35, 55, 77)';
  });
  f.evaluate(`const baseStyle = getComputedStyle;
    getComputedStyle = el => ({ ...baseStyle(el), backgroundColor: 'rgb(37, 40, 54)' });`);
  assert.equal((await f.run()).originalDataUrl, redTrackPng);
});

test('refuses a stale SO₂ map after the selector already says PM2.5', async () => {
  const f = fixture({ repaint: false });
  await assert.rejects(f.run(), /地图|轨迹|渲染|图层/);
  assert.deepEqual(f.actions, ['select PM2.5 header']);
});

test('checks the connected PM track independently of scattered warm-colored basemap symbols', async () => {
  const f = fixture({ initialPm: true, oldTrack: 'red', pmTrack: 'red', basemapIcons: true });
  const map = await f.run();
  assert.equal(map.method, 'airins-pm25-card-export-v2');
  assert.deepEqual(f.actions, ['export PM2.5', 'close preview']);
});

test('rejects a different flight before touching the map', async () => {
  const f = fixture({ url: historyUrl + '?missionId=7' });
  await assert.rejects(f.run(), /航次/);
  assert.deepEqual(f.actions, []);
});

test('matches a solid or dotted route when the preview adds warm basemap details', async () => {
  for (const dotted of [false, true]) {
    const f = fixture({ previewIcons: true, dotted, pm25Values: [138, 246] });
    assert.equal((await f.run()).originalDataUrl, redTrackPng);
  }
});

test('waits for the preview loading mask to clear before checking the selected layer', async () => {
  const f = fixture({ previewLoading: true });
  assert.equal((await f.run()).recoveryAttempt, 0);
});

test('accepts a loaded, correct preview despite partial pixel agreement', async () => {
  for (const previewCoverage of [0.75, 0.891]) {
    const f = fixture({ previewCoverage, pm25Values: [138, 246] });
    assert.equal((await f.run()).recoveryAttempt, 0);
    assert.deepEqual(f.actions, ['select PM2.5 header', 'export PM2.5', 'close preview']);
  }
});

test('reselects a remounted card and waits through rendering, disabled export and a slow preview', async () => {
  const f = fixture();
  const header = f.document.querySelector('#pm25 .top');
  const button = f.document.querySelector('.image-preview-control');
  const img = f.document.querySelector('.image-preview-content img');
  let clickedAt, exportedAt;
  header.addEventListener('click', () => {
    f.document.querySelector('.sensor-select-collection').textContent = 'SO₂ (ppm)';
    const replacement = header.cloneNode(true);
    replacement.getClientRects = () => [{}];
    replacement.addEventListener('click', () => {
      clickedAt = f.state.ticks;
      f.document.querySelector('.sensor-select-collection').textContent = 'PM₂.₅ (µg/m³)';
      button.disabled = true;
    });
    header.replaceWith(replacement);
  });
  button.addEventListener('click', () => { exportedAt = f.state.ticks; img.complete = false; });
  f.state.onTick = () => {
    const elapsed = f.state.ticks - clickedAt;
    if (elapsed === 4) button.disabled = false;
    if (elapsed === 7) button.classList.add('rendering-mask');
    if (elapsed === 12) button.classList.remove('rendering-mask');
    if (f.state.ticks - exportedAt === 16) img.complete = true;
  };
  assert.equal((await f.run()).recoveryAttempt, 0);
  assert.ok(exportedAt >= clickedAt + 17);
  assert.deepEqual(f.actions, ['select PM2.5 header', 'export PM2.5', 'close preview']);
});

test('closes an existing preview before selecting the metric and waits for its replacement PNG', async () => {
  const f = fixture();
  const img = f.document.querySelector('.image-preview-content img');
  f.document.querySelector('.image-preview-dialog').removeAttribute('hidden');
  img.src = greenTrackPng;
  f.document.querySelector('.image-preview-control').addEventListener('click', () => {
    f.state.onTick = () => { img.src = redTrackPng; };
  });
  assert.equal((await f.run()).originalDataUrl, redTrackPng);
  assert.deepEqual(f.actions, ['close preview', 'select PM2.5 header', 'export PM2.5', 'close preview']);
});

test('shared basemap details cannot hide a displaced same-color route', async () => {
  const f = fixture({ basemapIcons: true, previewOffset: 30 });
  await assert.rejects(f.run(), /预览/);
});

test('refuses an absent PM2.5 card or missing map canvas', async () => {
  for (const selector of ['#pm25', 'canvas.mapboxgl-canvas']) {
    const f = fixture();
    f.document.querySelector(selector).remove();
    await assert.rejects(f.run(), /PM2.5|地图|轨迹|渲染|图层/);
    assert.ok(!f.actions.some(action => action.startsWith('export')));
  }
});

test('rejects an incomplete or invalid platform export and closes the failed preview', async () => {
  for (const property of [{ complete: false }, { src: 'data:image/jpeg;base64,YmFk' }]) {
    const f = fixture();
    Object.assign(f.document.querySelector('.image-preview-content img'), property);
    await assert.rejects(f.run(), /图像|加载|导出|地图|轨迹/);
    assert.ok(f.actions.includes('export PM2.5'));
    assert.equal(f.actions.at(-1), 'close preview');
  }
});

test('refuses an interpolation layer even when the PM2.5 header is available', async () => {
  const f = fixture();
  f.document.querySelector('.flex-center-layer-mode').textContent = '2D 插值';
  await assert.rejects(f.run(), /图层|点云|地图/);
  assert.ok(!f.actions.some(action => action.startsWith('export')));
});

test('rejects a preview of the previous metric even after the live canvas switched', async () => {
  const f = fixture();
  f.document.querySelector('.image-preview-content img').src = greenTrackPng;
  await assert.rejects(f.run(), /地图|轨迹|渲染|导出|图像/);
  assert.ok(f.actions.includes('export PM2.5'));
  assert.equal(f.actions.at(-1), 'close preview');
});

test('refuses a canvas with only the basemap and no track', async () => {
  const f = fixture({ blankRoute: true });
  await assert.rejects(f.run(), /地图|轨迹|渲染|图层/);
  assert.ok(!f.actions.some(action => action.startsWith('export')));
});

test('refuses an already-selected PM2.5 map painted green when all raw values exceed the red end', async () => {
  const f = fixture({ initialPm: true, oldTrack: 'green', repaint: false, pm25Values: [130, 207] });
  // Even the image preview agrees with the wrong live map in this case.
  f.document.querySelector('.image-preview-content img').src = greenTrackPng;
  await assert.rejects(f.run(), /浓度|采样|地图|轨迹|渲染|图层/);
  assert.ok(!f.actions.some(action => action.startsWith('export')));
});

test('accepts matching red tracks across a selection change when valid PM2.5 samples support red', async () => {
  const f = fixture({ oldTrack: 'red', pmTrack: 'red', pm25Values: [null, 55, 60] });
  const map = await f.run();
  assert.ok(f.actions.includes('select PM2.5 header'));
  assert.ok(f.actions.includes('export PM2.5'));
  assert.equal(map.originalDataUrl, redTrackPng);
});

test('accepts a green PM2.5 map when its samples are at the bottom of the legend', async () => {
  const f = fixture({ oldTrack: 'red', pmTrack: 'green', pm25Values: [0, 1] });
  const map = await f.run();
  assert.ok(f.actions.includes('export PM2.5'));
  assert.equal(map.originalDataUrl, greenTrackPng);
});

test('passes valid zero readings from the collected mission through the debugger to the map', async () => {
  const f = fixture({ oldTrack: 'red', pmTrack: 'green' });
  const debuggerApi = {
    async sendCommand(target, method, params) {
      assert.equal(target.tabId, 71);
      assert.equal(method, 'Runtime.evaluate');
      return { result: { value: await f.evaluate(params.expression) } };
    },
  };
  const map = await captureAirinsMap(debuggerApi, 71, 42, [{ pm25: null }, { pm25: 0 }]);
  assert.equal(map.originalDataUrl, greenTrackPng);
});

test('sends a large map once in bounded chunks and leaves only its size in the completion', async () => {
  const source = Buffer.alloc(27_000_001, 0xa5);
  const encoded = source.toString('base64');
  assert.ok(encoded.length * 2 > 66_000_000);
  const map = { ...await fixture().run(), originalDataUrl: 'data:image/png;base64,' + encoded };
  let received = 0;
  const receipt = await sendAirinsMap(map, async (offset, chunk) => {
    assert.equal(offset, received);
    assert.ok(chunk.length <= 4 * 1024 * 1024);
    assert.ok(chunk === encoded.slice(offset, offset + chunk.length));
    received += chunk.length;
  });
  assert.equal(received, encoded.length);
  assert.equal(receipt.byteLength, source.length);
  assert.equal(receipt.missionId, map.missionId);
  assert.ok(!('originalDataUrl' in receipt) && !('dataUrl' in receipt));
  await assert.rejects(sendAirinsMap(map, async () => { throw new Error('连接中断'); }), /连接中断/);
});
