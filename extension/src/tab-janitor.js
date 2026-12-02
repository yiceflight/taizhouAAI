import { PLAN_URL } from './flight-plan.js';
import { WEATHER_URL } from './dji-weather.js';
import { DJI_WORKSPACE, OLD_MONITOR_TAB, PLAN_READ_TAB, PLAN_LOADING_TAB } from './dji-workspace.js';

// Every FlightHub page keeps a map, a websocket and a large SPA alive. On a
// low-spec Windows PC a few dozen of them starve the renderers the bridge
// actually reads, so pages are closed as soon as their operation is over.
const MINUTE = 60000;
export const SWEEP_ALARM = 'managed-tab-sweep';
export const SWEEP_MINUTES = 5;
export const LIMITS = {
  // A page nobody owns and nobody looked at for this long.
  unownedIdle: 10 * MINUTE,
  // The plan list a submitted draft navigated to; nothing reads it again.
  submittedGrace: 2 * MINUTE,
  // A flight page whose event the connected client no longer asks about.
  flightIdle: 30 * MINUTE,
};
const FLIGHT_KEY = /^flight-([a-f0-9-]{36})$/;
const DRAFT_URL = `${PLAN_URL}/create-plan`;
const REPORT_TAB_PREFIX = 'flight-report-tab:';
const seenKey = eventId => `flight-seen-${eventId}`;

// Pages this extension opens in the background. Unowned ones are leftovers.
export function backgroundPage(url) {
  if (!url) return false;
  // An unowned draft can be a user-edited former background tab.
  if (url.startsWith(DRAFT_URL)) return false;
  return url === PLAN_URL
    || url === PLAN_URL.replace('#/plan', '#/media') || url.startsWith(PLAN_URL.replace('#/plan', '#/media?'))
    || url === WEATHER_URL
    || /^https:\/\/aai\.airins\.cn\/sniff\/HistoryCloud\?missionId=/.test(url);
}

// `chrome` is the managed facade, whose tabs.get() moves a tab into the App
// group. `exists` must use the raw API so a stale ID can never adopt, and then
// close, one of the user's own tabs.
// Silence only means "finished" while the client is `connected`; a closed App
// must not cost the operator a draft that is waiting for confirmation.
export function createTabJanitor(chrome, { workspace, now = Date.now, busy = () => false, transient = () => [], exists = async () => false, connected = () => true } = {}) {
  const firstSeen = new Map();
  const touched = new Map();
  const remove = keys => chrome.storage.local.remove(keys).catch(() => {});
  const retire = (id, accept) => workspace ? workspace.retireLegacy(id, accept) : chrome.tabs.removeInGroup(id, accept);
  const close = tab => retire(tab.id, current => !current.active && !current.pendingUrl && current.url === tab.url).catch(() => false);

  // Called for every job that names a flight event. The client polls a live
  // event every 20 seconds, so silence means the event reached a final state.
  // Bookkeeping only: it must never fail the job it accompanies.
  async function touch(name, key, owner) {
    try {
      if (now() - (touched.get(name) || 0) < MINUTE) return;
      if (owner && !Number.isInteger((await chrome.storage.local.get(owner))[owner])) return;
      touched.set(name, now());
      await chrome.storage.local.set({ [key]: now() });
    } catch { /* The next job records the activity. */ }
  }
  const touchFlight = async eventId => {
    if (/^[a-f0-9-]{36}$/.test(eventId || '')) await touch(eventId, seenKey(eventId), `flight-${eventId}`);
  };

  // `startup` keeps the long-standing worker-start behaviour: leftovers are
  // closed without a grace period because no operation can be in flight yet.
  async function sweep({ startup = false } = {}) {
    if (busy()) return { skipped: true, closed: [] };
    if (workspace) await workspace.inspect(); // elect the surviving page before retiring legacy owners
    const all = await chrome.storage.local.get(null).catch(() => null);
    if (!all) return { skipped: true, closed: [] };
    const tabs = await chrome.tabs.query({}).catch(() => []);
    const listed = new Map(tabs.map(tab => [tab.id, tab]));
    // Returns the managed tab, null when the tab is gone, or undefined when it
    // still exists outside the App group and is therefore left alone.
    const find = async id => listed.get(id) || (await exists(id).catch(() => true) ? undefined : null);
    const ours = tab => (tab.pendingUrl || tab.url || '').startsWith('https://fh.dji.com/');
    const keep = new Set(transient());
    const online = connected();
    const closed = [];
    const stamps = {};
    const stale = [];
    const shared = all[DJI_WORKSPACE]?.tabId;
    if (Number.isInteger(shared)) keep.add(shared);

    for (const [key, value] of Object.entries(all)) {
      const eventId = key.match(FLIGHT_KEY)?.[1];
      if (!eventId || !Number.isInteger(value)) continue;
      const related = [key, `flight-review-${eventId}`, seenKey(eventId)];
      if (value === shared) continue;
      const tab = await find(value);
      if (tab === null) { stale.push(...related); continue; }
      if (!tab) continue;
      let seen = all[seenKey(eventId)];
      // Pages created by an older extension have no activity record. Start
      // their clock now instead of treating a live draft as abandoned.
      if (!Number.isFinite(seen) || !online) { seen = now(); stamps[seenKey(eventId)] = seen; }
      const claim = all[`flight-submit-${eventId}`];
      // An event's tab ID alone cannot prove who owns the current draft.
      // The operator may have edited another plan, or changed projects after
      // the original flight. Only retire the event's returned plan list.
      if (tab.pendingUrl || (ours(tab) && tab.url !== PLAN_URL)) {
        keep.add(tab.id);
        continue;
      }
      const idle = now() - seen;
      let expired;
      if (claim) {
        const age = now() - (Number.isFinite(claim.attemptedAt) ? claim.attemptedAt : 0);
        expired = age >= LIMITS.submittedGrace && (!tab.active || age >= LIMITS.flightIdle);
      } else expired = idle >= LIMITS.flightIdle;
      if (!expired || tab.active) { keep.add(tab.id); continue; }
      // The submit claim is never removed: it is what forbids a second
      // take-off request for the same event.
      // A saved ID that now shows another site is released, never closed.
      if (!ours(tab)) stale.push(...related);
      else if (await close(tab)) { closed.push(tab.id); stale.push(...related); }
      else keep.add(tab.id);
    }
    for (const key of Object.keys(all)) {
      const eventId = key.match(/^flight-(?:review|seen)-([a-f0-9-]{36})$/)?.[1];
      if (eventId && !Number.isInteger(all[`flight-${eventId}`])) stale.push(key);
    }

    // Keep legacy ownership until the first shared read has selected and
    // persisted its tab. A legacy ID may already equal the new shared ID.
    for (const [key, value] of Object.entries(all)) {
      const isReport = key.startsWith(REPORT_TAB_PREFIX);
      if (!isReport && !['weatherTabId', PLAN_READ_TAB, OLD_MONITOR_TAB].includes(key)) continue;
      const id = Number.isInteger(value) ? value : value?.tabId;
      if (!Number.isInteger(id)) continue;
      if (!Number.isInteger(shared)) { keep.add(id); continue; }
      if (id === shared) { stale.push(key); continue; }
      const tab = await find(id);
      if (tab === null) { stale.push(key); continue; }
      // A legacy ID is not proof the operator is still on the original page.
      const original = candidate => isReport
        ? candidate.url?.split('?')[0] === PLAN_URL.replace('#/plan', '#/media')
        : candidate.url === (key === 'weatherTabId' ? WEATHER_URL : PLAN_URL);
      if (!tab || keep.has(id) || tab.pendingUrl || tab.active || !original(tab)) { keep.add(id); continue; }
      const retired = await retire(id, candidate => !candidate.active && !candidate.pendingUrl && original(candidate));
      if (retired) { closed.push(id); stale.push(key); }
      else keep.add(id);
    }
    if (Number.isInteger(shared)) {
      if (Object.hasOwn(all, PLAN_LOADING_TAB)) stale.push(PLAN_LOADING_TAB);
      if (Object.hasOwn(all, 'flight-monitor-tab-used')) stale.push('flight-monitor-tab-used');
    }

    // Site health reads the lowest FlightHub project tab. While none of the
    // dedicated pages exists yet, leave one plan list for it; closing it would
    // only make the next readiness pass open another.
    const dedicated = Number.isInteger(shared) || ['weatherTabId', PLAN_READ_TAB, OLD_MONITOR_TAB]
      .some(key => Number.isInteger(all[key]) && listed.has(all[key]) && !closed.includes(all[key]));
    let spare = dedicated ? null : tabs.filter(tab => !keep.has(tab.id) && tab.url === PLAN_URL).sort((a, b) => a.id - b.id)[0]?.id;

    for (const tab of tabs) {
      if (keep.has(tab.id) || closed.includes(tab.id)) continue;
      if (tab.pendingUrl || !backgroundPage(tab.url)) { firstSeen.delete(tab.id); continue; }
      if (!firstSeen.has(tab.id)) firstSeen.set(tab.id, now());
      if (tab.id === spare || tab.active) continue;
      const since = Math.max(Number.isFinite(tab.lastAccessed) ? tab.lastAccessed : 0, firstSeen.get(tab.id));
      if (!startup && now() - since < LIMITS.unownedIdle) continue;
      if (await close(tab)) { closed.push(tab.id); firstSeen.delete(tab.id); }
    }
    for (const id of [...firstSeen.keys()]) if (!listed.has(id)) firstSeen.delete(id);
    if (Object.keys(stamps).length) await chrome.storage.local.set(stamps).catch(() => {});
    if (stale.length) await remove([...new Set(stale)]);
    return { skipped: false, closed };
  }
  return { sweep, touchFlight };
}
