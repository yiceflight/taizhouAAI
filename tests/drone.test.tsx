import React, { act } from 'react';
import { createRoot } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { parseHTML } from 'linkedom';
import { describe, it, expect, vi } from 'vitest';
import { DroneStatus } from '../src/components/DroneStatus';
import { MonitoringPanel } from '../src/components/MonitoringPanel';
import { defaultSettings, flightDisplay, flightSummary, noFlyPeriod, type MonitorView, type FlightEvent } from '../src/lib/workspace';
const now = Date.now();
const data = (): MonitorView => ({ enabled:true, syncing:false, lastAttempt:null, lastSuccess:null, error:null, total:0, rows:[], queryThrough:null,
  settings:{...defaultSettings,noFlyPeriods:[],takeoffDelayMinutes:5},
  flight:{threshold:1,delayMinutes:5,event:null,selectedRoute:'测试航线'},
  weather:{ location:'test',latitude:0,longitude:0,source:'test',refreshing:false,allowed:true,level:'ok',label:'通过',reasons:[],current:{observedAt:now/1000,fetchedAt:now/1000,temperature:20,weatherCode:0,windSpeed:1,windGusts:2,windDirection:0,precipitation:0} },
});
const event = (status: FlightEvent['status']): FlightEvent => ({id:'test-event',name:'测试任务',observedAt:'2026-09-22 21:00:00',potassium:2,status,error:null,preview:false,source:'auto',launchAt:now+65000});
const render = (d: MonitorView, ready=true) => parseHTML(renderToStaticMarkup(<DroneStatus data={d} ready={ready} started busy={false} action={async()=>true} onFlight={()=>{}}/>)).document;
const button = (d:Document,text:string) => [...d.querySelectorAll('button')].find(b=>b.textContent===text);
const reading = (d: MonitorView, potassium: number | null, age = 1) => {
  d.rows = [{ potassium, time: new Date(now + (8 - age) * 3600000).toISOString().slice(0,19).replace('T',' ') }];
  d.settings.potassiumThreshold = 0.4;
  return d;
};
describe('drone task display',()=>{
  it('ignores a future sample without masking a fresh exceedance from the same metric', () => {
    const d = data();
    d.rows = [
      { time: '2026-12-28 16:00:00', potassium: 0.1, pm25: 55 },
      { time: '2026-12-28 15:00:00', potassium: null, pm25: 20 },
      { time: '2026-12-28 14:00:00', potassium: 2, pm25: 70 },
    ];
    const summary = flightSummary(d, true, Date.parse('2026-12-28T15:10:00+08:00'));
    expect(summary.title).toBe('K⁺ 超标 · 等待巡飞任务');
  });
  it('surfaces manual draft protection and automatic expiry reasons', () => {
    const d = data();
    d.flight.event = { ...event('preparing'), retryAt: now + 60000, error: '司空工作页有人工草稿，请核查。' };
    expect(flightSummary(d, true, now).detail).toContain('人工草稿');
    d.flight.event = { ...event('canceled'), error: '来源数据已过期' };
    expect(flightSummary(d, true, now).detail).toContain('已过期');
  });
  it('shows a fresh PM2.5 warning above policy even when a failed task remains', () => {
    const d = data();
    d.rows = [{ time: new Date(now + 7 * 3600000).toISOString().slice(0,19).replace('T',' '), potassium: 0.49, pm25: 31 }];
    d.flight.event = { ...event('failed'), error: '准备失败' };
    const before = JSON.stringify(d);
    const doc = parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>)).document;
    const warning = doc.querySelector('.drone-status-danger')!;
    expect(warning.textContent).toContain('PM2.5 超过巡查阈值 · 需要人工处理');
    expect(warning.textContent).toContain('PM2.5 31 > 30 μg/m³');
    expect(warning.nextElementSibling?.className).toBe('task-policy-grid');
    expect(button(doc, '核验并重新执行')?.disabled).toBe(false);
    expect(button(render(d, false), '核验并重新执行')?.disabled).toBe(true);
    expect(renderToStaticMarkup(<DroneStatus compact data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).toContain('需要人工处理');
    expect(JSON.stringify(d)).toBe(before);
    d.rows[0].pm25 = 30;
    expect(render(d).querySelector('.drone-status-danger')).toBeNull();
    d.rows[0].pm25 = 31; d.settings.pm25Enabled = false;
    expect(render(d).querySelector('.drone-status-danger')).toBeNull();
    d.settings.pm25Enabled = true; d.rows[0].time = '2020-01-01 00:00:00';
    expect(render(d).querySelector('.drone-status-danger')).toBeNull();
  });

  it.each(['preparing', 'failed'] as const)('shows scheduled %s checks until the scheduler returns a new state', state => {
    const d = reading(data(), 2);
    d.flight.attemptLimit = 3;
    d.flight.event = { ...event(state), retryAt: now + 90000, attempt: 2, error: '司空新建入口尚未就绪' };
    const waiting = state === 'preparing';
    const title = waiting ? '等待司空页面就绪' : '巡查计划准备未完成';
    expect(flightSummary(d, true, now).title).toContain(waiting ? '90 秒后再检查' : '90 秒后自动重试');
    expect(flightSummary(d, true, now + 91000).title).toContain('等待调度检查');
    if (!waiting) expect(flightSummary(d, true, now).detail).toContain('第 3/3 次准备');
    const header = renderToStaticMarkup(<DroneStatus compact data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>);
    expect(header).toContain(title);
    const overview = parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}} onPrepare={()=>{}}/>)).document;
    expect(overview.querySelector('.task-callout')?.textContent).toContain('司空新建入口尚未就绪');
    expect(overview.querySelector('.drone-status-copy')?.textContent).toContain(title);
    expect(button(overview, '取消任务')).toBeDefined();
    expect(overview.documentElement.textContent).not.toContain('人工处理');
    expect(button(overview, '核验并重新执行')).toBeUndefined();
    expect(button(overview, '立即执行任务')).toBeUndefined();
    d.flight.event.retryAt = null;
    if (!waiting) expect(flightSummary(d, true, now).needsManualLaunch).toBe(true);
  });

  it('shows automatic recheck progress without asking the operator to close the draft', () => {
    const d = data();
    d.flight.event = { ...event('review_pending'), draftPhase: 'reviewRequired', draftAbsentAt: now };
    d.flight.waitingHour = '2026-12-31 14:00:00';
    d.flight.nextDraftCheckAt = now + 120000;
    const doc = render(d);
    const status = doc.querySelector('.drone-status-copy')?.textContent;
    expect(status).toContain('等待自动复核');
    expect(status).toContain('2026-12-31 14:00');
    expect(status).toContain('自动归档');
    expect(status).not.toContain('核查后结束任务');
    expect(button(doc, '立即执行任务')).toBeUndefined();
  });

  it('shows the queued hour, actual scheduled poll and blocked checks without directing routine manual closure', () => {
    const d = data();
    const at = Date.parse('2026-12-31T19:05:00+08:00');
    d.flight.event = { ...event('review_pending'), draftPhase: 'reviewRequired', observedAt: '2026-12-31 18:00:00', error: '已停止提交，请核查原计划草稿。' };
    d.flight.waitingHour = '2026-12-31 19:00:00';
    d.flight.nextDraftCheckAt = at;
    expect(flightSummary(d, true, at).detail).toContain('即将自动核查');
    d.flight.nextDraftCheckAt = at + 120000;
    const summary = flightSummary(d, true, at);
    expect(summary.title).toContain('自动核查');
    for (const label of ['18:00', '19:00', '19:07:00', '连续两次']) expect(summary.detail).toContain(label);
    expect(summary.detail).not.toContain('核查后结束任务');
    d.flight.event.draftWaitDetail = '当前司空页面保留着其他草稿';
    expect(flightSummary(d, true, at).detail).toContain('保留着其他草稿');
    d.flight.event.statusCheckError = '未能读取司空列表';
    expect(flightSummary(d, true, at).detail).toContain('未能读取司空列表');
    d.flight.nextDraftCheckAt = null;
    expect(flightSummary(d, true, at).detail).toContain('核查后结束任务');
  });

  it.each([false, true])('shows the lost draft receipt during review, preview %s', preview => {
    const d = data();
    d.flight.event = { ...event('review_pending'), draftPhase: 'reviewRequired', preview, error: '原草稿已离开托管分组' };
    const doc = render(d);
    expect(doc.querySelector('.drone-status-copy')?.textContent).toContain(preview ? '原草稿待核查' : '正在核查原任务');
    expect(doc.querySelector('.drone-status-copy')?.textContent).toContain('原草稿已离开托管分组');
    expect(button(doc, preview ? '结束演练' : '刷新状态')).toBeDefined();
    expect(button(doc, '核验并重新执行')).toBeUndefined();
  });

  it.each(['completed', 'flight_error'] as const)('shows the archived %s receipt for the exceeding hour in both displays', status => {
    const d = data();
    const hour = new Date(now + 7 * 3600000).toISOString().slice(0, 13).replace('T', ' ') + ':00:00';
    d.rows = [{ time: hour, potassium: 0.77, pm25: 62 }];
    d.settings.pm25Threshold = 60;
    d.flight.records = [{ ...event(status), sourceHour: hour, observedAt: hour,
      error: status === 'flight_error' ? '司空任务已结束：部分执行' : null }];
    const summary = flightSummary(d, true, now);
    expect(summary.handledCurrentHour).toBe(true);
    expect(summary.title).toContain(status === 'completed' ? '本小时已完成巡飞' : '本小时任务已结束');
    expect(summary.detail).toContain('同一小时不再自动触发');
    if (status === 'flight_error') expect(summary.detail).toContain('部分执行');
    for (const compact of [true, false]) {
      const html = renderToStaticMarkup(<DroneStatus compact={compact} data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>);
      expect(html).toContain(summary.title);
      expect(html).not.toContain('等待巡飞任务');
      expect(html).not.toContain('立即执行任务');
    }
    // Manual receipts bind by sourceHour rather than their creation timestamp.
    d.flight.records[0].source = 'manual';
    d.flight.records[0].observedAt = hour.replace(':00:00', ':15:00');
    expect(flightSummary(d, true, now).handledCurrentHour).toBe(true);
    d.flight.records[0].preview = true;
    expect(flightSummary(d, true, now).handledCurrentHour).not.toBe(true);
    d.flight.records[0].preview = false;
    // A later normal metric must not obscure the already handled exceedance.
    const nextHour = new Date(now + 8 * 3600000).toISOString().slice(0, 13).replace('T', ' ') + ':00:00';
    d.rows.unshift({ time: nextHour, potassium: 0.7, pm25: null });
    expect(flightSummary(d, true, now).handledCurrentHour).toBe(true);
    d.rows[0].pm25 = 63;
    expect(flightSummary(d, true, now).title).toBe('PM2.5 超标 · 等待巡飞任务');
  });
  it('does not treat an unverified flight error as a completed flight', () => {
    const d = reading(data(), 2);
    d.flight.records = [{ ...event('flight_error'), sourceHour: d.rows[0].time, error: '平台回执待核查' }];
    expect(flightSummary(d, true, now).handledCurrentHour).not.toBe(true);
  });
  it('shows status refresh only for checkable tasks and exposes check errors in the overview', () => {
    for (const state of ['ready', 'submitted', 'uncertain', 'flying', 'paused', 'flight_error'] as const) {
      const d = data(); d.flight.event = { ...event(state), statusCheckedAt: now, statusCheckError: '平台风速超限，请核查原任务' };
      expect(button(render(d), '刷新状态')).toBeDefined();
      const overview = parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}} />)).document;
      if (state === 'flight_error') {
        expect(overview.querySelector('[role="status"]')).toBeNull();
        expect(overview.querySelector('.task-records')).toBeNull();
      } else {
        expect(overview.querySelector('[role="status"]')?.textContent).toContain('核查未完成');
        expect(overview.querySelector('[role="status"]')?.textContent).toContain('平台风速超限');
      }
    }
    for (const state of ['failed', 'preparing', 'submitting', 'completed'] as const) {
      const d = data(); d.flight.event = event(state);
      expect(button(render(d), '刷新状态')).toBeUndefined();
    }
  });
  it.each(['completed', 'failed', 'canceled', 'dismissed', 'not_flown', 'flight_error'] as const)('hides %s from both current displays and leaves its receipt in task data without overview history', state => {
    const d=reading(data(),state === 'failed' ? 0.2 : 2);
    d.flight.event={...event(state), error:'原始平台回执', statusCheckedAt:now};
    d.flight.records=[d.flight.event];
    const before=JSON.stringify(d);
    {
      expect(renderToStaticMarkup(<DroneStatus compact data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).toBe('');
      const doc=parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>)).document;
      expect(doc.querySelector('.drone-status')).toBeNull();
      expect(doc.querySelector('.task-details-copy')).toBeNull();
      expect(doc.querySelector('.task-callout')).toBeNull();
      expect(doc.querySelector('.task-records')).toBeNull();
      expect(button(doc,'核对资料并生成报告')).toBeUndefined();
      if(state !== 'flight_error') expect(button(doc,state==='failed'?'重新发起任务':'立即执行任务')?.hasAttribute('disabled')).toBe(false);
    }
    expect(JSON.stringify(d)).toBe(before);
  });
  it.each(['countdown', 'preparing', 'ready', 'submitting', 'submitted', 'uncertain', 'flying', 'paused'] as const)('keeps %s visible in both current displays', state => {
    const d=data();d.flight.event=event(state);
    const header=parseHTML(renderToStaticMarkup(<DroneStatus compact data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).document;
    const doc=parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>)).document;
    expect(header.querySelector('.drone-status-copy')).not.toBeNull();
    expect(doc.querySelector('.drone-status-copy')).not.toBeNull();
    expect(doc.querySelector('.task-callout')).not.toBeNull();
  });
  it('uses Beijing time for multiple no-fly ranges and moves a recorded skip to history at the end', () => {
    const d=data();d.settings.noFlyPeriods=[{start:'05:00',end:'08:00'},{start:'23:00',end:'01:30'}];
    for(const [time,blocked] of [['04:59',false],['05:00',true],['08:00',false],['23:00',true],['00:30',true],['01:30',false]] as const) {
      expect(!!noFlyPeriod(d.settings,Date.parse(`2026-10-09T${time}:00+08:00`))).toBe(blocked);
    }
    d.rows=[{time:'2026-10-09 07:00:00',potassium:1.27}];
    d.flight.event={...event('restricted'),observedAt:d.rows[0].time,error:'禁飞时间：05:00–08:00（北京时间），超标仅记录，不执行起飞。'};
    d.flight.records=[d.flight.event];
    expect(flightSummary(d,true,Date.parse('2026-10-09T07:59:59+08:00')).title).toBe('禁飞时间 · 超标仅记录');
    for (const time of ['08:00:00','08:12:40','08:30:00']) {
      const at=Date.parse(`2026-10-09T${time}+08:00`);
      expect(flightSummary(d,true,at).title).toBe('K⁺ 超标 · 等待新小时数据');
      expect(flightSummary(d,true,at).detail).toContain('不自动补飞');
      expect(flightDisplay(d,at).event).toBeNull();
      expect(flightDisplay(d,at).records).toEqual([d.flight.event]);
    }
    d.rows=[{time:'2026-10-09 08:00:00',potassium:1.27}];
    expect(flightSummary(d,true,Date.parse('2026-10-09T08:30:00+08:00')).title).toBe('K⁺ 超标 · 等待巡飞任务');
  });
  it('clears both current displays at 08:00 while retaining the skipped 07:00 receipt once', () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date('2026-10-09T07:59:59+08:00'));
      const d=data(); d.settings.noFlyPeriods=[{start:'05:00',end:'08:00'}];
      d.weather!.current!.observedAt=Date.now()/1000;
      d.weather!.current!.fetchedAt=Date.now()/1000;
      d.rows=[{time:'2026-10-09 07:00:00',potassium:1.27}];
      d.flight.event={...event('restricted'),observedAt:d.rows[0].time,error:'禁飞时间：05:00–08:00（北京时间），超标仅记录，不执行起飞。'};
      d.flight.records=[d.flight.event];
      expect(render(d).querySelector('.drone-status-copy')).toBeNull();
      vi.setSystemTime(new Date('2026-10-09T08:00:00+08:00'));
      const header=parseHTML(renderToStaticMarkup(<DroneStatus compact data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).document;
      expect(header.querySelector('.drone-status-copy')?.textContent).toContain('等待新小时数据');
      const doc=parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>)).document;
      expect(doc.querySelector('.drone-status-copy')?.textContent).not.toContain('禁飞时间');
      expect(doc.querySelector('.task-details-copy')).toBeNull();
      expect(doc.querySelector('.task-records')).toBeNull();
      expect(button(doc,'立即执行任务')?.disabled).toBe(false);
      d.flight.records=[];
      expect(flightDisplay(d).records).toEqual([d.flight.event]);
    } finally { vi.useRealTimers(); }
  });
  it('shows current status after a no-fly removal without duplicating history in the overview', () => {
    const d=reading(data(),2);
    d.flight.event=null;
    d.flight.records=[{...event('restricted'),observedAt:d.rows[0].time,error:'禁飞时间：05:00–08:00（北京时间），超标仅记录，不执行起飞。'}];
    const summary=flightSummary(d,true,now);
    expect(summary.title).toBe('K⁺ 超标 · 等待新小时数据');
    expect(summary.detail).toContain('不自动补飞');
    const doc=parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>)).document;
    expect(doc.querySelector('.drone-status-copy')?.textContent).not.toContain('禁飞时间');
    expect(doc.querySelector('.task-details-copy')).toBeNull();
    expect(doc.querySelector('.task-records')).toBeNull();
  });
  it('only describes automatic cancellation as suppressing only the current hour',()=>{
    const d=reading(data(),0.9);
    for (const source of ['manual', 'preview', 'auto', undefined]) {
      d.flight.event={...event('canceled'),source,preview:source==='preview'};
      const summary=flightSummary(d,true,now);
      if(source==='auto' || source==='manual') expect(summary.detail).toContain('该小时不再自动触发');
      else expect(summary.detail).not.toContain('该小时不再自动触发');
      if(source==='preview') expect(summary.detail).toContain('不影响自动触发');
      expect(button(render(d),'立即执行任务')?.hasAttribute('disabled')).toBe(false);
    }
  });
  it('displays the automatic dispatch warning in chart red when fresh K+ exceeds the configured threshold',()=>{
    const d=reading(data(),0.9);
    const doc=render(d);
    expect(doc.querySelector('.drone-status-danger')).not.toBeNull();
    expect(doc.documentElement.textContent).toContain('K⁺ 超标 · 等待巡飞任务');
    expect(doc.documentElement.textContent).toContain('K⁺ 0.9 > 0.4 μg/m³');
    expect(button(doc,'立即执行任务')?.hasAttribute('disabled')).toBe(false);
    expect(button(render(d,false),'立即执行任务')?.hasAttribute('disabled')).toBe(true);
    d.weather!.allowed=false;
    expect(button(render(d),'立即执行任务')?.hasAttribute('disabled')).toBe(false);
    expect(flightSummary(d,true,now).detail).not.toContain('天气条件未通过');
  });
  it('does not trigger an exceedance reminder for equal, missing, expired, or future readings',()=>{
    for(const [k,age] of [[0.4,1],[0,1],[null,1],[0.9,4],[0.9,-1]] as const){
      const d=reading(data(),k,age);
      expect(flightSummary(d,true,now).tone).not.toBe('danger');
      expect(flightSummary(d,true,now).needsManualLaunch).not.toBe(true);
    }
  });
  it('waits for a real automatic task and preserves cancellation and submission outcomes',()=>{
    const d=reading(data(),0.9);
    expect(flightSummary(d,true,now).title).toBe('K⁺ 超标 · 等待巡飞任务');
    expect(flightSummary(d,true,now).title).not.toContain('后起飞');
    d.flight.event=event('countdown');
    expect(render(d).querySelector('.drone-status-danger')).not.toBeNull();
    d.flight.event=event('canceled');
    expect(flightSummary(d,true,now).title).toContain('任务已取消');
    expect(flightSummary(d,true,now).needsManualLaunch).not.toBe(true);
    d.flight.event=event('submitted');
    expect(flightSummary(d,true,now).title).toContain('起飞请求已提交');
    expect(flightSummary(d,true,now).needsManualLaunch).not.toBe(true);
  });
  it('keeps verified execution visible and removes completed report prompts from the overview',()=>{
    const d=data();
    d.flight.event=event('submitted');
    expect(flightSummary(d,true,now).title).toContain('请求已提交');
    d.flight.event.statusCheckError='司空列表未识别到该任务';
    expect(flightSummary(d,true,now).detail).toContain('核查未完成');
    d.flight.event=event('flying');
    expect(flightSummary(d,true,now).title).toContain('任务执行中');
    d.flight.event=event('flight_error');
    expect(flightSummary(d,true,now).title).toContain('执飞异常');
    d.flight.event=event('completed');
    expect(flightSummary(d,true,now).title).toContain('巡飞已结束');
    expect(button(render(d),'核对资料并生成报告')).toBeUndefined();
    expect(render(d).querySelector('.drone-status-copy')).toBeNull();
    expect(button(render(d),'立即执行任务')).toBeDefined(); // Direct manual launch remains available.
    expect(flightSummary(d,true,now).title).not.toContain('正在生成');
    expect(flightSummary(d,true,now).title).toContain('巡飞已结束');
  });
  it('ticks the persisted countdown and allows cancellation while another operation is busy',async()=>{
    vi.useFakeTimers();vi.setSystemTime(now);
    const {window}=parseHTML('<html><body><div id="root"></div></body></html>');
    vi.stubGlobal('window',window);vi.stubGlobal('document',window.document);vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT',true);
    const root=createRoot(window.document.getElementById('root')!);
    const d=reading(data(),0.9);d.flight.event=event('countdown');
    const action=vi.fn(async()=>true);
    try {
      await act(async()=>root.render(<DroneStatus data={d} ready started busy action={action} onFlight={()=>{}}/>));
      expect(document.body.textContent).toContain('01:05 后起飞');
      await act(async()=>vi.advanceTimersByTime(2000));
      expect(document.body.textContent).toContain('01:03 后起飞');
      expect(button(document,'取消任务')?.hasAttribute('disabled')).toBe(false);
      await act(async()=>button(document,'取消任务')!.click());
      expect(action).toHaveBeenCalledExactlyOnceWith('cancel_flight',{eventId:'test-event'});
    } finally {
      await act(async()=>root.unmount());vi.useRealTimers();vi.unstubAllGlobals();
    }
  });
  it('keeps manual launch available without K+ data, but blocks on readiness loss',()=>{
    expect(button(render(data()),'立即执行任务')?.hasAttribute('disabled')).toBe(false);
    expect(button(render(data(),false),'立即执行任务')?.hasAttribute('disabled')).toBe(true);
  });
  it('uses the persisted deadline and never invents a flying state at zero',()=>{
    const d=data();d.flight.event=event('countdown');
    expect(flightSummary(d,true,now).title).toContain('01:05 后起飞');
    expect(flightSummary(d,true,now+70000).title).toContain('等待起飞检查');
    expect(button(render(d),'取消任务')).toBeDefined();
    expect(button(render(d),'立即执行任务')).toBeUndefined();

  });
  it('permits cancellation during preparation but directs submitted and uncertain tasks to review',()=>{
    const d=data();d.flight.event=event('preparing');
    expect(button(render(d),'取消任务')).toBeDefined();
    for(const status of ['submitted','uncertain','submitting'] as const) {
      d.flight.event=event(status);const doc=render(d);
      expect(button(doc,'取消任务')).toBeUndefined();
      expect(button(doc,'立即执行任务')).toBeUndefined();
      if (status === 'submitting') expect(button(doc,'到司空核查任务 ↗')).toBeUndefined();
      else expect(button(doc,'到司空核查任务 ↗')).toBeDefined();
      expect(doc.documentElement.textContent).not.toContain('飞行中');
    }
    d.flight.event=event('canceled');
    expect(button(render(d),'立即执行任务')?.hasAttribute('disabled')).toBe(false);
  });
  it('keeps submitted and executing tasks tracked and directs users to the relevant platform',()=>{
    for(const state of ['review_pending','ready','submitted','uncertain','paused','flight_error','flying'] as const) {
      const d=data();d.flight.event=event(state);
      const doc=parseHTML(renderToStaticMarkup(<DroneStatus data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).document;
      expect(button(doc,'归档提醒')).toBeUndefined();
      expect(button(doc,'暂不执行本次任务')).toBeUndefined();
      expect(button(doc,'重新发起任务')).toBeUndefined();
      const primary=doc.querySelector('.drone-actions > .drone-launch');
      expect(primary?.textContent).toBe('到司空核查任务 ↗');
      if (state === 'ready' || state === 'review_pending') {
        expect(doc.querySelector('.drone-status-copy')?.textContent).toContain('巡飞计划 · 状态待核查');
        expect(doc.querySelector('.drone-status-copy')?.textContent).toContain(d.flight.event!.observedAt.slice(0, 16));
      }
    }
  });
  it('shows which exceedance is waiting for the older plan to be verified', () => {
    const d = data();
    d.flight.event = { ...event('review_pending'), observedAt: '2026-11-11 13:00:00', sourceHour: '2026-11-11 13:00:00' };
    d.flight.waitingHour = '2026-12-01 20:00:00';
    const doc = parseHTML(renderToStaticMarkup(<DroneStatus data={d} ready started busy={false} action={async()=>true} onFlight={()=>{}}/>)).document;
    const status = doc.querySelector('.drone-status-copy')?.textContent;
    expect(status).toContain('2026-12-01 20:00 的超标巡查正在等待');
    expect(status).toContain('核查 2026-11-11 13:00 的计划');
  });
  it('keeps one task link and hides unused actions for an uncertain flight', () => {
    const d = data(); d.flight.event = event('uncertain');
    const doc = parseHTML(renderToStaticMarkup(<MonitoringPanel data={d} ready started busy={false} action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}} />)).document;
    const task = doc.querySelector('#monitoring-task-details')!;
    expect(task.textContent).toContain('到司空核查任务');
    expect(task.textContent).toContain('继续核查并阻止重复起飞');
    expect(task.textContent).not.toContain('恢复起飞入口');
    for (const label of ['查看任务详情', '查看实时监测', '核查后重新发起', '更多 ⋯']) expect(task.textContent).not.toContain(label);
    expect(button(doc, '刷新状态')).toBeDefined();
  });
  it('keeps the FlightHub weather block visible and offers to focus its page', () => {
    const d = data(); d.flight.event = { ...event('not_flown'), statusCheckedAt: now, error: '司空平台天气阻飞：在线天气风速 12.75m/s；未继续执行' };
    const doc = render(d);
    expect(doc.querySelector('.drone-status-copy')?.textContent).toContain('司空天气阻飞');
    expect(doc.querySelector('.drone-status-copy')?.textContent).toContain('在线天气风速 12.75m/s');
    expect(button(doc, '去司空确认阻飞 ↗')).toBeDefined();
    expect(button(doc, '重新发起任务')).toBeUndefined();
  });
});


it('offers status refresh and explicit resolution for a DJI weather-blocked draft', () => {
  const d = data();
  d.flight.event = { ...event('not_flown'), error: '司空平台天气阻飞：风速过高；未继续执行' };
  const doc = render(d);
  expect(button(doc, '刷新状态')).toBeDefined();
  expect(button(doc, '核查后结束任务')).toBeDefined();
  expect(button(doc, '去司空确认阻飞 ↗')).toBeDefined();
  d.flight.event.error = '客户端天气不通过';
  expect(button(render(d), '核查后结束任务')).toBeUndefined();
});

it('shows submission checks, escalation and click evidence without enabling replay', () => {
  const d = data();
  d.flight.event = { ...event('uncertain'), submissionCheck: { since: now, attemptedAt: now, dockOnline: false } };
  const c = d.flight.event.submissionCheck!;
  expect(flightSummary(d,true,now+299999).detail).toContain('每 30 秒');
  expect(flightSummary(d,true,now+300000).detail).toContain('每 2 分钟');
  expect(flightSummary(d,true,now+1800000).detail).toContain('机场状态');
  for (const [alert, label] of [['unconfigured','管理员邮箱'], ['failed','将自动重试'], ['sent','已向管理员发送告警']] as const) {
    c.alert = alert;
    expect(flightSummary(d,true,now+3600000).detail).toContain(label);
  }
  const panel = () => renderToStaticMarkup(<MonitoringPanel data={d} busy={false} ready started action={async()=>true} onPrepare={()=>{}} onFlight={()=>{}}/>);
  expect(panel()).toContain('点击结果未知');
  expect(panel()).toContain('机场离线');
  c.clickedAt = now + 1;
  expect(panel()).toContain('已记录点击确定');
  expect(panel()).not.toContain('立即执行任务');
});
