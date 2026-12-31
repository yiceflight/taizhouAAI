import React, { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { parseHTML } from 'linkedom';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { AutostartSetting } from '../src/components/AutostartSetting';
const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ipc);
let root: Root;
function Harness() {
  const [busy, setBusy] = useState(false);
  return <AutostartSetting busy={busy} onBusy={setBusy} />;
}
const mount = async () => { await act(async () => root.render(<Harness />)); };
const toggle = () => document.querySelector<HTMLButtonElement>('[role=switch]')!;
beforeEach(() => {
  const { window } = parseHTML('<html><body><div id="root"></div></body></html>');
  vi.stubGlobal('window', window); vi.stubGlobal('document', window.document); vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  root = createRoot(document.getElementById('root')!);
  ipc.invoke.mockReset();
});
afterEach(async () => { await act(async () => root.unmount()); vi.unstubAllGlobals(); });
it('reads the OS setting without changing it and applies both explicit choices', async () => {
  ipc.invoke.mockResolvedValueOnce(false).mockResolvedValueOnce(true).mockResolvedValueOnce(false);
  await mount();
  expect(ipc.invoke.mock.calls).toEqual([['get_autostart']]);
  for (const enabled of [true, false]) {
    await act(async () => toggle().click());
    expect(ipc.invoke).toHaveBeenLastCalledWith('set_autostart', { enabled });
    expect(toggle().getAttribute('aria-checked')).toBe(String(enabled));
  }
});
it('reads back after failure and never shows an unconfirmed change', async () => {
  ipc.invoke.mockResolvedValueOnce(false).mockRejectedValueOnce('权限不足').mockResolvedValueOnce(false);
  await mount(); await act(async () => toggle().click());
  expect(document.body.textContent).toContain('权限不足');
  expect(ipc.invoke).toHaveBeenLastCalledWith('get_autostart');
  expect(toggle().getAttribute('aria-checked')).toBe('false');
});
it('keeps the test channel isolated', async () => {
  ipc.invoke.mockResolvedValue(null);
  await mount();
  expect(toggle().disabled).toBe(true);
});
