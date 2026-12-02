// tabs.reload resolves before navigation commits. Listen before requesting it
// so an old document that still reports "complete" cannot satisfy the wait.
export async function reloadForRead(chrome, tab, timeoutMs = 20000) {
  const expected = tab.url;
  const verify = current => {
    if (current.url !== expected || (current.pendingUrl && current.pendingUrl !== expected)) {
      throw new Error('读取期间页面已切换，请检查登录状态后重试');
    }
  };
  verify(await chrome.tabs.get(tab.id));
  await new Promise((resolve, reject) => {
    const finish = error => {
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(updated);
      if (error) reject(error); else resolve();
    };
    const updated = (id, change) => {
      if (id !== tab.id) return;
      if (change.url && change.url !== expected) finish(new Error('刷新期间页面已切换，请检查登录状态'));
      else if (change.status === 'complete') finish();
    };
    const timer = setTimeout(() => finish(new Error('网站页面刷新后加载超时')), timeoutMs);
    chrome.tabs.onUpdated.addListener(updated);
    chrome.tabs.reload(tab.id).catch(finish);
  });
  verify(await chrome.tabs.get(tab.id));
}
