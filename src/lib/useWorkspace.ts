import { useCallback, useEffect, useRef, useState } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { applyPluginRequirement } from './pluginCompatibility';
import type { BridgeStatus, MonitorView, Readiness } from './workspace';
export function useWorkspace() {
  const [bridge, setBridge] = useState<BridgeStatus | null>(null);
  const [readiness, setReadiness] = useState<Readiness | null>(null);
  const [monitor, setMonitor] = useState<MonitorView | null>(null);
  const [error, setError] = useState('');
  const [pollError, setPollError] = useState('');
  const failedAction = useRef<{ command: string; eventId?: unknown; at: number } | null>(null);
  const [acting, setActing] = useState(false);
  const lock = useRef(false);
  const pendingActions = useRef(0);
  const startup = useRef({ failures: 0, retryAt: 0 });
  const [startupReset, setStartupReset] = useState(0);
  const refresh = useCallback(async () => {
    if (!isTauri()) { setPollError('请使用桌面客户端完成插件配置和监测。'); return; }
    try {
      const [b, r, m] = await Promise.all([invoke<BridgeStatus>('get_bridge_status'), invoke<Readiness>('get_readiness'), invoke<MonitorView>('get_monitoring')]);
      setBridge(b); setReadiness(applyPluginRequirement(r, b)); setMonitor(m); setPollError('');
      const failure = failedAction.current;
      if (failure?.command === 'refresh_flight_status') {
        const event = [m?.flight.event, ...(m?.flight.records ?? [])].find(event => event?.id === failure.eventId);
        // Reading local state is not itself recovery. Require a newer successful
        // platform observation for this exact task (including archived tasks).
        if (event && !event.statusCheckError && (event.statusCheckedAt ?? 0) > failure.at) {
          failedAction.current = null; setError('');
        }
      }
    } catch { setReadiness(null); setBridge(null); setMonitor(null); setPollError('无法读取客户端状态，请重新检测；如持续失败，请重启客户端。'); }
  }, []);
  useEffect(() => {
    const onVisible = () => { if (document.visibilityState === 'visible') void refresh(); };
    const onFocus = () => { void refresh(); };
    void refresh();
    const timer = setInterval(() => void refresh(), 2000);
    document.addEventListener('visibilitychange', onVisible);
    window.addEventListener('focus', onFocus);
    return () => {
      clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
      window.removeEventListener('focus', onFocus);
    };
  }, [refresh]);
  const action = useCallback(async (command: string, args?: Record<string, unknown>) => {
    const priority = command === 'cancel_flight';
    if (lock.current && !priority) return false;
    if (!priority) lock.current = true;
    pendingActions.current += 1; setActing(true); setError(''); failedAction.current = null;
    try {
      await invoke(command, args);
      if (command === 'start_workspace') startup.current = { failures: 0, retryAt: 0 };
      await refresh(); return true;
    } catch (e) {
      if (command === 'start_workspace') {
        const delay = [60, 180, 300][Math.min(startup.current.failures++, 2)];
        startup.current.retryAt = Date.now() + delay * 1000;
      }
      failedAction.current = { command, eventId: args?.eventId, at: Date.now() };
      setError(String(e));
      await refresh();
      return false;
    } finally { if (!priority) lock.current = false; pendingActions.current -= 1; setActing(pendingActions.current > 0); }
  }, [refresh]);
  useEffect(() => {
    if (!readiness?.pluginReady || !(readiness.monitoringReady ?? readiness.ready) || readiness.started ||
        monitor?.enabled === false || (readiness.checking && !readiness.monitoringReady) || acting || lock.current || Date.now() < startup.current.retryAt) return;
    void action('start_workspace', { automatic: true });
  }, [readiness, monitor?.enabled, acting, action, startupReset]);
  const resetStartup = useCallback(() => {
    // Clearing local data resets the native workspace. Allow the same client
    // session to perform its initial monitoring sync again after that reset.
    startup.current = { failures: 0, retryAt: 0 };
    setStartupReset(value => value + 1);
  }, []);
  const dismissError = useCallback(() => { failedAction.current = null; setError(''); }, []);
  const retryAt = !readiness?.started && monitor?.enabled !== false ? startup.current.retryAt : 0;
  return { retryAt, dismissError, canDismissError: !!error && !pollError, bridge, readiness, monitor, error: pollError || error, acting, action, refresh, resetStartup };
}
