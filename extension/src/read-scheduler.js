// Keep this allowlist aligned with bridge.rs::read_job. UI-driving reads (for
// example plan-table pagination) deliberately remain in the serial lane.
export function readOnlyJob(job) {
  return ['site-health', 'jiangsu-health', 'airins-health-open', 'dji-health-open', 'jiangsu-hourly', 'dji-routes', 'capture'].includes(job?.type);
}
// Match bridge.rs::workspace_job, including generic operations on the managed DJI page.
export function workspaceJob(job) {
  const type = typeof job?.type === 'string' ? job.type : '';
  if (type.startsWith('dji-') || type === 'flight-dji-list' || type === 'flight-dji-image' || job?.djiWorkspace === true) return true;
  if (type !== 'open-business-site' || typeof job.url !== 'string') return false;
  try { return new URL(job.url).origin === 'https://fh.dji.com'; }
  catch { return false; }
}
// A low-spec Windows machine can run out of renderer/GPU memory when several
// CDP evaluations start at once. Keep this small even if an older native
// client sends a larger batch; the native bridge applies the same limit.
export const MAX_PARALLEL_READS = 3;
export function createReadScheduler(execute, wake) {
  const pending = new Map();
  const running = new Set();
  const completed = new Map();
  let reads = 0, serial = false, workspace = false, wakeQueued = false;

  function drain() {
    let workspaceReserved = workspace;
    for (const [id, job] of pending) {
      if (serial && reads >= MAX_PARALLEL_READS) break;
      const usesWorkspace = workspaceJob(job);
      // An older workspace job blocked on a read/serial slot keeps its place.
      // Jobs on other sites can continue using any remaining capacity.
      if (usesWorkspace && workspaceReserved) continue;
      if (usesWorkspace) workspaceReserved = true;
      const read = readOnlyJob(job);
      if (read ? reads >= MAX_PARALLEL_READS : serial) continue;

      pending.delete(id);
      running.add(id);
      if (read) reads++; else serial = true;
      if (usesWorkspace) workspace = true;
      void Promise.resolve().then(() => execute(job)).catch(() => {}).finally(() => {
        running.delete(id);
        // A delayed heartbeat response can contain an ID whose completion was
        // already posted. Keep it at least through its execution deadline.
        completed.set(id, Math.max(Date.now() + 120000, Number.isFinite(job.expiresAt) ? job.expiresAt : 0));
        if (read) reads--; else serial = false;
        if (usesWorkspace) workspace = false;
        drain();
        if (!wakeQueued) {
          wakeQueued = true;
          queueMicrotask(() => { wakeQueued = false; wake(); });
        }
      });
    }
  }

  return {
    busy: () => serial,
    active: () => running.size > 0,
    activeWorkspace: () => workspace,
    activeReadCount: () => reads,
    dispatch(jobs) {
      const now = Date.now();
      for (const [id, until] of completed) if (until <= now) completed.delete(id);
      for (const job of jobs) {
        const id = job?.id;
        if (id == null || pending.has(id) || running.has(id) || completed.has(id)) continue;
        pending.set(id, job);
      }
      drain();
    },
  };
}
