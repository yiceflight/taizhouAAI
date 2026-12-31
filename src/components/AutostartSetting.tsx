import { invoke } from '@tauri-apps/api/core';
import { useEffect, useState } from 'react';

export function AutostartSetting({ busy, onBusy }: { busy: boolean; onBusy: (busy: boolean) => void }) {
  const [enabled, setEnabled] = useState<boolean | null>();
  const [error, setError] = useState('');
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let active = true;
    invoke<boolean | null>('get_autostart').then(value => {
      if (active) setEnabled(value);
    }).catch(reason => { if (active) setError(String(reason)); });
    return () => { active = false; };
  }, [attempt]);
  const toggle = async () => {
    if (busy || typeof enabled !== 'boolean') return;
    onBusy(true);
    setError('');
    try {
      setEnabled(await invoke<boolean>('set_autostart', { enabled: !enabled }));
    } catch (cause) {
      setError(String(cause));
      setEnabled(undefined);
      setAttempt(value => value + 1);
    } finally { onBusy(false); }
  };
  return <fieldset disabled={busy} className="settings-section"><legend>系统启动</legend>
    <div className="settings-delay"><div className="settings-delay-copy">
      <label htmlFor="start-at-login">开机自动启动</label>
      <p id="start-at-login-help">{enabled === null ? '测试版不修改系统启动项。' : '登录电脑后自动打开客户端。30 秒后插件仍未连接时，尝试打开一次 Chrome。开关立即生效。'}</p>
    </div><button id="start-at-login" type="button" role="switch" aria-label="开机自动启动" aria-describedby="start-at-login-help" className="settings-switch" aria-checked={enabled === true} disabled={busy || typeof enabled !== 'boolean'} onClick={() => void toggle()}><span /></button></div>
    {error && <p className="notice warning" role="alert">{error} {enabled === undefined && <button className="text-button" type="button" onClick={() => { setError(''); setAttempt(value => value + 1); }}>重新读取</button>}</p>}
  </fieldset>;
}
