// tabs.reload resolves before navigation commits. Listen before requesting it
// so an old document that still reports "complete" cannot satisfy the wait.
export async function reloadForRead(chrome, tab, timeoutMs = 20000, until = 'complete') {
  const expected = tab.url;
  // Shared background work must never adopt or refresh a page the operator
  // moved out of the managed group or brought to the front.
  const firstEvent = until === 'loading' || until === 'workspace';
  const currentTab = () => firstEvent ? chrome.tabs.getInGroup(tab.id) : chrome.tabs.get(tab.id);
  const verify = current => {
    if (!current || (until === 'loading' && current.active) || current.url !== expected || (current.pendingUrl && current.pendingUrl !== expected)) {
      throw new Error('读取期间页面已切换，请检查登录状态后重试');
    }
  };
  verify(await currentTab());
  await new Promise((resolve, reject) => {
    const finish = error => {
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(updated);
      if (error) reject(error); else resolve();
    };
    const updated = (id, change) => {
      if (id !== tab.id) return;
      if (change.url && change.url !== expected) finish(new Error('刷新期间页面已切换，请检查登录状态'));
      else if (change.status === 'complete' || (firstEvent && change.status === 'loading')) finish();
    };
    const timer = setTimeout(() => finish(new Error('网站页面刷新后加载超时')), timeoutMs);
    chrome.tabs.onUpdated.addListener(updated);
    chrome.tabs.reload(tab.id).catch(finish);
  });
  verify(await currentTab());
}
