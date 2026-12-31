import { useEffect, useRef, type ReactNode } from 'react';
import { targetSites, type TargetSite } from '../config/sites';
import type { BridgeStatus, Readiness } from '../lib/workspace';
import { SetupPanel } from './SetupPanel';

export type EnvironmentCheckProps = {
  bridge?: BridgeStatus | null;
  state: Readiness | null;
  busy: boolean;
  error?: string;
  onCheck: () => void;
  openSite: (site: TargetSite) => void;
};

export function environmentPassed(state: Readiness | null) {
  return !!state?.pluginReady && !state.pluginUpdateRequired && (state.monitoringReady ?? state.sites.some(site => site.id === 'map' && site.state === 'ready'));
}

export function RequiredSetupDialog({ environment, update }: { environment?: EnvironmentCheckProps; update?: ReactNode }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const blocked = !!update || (!!environment && !environmentPassed(environment.state));
  useEffect(() => {
    const element = dialog.current;
    if (blocked && element && !element.open) element.showModal();
    else if (!blocked && element?.open) element.close();
  }, [blocked]);
  if (!blocked) {
    if (!environment) return null;
    const missing = targetSites.filter(site => site.id !== 'map' && !environment.state?.sites.some(health => health.id === site.id && health.state === 'ready'));
    if (!missing.length) return null;
    return <div className="platform-warning" role="status">{missing.map(site => <button key={site.id} className="text-button" onClick={() => environment.openSite(site)}>
      {site.id === 'dji' ? '司空未就绪，巡查受限' : '可飞未就绪，完整报告受限'} ↗
    </button>)}<button className="text-button" disabled={environment.busy || environment.state?.checking} onClick={environment.onCheck}>重新检查</button></div>;
  }
  const state = environment?.state;
  return <dialog ref={dialog} className="required-setup-dialog" aria-labelledby="required-setup-title" aria-describedby="required-setup-description" aria-modal="true" onCancel={event => event.preventDefault()}>
    <header className="required-setup-header">
      <span className="required-setup-icon" aria-hidden="true">!</span>
      <div className="required-setup-heading"><h2 id="required-setup-title">{update ? '请先更新客户端' : '请先完成运行环境检查'}</h2>
        <p id="required-setup-description">{update ? '发现新版本，请下载更新并重启客户端，再继续检查运行环境。' : '插件和江苏大气站验证通过后自动进入工作台。巡查还需司空就绪，完整报告还需可飞就绪。'}</p></div>
      {environment && <button className="secondary-button required-setup-recheck" disabled={environment.busy || state?.checking} onClick={environment.onCheck}>{state?.checking ? '正在检查…' : '重新检查环境'}</button>}
    </header>
    <div className="required-setup-body">
      {update}
      {environment && <>
        {environment.error && <p className="notice warning" role="alert">{environment.error}</p>}
        <SetupPanel {...environment} />
      </>}
    </div>

  </dialog>;
}
