import { isExceedanceMission, type FlightSummary, type PatrolTask } from './flightReport';
import { hourTime, triggerReading, type StationReadings } from './workspace';

export const skipNotices = {
  normal: '未见超标或异常照片，未自动发信',
  missing: '监测数据不足，未自动发信',
} as const;
type SkipReason = keyof typeof skipNotices;

export function autoEmailDecision(task: PatrolTask, report: FlightSummary, station?: StationReadings | null): 'send' | SkipReason {
  // Delayed flights can outlive the monitoring reading that triggered them.
  if (task.localEvent?.source === 'auto' || (report.issueCount ?? 0) > 0) return 'send';
  const flight = task.djiTask?.mission ?? report.mission ?? task.mission;
  if (!task.localEvent?.source && flight && isExceedanceMission(flight)) return 'send';
  if (!flight || !station) return 'missing';
  const rows = station.rows.filter(row => hourTime(row.time) <= flight.startTime);
  const reading = triggerReading({ ...station, rows }, flight.startTime);
  if (reading.exceeded) return 'send';
  if ((station.settings.potassiumEnabled !== false && !reading.potassiumValid)
    || (station.settings.pm25Enabled !== false && !reading.pm25Valid)) return 'missing';
  return 'normal';
}

const storageKey = 'taizhou.report-email-skips.v1';
export function readEmailSkips(): Record<string, SkipReason> {
  try {
    const entries = JSON.parse(window.localStorage.getItem(storageKey) ?? '{}');
    return Object.fromEntries(Object.entries(entries).filter(([, value]) => value === 'normal' || value === 'missing')) as Record<string, SkipReason>;
  } catch { return {}; }
}

export function saveEmailSkips(entries: Record<string, SkipReason>) {
  try { window.localStorage.setItem(storageKey, JSON.stringify(entries)); }
  catch { /* Keep notices for the current session when storage is unavailable. */ }
}
