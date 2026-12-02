const REALTIME_URL = 'https://aai.airins.cn/sniff/Realtime';

// The Realtime page renders the parameter list as Vue elements rather than
// stable links. Match the visible label and click its nearest interactive row.
export async function selectAirinsPm25(expectedUrl) {
  const visible = (element) => element?.getClientRects?.().length > 0
    && getComputedStyle(element).visibility !== 'hidden'
    && getComputedStyle(element).display !== 'none';
  const normalize = (value) => value.replace(/[₂]/g, '2').replace(/[₅]/g, '5').replace(/\s+/g, ' ').trim();
  const deadline = Date.now() + 12000;
  let target;
  while (!target && Date.now() < deadline) {
    if (location.href !== expectedUrl) throw new Error('可飞实时页面已切换，请重新打开');
    target = [...document.querySelectorAll('button,[role="button"],li,div,span')]
      .filter(element => /^PM2[._\s-]*5(?:\s*\(.*\))?$/i.test(normalize(element.textContent || '')))
      .filter(visible)
      .sort((a, b) => (a.textContent || '').length - (b.textContent || '').length)[0];
    if (!target) await new Promise(resolve => setTimeout(resolve, 1500));
  }
  if (!target) return { selected: false, label: null };
  const clickable = target.closest('button,[role="button"],li') || target;
  clickable.click();
  return { selected: true, label: (target.textContent || '').trim().slice(0, 80) };
}

export { REALTIME_URL };
