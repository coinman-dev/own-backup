// «Очистка»'s analysis and its marks, kept while the window is open: going to
// another section and back must not lose them (owner, 2026-10-28). Nothing
// here survives closing the window — the service's own list of an analysis
// does not either (it is in memory, and the next analysis replaces it).
import { listen } from '@tauri-apps/api/event';
import type { CleanupProgress, CleanupReport, CleanupStage, CleanupTally } from './types';

export const cleanupState = $state({
  /** Per item: what the last analysis found, or what the last cleanup removed. */
  tallies: {} as Record<string, CleanupTally & { running?: string[] }>,
  /** What the numbers on screen are. */
  shown: 'none' as 'none' | 'analyze' | 'run',
  /** An analysis or a cleanup this window started is under way. */
  busy: null as 'analyze' | 'run' | null,
  /** While it is: the item being worked on, and what it is doing when the
   *  service said (DISM's steps take minutes with no count to show). */
  current: null as { item: string; stage: CleanupStage | null; since: number } | null,
  report: null as CleanupReport | null,
  /** «Отмена» was pressed: a step ending now was cut short, not finished. */
  cancelling: false,
  /** The users or options changed after an analysis. */
  stale: false,
  /** Per item: the files of the analysis' list unticked in its window. */
  excluded: {} as Record<string, Map<string, number>>,
  /** Items whose list was opened since the analysis (for the steps shown). */
  reviewed: new Set<string>(),
});

// How long DISM's steps took the last time they ran to the end, to say how
// long the one under way may still take. DISM's own percent is no use for
// that: on 09.12.2026 its analysis reached 97.7 % in 23 seconds and stood
// there for the remaining five minutes. Its times vary too (13:43, 10:42,
// 5:56 and 5:24 that same morning), so what is shown is "about", from the
// last time. The second count after a cleanup is the same DISM call as the
// analysis, and shares its time.
const DISM_TIMES_KEY = 'cleanupDismMs';
type DismCall = 'analyze' | 'cleanup';

function dismCall(stage: CleanupStage | null | undefined): DismCall | null {
  if (stage === 'store_analyze' || stage === 'store_recount') return 'analyze';
  if (stage === 'store_cleanup') return 'cleanup';
  return null;
}

function dismTimes(): Partial<Record<DismCall, number>> {
  try {
    const v = JSON.parse(localStorage.getItem(DISM_TIMES_KEY) ?? '{}');
    return v && typeof v === 'object' ? v : {};
  } catch {
    return {};
  }
}

/** How long the DISM step `stage` took the last time, in ms; `null` when
 *  it never ran to the end in this window, or `stage` is not DISM's. */
export function lastDismMs(stage: CleanupStage | null | undefined): number | null {
  const call = dismCall(stage);
  const ms = call ? dismTimes()[call] : undefined;
  return typeof ms === 'number' && ms > 0 ? ms : null;
}

/** The step under way has ended: remember how long it took, if it is DISM's. */
export function closeCleanupStep(now = Date.now()): void {
  const c = cleanupState.current;
  const call = dismCall(c?.stage);
  if (!c || !call || cleanupState.cancelling) return;
  try {
    localStorage.setItem(DISM_TIMES_KEY, JSON.stringify({ ...dismTimes(), [call]: now - c.since }));
  } catch {
    /* no storage: no estimate next time */
  }
}

let listening = false;

/** Hear the service's progress for the whole life of the window, not only
 *  while «Очистка» is open: a step that ends while another section is shown
 *  is otherwise never seen to end, and its time would be counted wrong. */
export async function listenCleanup(): Promise<void> {
  if (listening) return;
  listening = true;
  await listen<CleanupProgress>('cleanup-progress', (e) => {
    const p = e.payload;
    if (!cleanupState.busy || p.mode !== cleanupState.busy) return;
    const now = Date.now();
    // A report of what the item is busy with counts nothing: kept apart, so
    // an item being measured does not read as «nothing found».
    const stage = p.stage ? (p.stage === 'started' ? null : p.stage) : null;
    const c = cleanupState.current;
    if (p.stage || c?.item !== p.item) {
      if (!c || c.item !== p.item || c.stage !== stage) {
        closeCleanupStep(now);
        cleanupState.current = { item: p.item, stage, since: now };
      }
    } else if (c?.stage) {
      // The item's count: its DISM step is over.
      closeCleanupStep(now);
      cleanupState.current = { item: p.item, stage: null, since: now };
    }
    if (!p.stage) cleanupState.tallies = { ...cleanupState.tallies, [p.item]: p };
  });
}
