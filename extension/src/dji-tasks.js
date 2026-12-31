// Fixed, read-only FlightHub list API, executed in an existing project page.
// Credentials stay in that page and are sent only to the fixed DJI API origin.
export async function readDjiTasks(expectedUrl, options = {}) {
  const projectId = 'c7ea6bbc-110d-4dc9-ac75-4653ebbbca49';
  const projectPath = `/organization/b9fb201d-b230-433d-a1d5-e47736ca06f0/project/${projectId}`;
  const origin = 'https://es-flight-api-cn.djigate.com';
  if (location.href !== expectedUrl || location.origin !== 'https://fh.dji.com' || location.pathname.replace(/\/$/, '') !== projectPath) throw new Error('司空任务项目不匹配');
  if (globalThis.CURRENT_BE_ENV_CONFIG?.server_url && globalThis.CURRENT_BE_ENV_CONFIG.server_url !== origin) throw new Error('请使用司空中国区服务');
  const token = localStorage.getItem('x-user-token');
  const auth = token ? null : localStorage.getItem('x-auth-token');
  if (!token && !auth) throw new Error('请在 Chrome 登录司空后同步任务');
  // The list endpoint carries the task identity and execution receipt, while
  // the rendered row carries the human-facing type and route columns. Keep
  // both sources together so the client can reproduce the same row the user
  // sees in 司空 instead of inventing a local route or task type.
  const visibleRows = async (deadline, firstPage) => {
    if (typeof document === 'undefined') return new Map();
    const rows = new Map();
    let date = '';
    const clean = value => String(value || '').replace(/\s+/g, ' ').trim();
    const readPartialReason = async row => {
      const icon = row.querySelector?.('.status-box .info-icon, .info-icon');
      if (!icon || typeof icon.click !== 'function') return undefined;
      try {
        icon.click();
        // Ant's tooltip is rendered on the next event loop turn. Keep this
        // read-only and bounded; a missing tooltip must not fail task sync.
        await new Promise(resolve => setTimeout(resolve, 50));
        const tooltipNodes = [...document.querySelectorAll('.plan-app-ant-tooltip-inner')];
        const fallbackNodes = tooltipNodes.length ? tooltipNodes : [...document.querySelectorAll('[role="tooltip"]')];
        const tips = fallbackNodes
          .filter(element => typeof element.getClientRects !== 'function' || element.getClientRects().length)
          .map(element => clean(element.textContent))
          .filter(Boolean);
        return tips.at(-1)?.slice(0, 2000) || undefined;
      } catch {
        return undefined;
      } finally {
        try { icon.click(); } catch { /* optional transient tooltip cleanup */ }
      }
    };
    const clock = value => {
      const text = clean(value).replace(/--/g, '');
      return /^(?:[01]\d|2[0-3]):[0-5]\d$/.test(text) ? text : '';
    };
    const timestamp = (day, value) => {
      const time = clock(value);
      if (!day || !time) return 0;
      const parsed = Date.parse(`${day}T${time}:00+08:00`);
      return Number.isFinite(parsed) ? parsed : 0;
    };
    const readClock = (group, selector) => timestamp(date, group?.querySelector(selector)?.textContent);
    // A cold plan page may initially contain only a date separator. Give
    // task cells a brief opportunity to appear, within the first read's budget.
    const tableRows = () => [...document.querySelectorAll('tbody tr, tr[role="row"]')];
    const hasTaskCells = row => row.querySelector?.('.plan-name-wrapper, .action-box')
      || row.querySelectorAll?.('.duration-box .time-content')?.length > 0;
    const readMedia = row => {
      const cell = row.querySelector?.('.media-td') || [...(row.children || [])].find(cell =>
        cell.tagName === 'TD' && /上传结束|上传中|无媒体文件/.test(cell.textContent));
      const text = clean(cell?.textContent).normalize('NFKC');
      if (text.includes('无媒体文件')) return { noMedia: true };
      const counts = text.match(/\(\s*(\d+)\s*\/\s*(\d+)\s*\)/);
      const ready = text.includes('上传结束') ? true : text.includes('上传中') ? false : undefined;
      if (counts) return { uploaded: Number(counts[1]), expected: Number(counts[2]), ready };
      return ready === undefined ? undefined : { ready };
    };
    // Wait only for matching rows that still need an upload receipt. Other
    // tables or an already complete API response need no additional delay.
    const awaitingMedia = new Set(firstPage.filter(task => task.status !== 1 && task.status !== 7
      && task.media_upload_status !== 2 && (task.folder_id || task.media_upload_status !== 0))
      .map(task => task.uuid));
    const pendingMedia = row => awaitingMedia.has(row.getAttribute?.('data-row-key')) && !readMedia(row);
    let snapshot = tableRows();
    while (Date.now() < deadline && (!snapshot.some(hasTaskCells) || snapshot.some(pendingMedia))) {
      await new Promise(resolve => setTimeout(resolve, Math.min(200, deadline - Date.now())));
      snapshot = tableRows();
    }
    if (location.href !== expectedUrl) throw new Error('任务读取期间页面已切换，请重试');
    for (const row of snapshot) {
      const cells = [...(row.children || [])].filter(cell => cell.tagName === 'TD');
      const groups = [...(row.querySelectorAll?.('.duration-box .time-content') || [])];
      // A date separator is a keyed row too, but it has no execution cells.
      // Do not let it overwrite the current date or enter the visible-row map.
      const isTaskRow = groups.length > 0 || !!row.querySelector?.('.plan-name-wrapper, .action-box');
      if (!isTaskRow) {
        const heading = clean(row.textContent);
        const match = heading.match(/^(\d{4}-\d{2}-\d{2})\s*(?:今天|昨天)?$/);
        if (match) date = match[1];
        continue;
      }
      const key = row.getAttribute('data-row-key');
      if (!key) continue;
      rows.set(key, {
        plannedStartTime: readClock(groups[0], '.start-time'),
        actualStartTime: readClock(groups[1], '.start-time'),
        actualEndTime: readClock(groups[1], '.end-time'),
        taskType: clean(cells[3]?.textContent),
        planName: clean(cells.find(cell => cell.querySelector?.('.plan-name-wrapper'))?.textContent || cells[4]?.textContent),
        // The route is a link in the current FlightHub table. Prefer that
        // semantic cell so an added checkbox/device column cannot shift it;
        // retain the historical index fallback for older page revisions and
        // the lightweight test DOM.
        routeName: clean(cells.find(cell => cell.querySelector?.('a'))?.textContent || cells[5]?.textContent),
        media: readMedia(row),
      });
    }
    for (const [key, row] of rows) {
      const source = snapshot.find(candidate => candidate.getAttribute?.('data-row-key') === key);
      if (!source || !source.textContent?.includes('部分执行')) continue;
      const reason = await readPartialReason(source);
      if (reason) row.partialReason = reason;
    }
    return rows;
  };
  const request = async page => {
    const query = new URLSearchParams({ source: '0', media_upload_type: '0', 'sn[]': 'AHRXNBN00A029A', page: String(page), page_size: '50', flight_task_status: '2', list_type: '0' });
    let response;
    try {
      response = await fetch(`${origin}/task/api/v2/workspaces/${projectId}/flight-tasks?${query}`, {
        method: 'GET', credentials: 'omit', cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(8000),
        headers: token ? { 'X-User-Token': token } : { 'X-Auth-Token': auth },
      });
    } catch { throw new Error('司空任务接口暂时无法连接，请稍后重试'); }
    if (!response.ok) throw new Error(`司空任务接口 HTTP ${response.status}，请检查登录和项目权限`);
    const result = await response.json().catch(() => { throw new Error('司空任务响应格式无效'); });
    if ([200401, 401, 44001].includes(result.code)) throw new Error('司空登录已过期，请重新登录后同步任务');
    if (result.code !== 0) throw new Error('司空任务接口拒绝访问，请检查项目权限');
    const data = result.data;
    if (!Array.isArray(data?.list) || data.list.length > 50 || data.pagination?.page !== page || data.pagination?.page_size !== 50
        || !Number.isSafeInteger(data.pagination?.total) || data.pagination.total < 0) throw new Error('司空任务分页响应格式已变化');
    if (data.list.length !== Math.max(0, Math.min(50, data.pagination.total - (page - 1) * 50))) throw new Error('司空任务分页记录不完整，请稍后重试');
    if (location.href !== expectedUrl) throw new Error('任务读取期间页面已切换，请重试');
    return data;
  };
  let visible = new Map();
  const normalize = row => {
    const states = { 1: '执行失败', 4: '执行终止', 5: '执行成功', 7: '执行失败', 8: '部分执行' };
    if (row.prj_uuid !== projectId || row.sn !== 'AHRXNBN00A029A' || !states[row.status]
        || typeof row.uuid !== 'string' || !/^[a-f0-9-]{36}$/.test(row.uuid) || typeof row.name !== 'string' || !row.name.trim()) throw new Error('司空任务身份或执行状态不匹配');
    // Keep minute precision compatible with previously persisted DOM receipts.
    const stamp = value => typeof value === 'string' && Number.isFinite(Date.parse(value)) ? Math.floor(Date.parse(value) / 60000) * 60000 : 0;
    const rendered = visible.get(row.uuid);
    // Prefer dated API timestamps. Rendered clocks share a date heading even
    // when a flight lands after midnight.
    const startTime = stamp(row.run_at) || rendered?.actualStartTime || 0;
    const completed = stamp(row.completed_at);
    let endTime = completed || rendered?.actualEndTime || 0;
    if (!completed && endTime && endTime < startTime && endTime + 86400000 <= Date.now()) endTime += 86400000;
    const plannedStartTime = stamp(row.begin_at) || rendered?.plannedStartTime || 0;
    const actualTimeMissing = !startTime || !endTime || endTime <= startTime;
    if (!plannedStartTime || endTime > Date.now() || (!actualTimeMissing && endTime - startTime >= 86400000)) throw new Error('司空任务时间无效');
    const folder = row.folder_info;
    const apiCount = folder?.expected_file_count, apiUploaded = folder?.uploaded_file_count;
    const validCount = value => Number.isSafeInteger(value) && value >= 0;
    if ((apiCount !== undefined && !validCount(apiCount)) || (apiUploaded !== undefined && !validCount(apiUploaded))) throw new Error('司空媒体计数无效');
    const mediaFolderValue = Number(row.folder_id);
    const mediaFolderId = Number.isSafeInteger(mediaFolderValue) && mediaFolderValue > 0 ? mediaFolderValue : null;
    const renderedMedia = rendered?.media;
    const renderedHasCounts = renderedMedia && validCount(renderedMedia.uploaded) && validCount(renderedMedia.expected)
      && (renderedMedia.uploaded > 0 || renderedMedia.expected > 0);
    const apiHasCounts = validCount(apiUploaded) && validCount(apiCount) && (apiUploaded > 0 || apiCount > 0);
    const uploaded = renderedHasCounts ? renderedMedia.uploaded : apiHasCounts ? apiUploaded : undefined;
    const count = renderedHasCounts ? renderedMedia.expected : apiHasCounts ? apiCount : undefined;
    const hasCounts = validCount(count) && validCount(uploaded) && (count > 0 || uploaded > 0);
    // Same terminal/no-media rule as FlightHub, but incomplete actual times
    // must never trigger an automatic flight report.
    // FlightHub can render the upload result before folder_info is present in
    // the list response. Only an explicit no-media receipt may mark a task as
    // empty; unknown counts must not become a misleading 0/0 in the client.
    const noMedia = renderedMedia?.noMedia === true
      || (!renderedMedia && !mediaFolderId && !hasCounts && row.media_upload_status === 0);
    const uploadedAll = renderedMedia?.ready ?? (hasCounts ? count > 0 && uploaded >= count : row.media_upload_status === 2);
    // FlightHub's task table reads wayline.name from this same list response.
    // Multi-wayline executions display the ordered progress names joined by 、.
    // Read every API page, independent of the visible tab's filters/pagination.
    const text = value => typeof value === 'string' ? value.trim() : '';
    const progressNames = row.wayline_count > 1 && Array.isArray(row.wayline_progress)
      ? row.wayline_progress.map(item => text(item?.name)).filter(Boolean) : [];
    const routeName = progressNames.join('、') || text(row.wayline?.name)
      || text(row.route_name) || text(row.flight_route_name) || text(row.template_name)
      || text(rendered?.routeName);
    const taskType = String(rendered?.taskType || row.task_type || row.taskType || row.flight_task_type || '').trim();
    const missionName = String(rendered?.planName || row.name).trim();
    return { taskId: row.uuid, mediaFolderId, plannedStartTime, actualTimeMissing,
      routeName: routeName || undefined, taskType: taskType || undefined,
      ...(rendered?.partialReason ? { partialReason: rendered.partialReason } : {}),
      ...(validCount(uploaded) ? { mediaUploadedCount: uploaded } : {}),
      ...(validCount(count) ? { mediaExpectedCount: count } : {}),
      mission: { missionId: 0, missionName, startTime, endTime, geoLocation: '' },
      status: states[row.status], noMedia, mediaReady: !actualTimeMissing && (noMedia || uploadedAll) };
  };
  // The validated API page is the source of task records. Its request starts
  // even if FlightHub hasn't rendered the table or another panel is spinning.
  const rowDeadline = Date.now() + 2000;
  if (options.lookupName) {
    // No table interactions, history cursor changes or media reads on the live draft.
    const dock = async () => {
      const response = await fetch(origin + '/manage/api/v1/projects/' + projectId + '/topologies', {
        method: 'GET', credentials: 'omit', cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(8000),
        headers: token ? { 'X-User-Token': token } : { 'X-Auth-Token': auth },
      });
      if (!response.ok) return null;
      const result = await response.json();
      if (result.code !== 0 || !Array.isArray(result.data?.list)) return null;
      const docks = result.data.list.flatMap(item => item.parents || []).filter(item => item.device_sn === 'AHRXNBN00A029A');
      return docks.length === 1 && docks[0].device_model?.key === '3-3-0' && typeof docks[0].device_online_status === 'boolean'
        ? docks[0].device_online_status : null;
    };
    const [page, dockOnline] = await Promise.all([request(1).catch(() => null), options.checkDock ? dock().catch(() => null) : null]);
    if (location.href !== expectedUrl) throw new Error('任务读取期间页面已切换，请重试');
    if (!page) return { apiUnavailable: true, dockOnline };
    const matches = page.list.filter(row => typeof row?.name === 'string' && row.name.trim() === options.lookupName);
    // Check the newest page on every pass. When it misses, advance a separate
    // one-page cursor so an outage longer than 50 executions is recoverable.
    const last = Math.ceil(page.pagination.total / 50);
    let nextPage = 2;
    if (!matches.length && last > 1) {
      const index = Number.isSafeInteger(options.page) && options.page >= 2 && options.page <= last ? options.page : 2;
      const history = await request(index).catch(() => null);
      if (!history || history.pagination.total !== page.pagination.total) return { apiUnavailable: true, dockOnline };
      matches.push(...history.list.filter(row => typeof row?.name === 'string' && row.name.trim() === options.lookupName));
      nextPage = index < last ? index + 1 : 2;
    }
    if (matches.length > 1) return { conflict: true, dockOnline };
    try { return { endedTask: matches.length ? normalize(matches[0]) : null, dockOnline, nextPage }; }
    catch { return { conflict: true, dockOnline }; }
  }
  const first = await request(1);
  if (first.list.length) visible = await visibleRows(rowDeadline, first.list);
  const tasks = new Map(first.list.map(row => { const task = normalize(row); return [task.taskId, task]; }));
  const lastPage = Math.max(1, Math.ceil(first.pagination.total / 50));
  // New executions can shift every later page. Restart the historical sweep
  // when its total changes rather than silently skipping shifted records.
  const savedPage = options.cursor?.apiVersion === 1 && options.cursor.total === first.pagination.total && Number.isInteger(options.cursor.page) && options.cursor.page >= 2 ? options.cursor.page : 2;
  let page = Math.min(savedPage, lastPage + 1), historyError = null;
  const includeHistory = options.includeHistory !== false;
  const startPage = page;
  let historyChanged = false;
  if (includeHistory) {
    // At most five history requests plus the fresh first page per lease.
    for (let batch = 0; page <= lastPage && batch < 5; batch++) {
      try {
        const data = await request(page);
        if (data.pagination.total !== first.pagination.total) {
          historyChanged = true; page = 2;
          throw new Error('司空任务总数在同步期间变化，将重新读取历史任务');
        }
        if (!data.list.length && page <= Math.ceil(data.pagination.total / 50)) throw new Error('司空历史分页暂未返回记录，请稍后重试');
        for (const row of data.list) { const task = normalize(row); tasks.set(task.taskId, task); }
        page++;
      } catch (error) { historyError = error.message; break; }
    }
  }
  return { apiVersion: 1, url: `https://fh.dji.com${projectPath}#/plan`, tasks: [...tasks.values()], skipped: 0, total: first.pagination.total,
    cursor: includeHistory ? page <= lastPage ? { apiVersion: 1, page, total: first.pagination.total } : null : options.cursor ?? null,
    historyScan: includeHistory && !historyChanged ? { startPage, nextPage: page, total: first.pagination.total } : null,
    historyComplete: includeHistory && !historyError && page > lastPage, historyError };
}

// Serialized alongside both readers. An interrupted list read is usable only
// if it hasn't already seen a potentially conflicting plan.
export async function reconcileFlightStatus(url, name, checkDock, readTasks, readList, page) {
  const evidence = {};
  const [api, list] = await Promise.all([
    readTasks(url, { lookupName: name, checkDock, page }).catch(() => ({ apiUnavailable: true })),
    readList ? readList(name, url, evidence).catch(() => null) : null,
  ]);
  if (location.href !== url) throw new Error('司空核查期间页面已切换');
  const status = list?.status ?? null;
  const conflict = !!api.conflict || !!evidence.ambiguous || (!status && !!evidence.sawPlan)
    || !!(evidence.taskId && api.endedTask && evidence.taskId !== api.endedTask.taskId)
    || !!(status && api.endedTask && status !== api.endedTask.status);
  return { url, name, status, taskId: evidence.taskId, flightTime: list?.flightTime, conflict, apiUnavailable: !!api.apiUnavailable,
    endedTask: api.endedTask ?? null, nextPage: api.nextPage, dockOnline: api.dockOnline ?? null };
}
