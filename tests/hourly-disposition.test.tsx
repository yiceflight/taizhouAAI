import React, { act } from 'react';
import { createRoot } from 'react-dom/client';
import { parseHTML } from 'linkedom';
import { it, expect, vi } from 'vitest';
import { MonitoringPanel } from '../src/components/MonitoringPanel';
import { defaultSettings, type MonitorView } from '../src/lib/workspace';

it('opens the table and keeps later data revisions in the log under the actual disposition', async () => {
  const { window } = parseHTML('<html><body><div id="root"></div></body></html>');
  vi.stubGlobal('window', window);
  vi.stubGlobal('document', window.document);
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const root = createRoot(document.getElementById('root')!);
  const hour = '2026-12-01 15:00:00';
  const data: MonitorView = {
    enabled: true, syncing: false, lastAttempt: null, lastSuccess: null, error: null, queryThrough: null,
    settings: defaultSettings, flight: { event: null, threshold: 1 }, total: 2,
    rows: [{ time: '2026-12-01 16:00:00', potassium: null, pm25: null }, { time: hour, potassium: 1.2, pm25: 50 }],
    dispositions: { [hour]: [
      { sync: false, at: null, task: '超标巡查', title: '待人工确认', detail: '' },
      { sync: false, at: Date.now(), task: '超标巡查', title: '巡飞已完成', detail: '司空已回执' },
      { sync: false, assessment: true, at: Date.now(), task: null, title: '超标告警', detail: '第二项指标补齐' },
      { sync: true, at: Date.now(), task: null, title: '小时数据已同步', detail: '数据修订' },
    ] },
  };
  try {
    await act(async () => root.render(<MonitoringPanel data={data} busy={false} ready started action={async () => true} onPrepare={() => {}} onFlight={() => {}} />));
    await act(async () => Array.from(document.querySelectorAll('button')).find(button => button.textContent === '表格')!.click());
    const table = document.querySelector('.hourly-table')!;
    expect(table.querySelector('th:last-child')?.textContent).toBe('处置');
    expect(table.querySelector('tbody tr:first-child td:last-child')?.textContent).toContain('数据缺测');
    expect(table.querySelector('summary')?.textContent).toBe('巡飞已完成4 条记录');
    expect(table.querySelectorAll('li')).toHaveLength(4);
    expect(table.querySelector('li')?.textContent).toContain('历史回执 · 时间未记录');
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
