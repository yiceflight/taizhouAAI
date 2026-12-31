import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import {parseHTML} from 'linkedom';
import {airinsChart, captureAirinsChart} from '../extension/src/airins-chart.js';

const start = Date.parse('2026-10-25T09:01:11+08:00'), end = start + 1000;
function fixture() {
  const {document} = parseHTML(`<div class="task-info-item"><div class="item-label">数据量</div><div class="item-val">2</div></div>
    <div class="charts-expand-right"><div class="sensor-selector"><div class="param-check">PM₂.₅</div><span class="unit-check">(µg/m³)</span></div>
    <div class="history-charts-expand"><canvas width="840" height="170"></canvas></div>
    <div class="charts-info"><span>133</span><span>11</span><div class="time"><span>2026-10-25 09:01:11</span><span>2026-10-25 09:01:12</span></div></div></div>`);
  for (const el of document.querySelectorAll('*')) {
    el.getClientRects = () => [{}];
    el.getBoundingClientRect = () => ({left:10,top:10,right:910,bottom:260,width:900,height:250});
  }
  const canvas = document.querySelector('canvas'); canvas.width=840; canvas.height=170; canvas.toDataURL=()=> 'canvas-content';
  const job = {phase:'inspect', startTime:start,endTime:end,pointCount:2,maximum:133,minimum:11};
  const context = {document,location:{origin:'https://aai.airins.cn',pathname:'/sniff/HistoryCloud'},getComputedStyle:()=>({visibility:'visible',display:'block'}),innerWidth:1000,innerHeight:800,scrollX:0,scrollY:0};
  return {document, job, context, run:() => vm.runInNewContext(`(${airinsChart.toString()})(${JSON.stringify(job)})`,context)};
}
test('chart inspector verifies platform metric, complete time range, sample count and extrema', async()=>{
  const f=fixture(); assert.equal((await f.run()).clip.width,900);
  f.document.querySelector('.param-check').textContent='PM₁₀'; await assert.rejects(f.run(),/不是 PM2.5/);
  f.document.querySelector('.param-check').textContent='PM₂.₅';
  for (const [field,value] of [['startTime',start+1],['pointCount',3],['maximum',132],['minimum',12]]) {
    const before=f.job[field];f.job[field]=value; await assert.rejects(f.run(),/不一致/);f.job[field]=before;
  }
});
test('chart inspector refuses cropped chart and changes its signature for changed pixels', async()=>{
  const f=fixture();const before=await f.run(); f.document.querySelector('canvas').toDataURL=()=> 'changed';
  assert.notEqual((await f.run()).signature,before.signature);
  f.document.querySelector('.charts-expand-right').getBoundingClientRect=()=>({left:10,top:10,right:1100,bottom:260,width:1090,height:250});
  await assert.rejects(f.run(),/不完整/);
});
test('capture rejects a chart changed during screenshot and always releases focus emulation', async()=>{
  const commands=[];let captured=false;
  const bytes=Buffer.alloc(24);bytes.writeUInt32BE(0x89504e47,0);bytes.writeUInt32BE(0x49484452,12);bytes.writeUInt32BE(900,16);bytes.writeUInt32BE(250,20);
  const api={sendCommand:async(_,method,params)=>{
    commands.push({method,params});
    if(method==='Page.captureScreenshot'){captured=true;return {data:bytes.toString('base64')};}
    if(method==='Runtime.evaluate')return {result:{value:{clip:{x:0,y:0,width:900,height:250,scale:1},signature:captured?'changed':'stable'}}};
    return {};
  }};
  await assert.rejects(captureAirinsChart(api,7,{missionId:1,points:[{time:start,pm25:11},{time:end,pm25:133}]}),/发生变化/);
  assert.equal(commands.at(-1).method,'Emulation.setFocusEmulationEnabled');assert.equal(commands.at(-1).params.enabled,false);
});

test('prepare waits for the visible panel, a remounted selector, the unit and the painted chart', async () => {
  const f = fixture();
  const {document} = f;
  const panel = document.querySelector('.charts-expand-right');
  const selector = panel.querySelector('.param-check');
  const chart = panel.querySelector('.history-charts-expand');
  const unit = panel.querySelector('.unit-check');
  const stale = panel.cloneNode(true);
  stale.querySelector('.param-check').textContent = 'PM₁₀';
  for (const node of [stale, ...stale.querySelectorAll('*')]) node.getClientRects = () => [];
  panel.before(stale);
  const extra = parseHTML('<div><div class="history-charts"><canvas></canvas></div><button class="charts-show-control-btn"></button><div class="rendering-mask"></div><div class="extend-chart-sensor-dropdown"><div role="menuitem">PM₂.₅</div></div><button class="chart-keyboard-guide__dismiss"></button></div>').document.firstChild;
  panel.before(extra);
  const actions = [];
  let tick = 0, opened = false, menu = false, selectedAt = Infinity, dismissed = false;
  const show = (node, when) => { node.getClientRects = () => when() ? [{}] : []; };
  for (const node of extra.querySelectorAll('*')) show(node, () => true);
  show(extra.querySelector('.rendering-mask'), () => tick < 2);
  const toggle = extra.querySelector('button');
  toggle.click = () => { actions.push('expand'); assert.ok(tick >= 2); opened = true; };
  show(panel, () => opened);
  show(selector, () => opened);
  selector.textContent = 'PM₁₀';
  selector.click = () => { actions.push('menu'); menu = true; };
  const item = extra.querySelector('[role="menuitem"]');
  show(item, () => menu);
  item.click = () => {
    actions.push('PM2.5'); selectedAt = tick; menu = false;
    const fresh = selector.cloneNode(true);
    fresh.textContent = 'PM₂.₅'; show(fresh, () => true); selector.replaceWith(fresh);
  };
  show(unit, () => tick >= selectedAt + 2);
  show(chart, () => tick >= selectedAt + 3);
  const dismiss = extra.querySelector('.chart-keyboard-guide__dismiss');
  show(dismiss, () => tick >= selectedAt + 3 && !dismissed);
  dismiss.click = () => { actions.push('dismiss'); dismissed = true; };
  f.context.setTimeout = cb => { tick++; cb(); };
  f.job.phase = 'prepare';
  await f.run();
  assert.deepEqual(actions, ['expand', 'menu', 'PM2.5', 'dismiss']);
  f.job.phase = 'inspect';
  assert.equal((await f.run()).clip.width, 900);
});

test('inspector distinguishes a pending chart from a wrong unit and accepts whitespace in the unit', async () => {
  const f = fixture();
  const unit = f.document.querySelector('.unit-check');
  unit.textContent = '( μg / m³ )';
  assert.equal((await f.run()).clip.width, 900);
  unit.textContent = 'mg/m³';
  await assert.rejects(f.run(), /单位.*mg/);
  unit.textContent = 'µg/m³';
  f.document.querySelector('.history-charts-expand').remove();
  await assert.rejects(f.run(), /画布/);
});

test('a clipped chart reflows without relying on detail cards that disappear after expansion', async () => {
  const f = fixture();
  const calls = [];
  f.context.innerWidth = 800;
  const panel = f.document.querySelector('.charts-expand-right');
  const controls = parseHTML('<div><button class="charts-show-control-btn"></button><div class="history-charts"><canvas></canvas></div></div>').document.firstChild;
  panel.before(controls);
  const toggle = controls.querySelector('button');
  toggle.getClientRects = () => [{}];
  let clicks = 0;
  toggle.click = () => {
    clicks++;
    controls.querySelector('.history-charts')?.remove();
  };
  controls.querySelector('canvas').getClientRects = () => [{}];
  panel.getClientRects = () => clicks === 1 ? [{}] : [];
  f.context.setTimeout = cb => cb();
  const bytes = Buffer.alloc(24);
  bytes.writeUInt32BE(0x89504e47, 0); bytes.writeUInt32BE(0x49484452, 12);
  bytes.writeUInt32BE(900, 16); bytes.writeUInt32BE(250, 20);
  const api = { sendCommand: async ({tabId}, method, params) => {
    assert.equal(tabId, 7);
    calls.push(method);
    if (method === 'Runtime.evaluate') {
      try { return {result: {value: await vm.runInNewContext(params.expression, f.context)}}; }
      catch (error) { return {exceptionDetails: {exception: {description: String(error)}}}; }
    }
    if (method === 'Emulation.setDeviceMetricsOverride') f.context.innerWidth = params.width;
    if (method === 'Page.captureScreenshot') {
      assert.equal(params.clip.width, 900);
      assert.ok(f.context.innerWidth >= 910);
      return { data: bytes.toString('base64') };
    }
    return {};
  }};
  const result = await captureAirinsChart(api, 7, { missionId: 123, points: [{time: start, pm25: 11}, {time: end, pm25: 133}] });
  assert.equal(result.missionId, 123);
  assert.equal(clicks, 1);
  assert.equal(calls.filter(m => m === 'Emulation.setDeviceMetricsOverride').length, 1);
  assert.deepEqual(calls.slice(-2), ['Emulation.clearDeviceMetricsOverride', 'Emulation.setFocusEmulationEnabled']);
});

function missingCanvasFixture({ recover = false } = {}) {
  const f = fixture();
  const calls = [];
  let resized = false;
  f.context.setTimeout = cb => cb();
  f.document.querySelector('canvas').getClientRects = () => recover && resized ? [{}] : [];
  const api = {sendCommand: async (_, method, params) => {
    calls.push(method);
    if (method === 'Runtime.evaluate') {
      try { return {result: {value: await vm.runInNewContext(params.expression, f.context)}}; }
      catch (error) { return {exceptionDetails: {exception: {description: String(error)}}}; }
    }
    if (method === 'Emulation.setDeviceMetricsOverride') resized = true;
    if (method === 'Page.captureScreenshot') {
      const bytes = Buffer.alloc(24);
      bytes.writeUInt32BE(0x89504e47, 0); bytes.writeUInt32BE(0x49484452, 12);
      bytes.writeUInt32BE(900, 16); bytes.writeUInt32BE(250, 20);
      return {data: bytes.toString('base64')};
    }
    return {};
  }};
  const air = {missionId: 123, points: [{time: start, pm25: 11}, {time: end, pm25: 133}]};
  return {document: f.document, calls, capture: options => captureAirinsChart(api, 7, air, options)};
}

test('reflows a missing canvas during preparation and archives the recovered chart', async () => {
  const f = missingCanvasFixture({recover: true});
  const result = await f.capture({allowMissingCanvas: true});
  assert.equal(result.method, 'airins-page-screenshot');
  assert.ok(result.dataUrl.startsWith('data:image/png;base64,'));
  assert.equal(f.calls.filter(x => x === 'Emulation.setDeviceMetricsOverride').length, 1);
  assert.deepEqual(f.calls.slice(-2), ['Emulation.clearDeviceMetricsOverride', 'Emulation.setFocusEmulationEnabled']);
});

test('persistent missing canvas is explicit and requires an opted-in client and verified chart labels', async () => {
  const f = missingCanvasFixture();
  const result = await f.capture({allowMissingCanvas: true});
  assert.equal(result.method, 'airins-verified-no-canvas');
  assert.equal(result.dataUrl, '');
  assert.equal(result.pointCount, 2);
  assert.ok(f.calls.includes('Emulation.setDeviceMetricsOverride'));
  assert.ok(!f.calls.includes('Page.captureScreenshot'));
  assert.deepEqual(f.calls.slice(-2), ['Emulation.clearDeviceMetricsOverride', 'Emulation.setFocusEmulationEnabled']);
  await assert.rejects(missingCanvasFixture().capture(), /画布尚未加载/);
  for (const [selector, value, error] of [
    ['.item-val', '3', /不一致/], ['.charts-info > span', '134', /不一致/],
    ['.time span', '2026-10-25 09:00:00', /不一致/], ['.unit-check', 'mg/m³', /单位/],
  ]) {
    const mismatch = missingCanvasFixture();
    mismatch.document.querySelector(selector).textContent = value;
    await assert.rejects(mismatch.capture({allowMissingCanvas: true}), error);
  }
});
