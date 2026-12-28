// «Обновление SSD»: the volumes, the check under way with its map, the last
// result — kept while the window is open, so going to another section and
// back loses nothing. A check outlives the window: the service goes on with
// it, and a window that opens in the middle asks for the whole map (`state`),
// an administrator's or not.
import { listen } from '@tauri-apps/api/event';
import { api } from './api';
import type { SsdEvent, SsdLastBrief, SsdLastScan, SsdMapSnapshot, SsdMapTotals, SsdPreflight, SsdProgress, SsdVolumeRow } from './types';

export const ssd = $state({
  /** The window is an administrator's; `null` until the service said. */
  admin: null as boolean | null,
  volumes: null as SsdVolumeRow[] | null,
  loading: false,
  /** The volume whose check or result is shown. */
  selected: null as string | null,
  /** The check under way, this window's or not. */
  running: null as { mode: 'scan' | 'refresh'; volume: string; started_at: string; progress: SsdProgress | null } | null,
  /** «Проверить» was pressed here and the check has not started yet: it
   *  waits for the machine's slot (half a minute at most, then the service
   *  says what holds it). */
  waiting: null as string | null,
  cancelling: false,
  /** What a refresh of `selected` would do: its warnings are shown, and
   *  nothing starts before the person agrees. */
  preflight: null as SsdPreflight | null,
  asking: false,
  /** The last check of `selected`. */
  last: null as SsdLastScan | null,
  /** The check that ended while this window was open, in short: all that a
   *  window without an administrator's rights is told of its result. */
  ended: null as { volume: string; last: SsdLastBrief } | null,
  error: '',
  /** Bumped when `ssdMap` changed: the map is not reactive cell by cell. */
  mapTick: 0,
});

/** The map: up to 16384 cells, one state each (0 free … 7 still slow).
 *  Kept after the check ends, until another starts. */
export const ssdMap = {
  volume: '',
  cells: new Uint8Array(0),
  cellBytes: 0,
  volumeBytes: 0,
  current: [] as number[],
  writing: [] as number[],
  totals: null as SsdMapTotals | null,
  /** The last changes applied. */
  seq: 0,
};

function setMap(volume: string, snap: SsdMapSnapshot): void {
  const cells = new Uint8Array(snap.cells.length);
  for (let i = 0; i < cells.length; i++) cells[i] = snap.cells.charCodeAt(i) - 48;
  Object.assign(ssdMap, {
    volume,
    cells,
    cellBytes: snap.cell_bytes,
    volumeBytes: snap.volume_bytes,
    current: snap.current,
    writing: snap.writing,
    totals: snap.totals,
    seq: snap.seq,
  });
  ssd.mapTick++;
}

export async function loadVolumes(): Promise<void> {
  ssd.loading = true;
  try {
    ssd.volumes = await api.ssdVolumes();
    if (!ssd.selected || !ssd.volumes.some((v) => v.volume === ssd.selected)) {
      ssd.selected = ssd.volumes.find((v) => !v.unsuitable)?.volume ?? null;
    }
  } catch (e) {
    ssd.error = String(e);
  } finally {
    ssd.loading = false;
  }
}

export async function loadLast(volume: string): Promise<void> {
  try {
    const last = await api.ssdLast(volume);
    if (ssd.selected === volume) ssd.last = last;
  } catch (e) {
    ssd.error = String(e);
  }
}

let asking: Promise<void> | null = null;

/** The check under way, with its whole map. `quiet`: a failure is not the
 *  page's error — nobody asked for anything yet. */
export function loadState(quiet = false): Promise<void> {
  asking ??= api
    .ssdState()
    .then((s) => {
      ssd.admin = s.admin;
      if (s.running) {
        ssd.running = { mode: s.running.mode, volume: s.running.volume, started_at: s.running.started_at, progress: s.running.progress };
        ssd.selected = s.running.volume;
        setMap(s.running.volume, s.running.map);
      } else {
        ssd.running = null;
        ssd.cancelling = false;
      }
    })
    .catch((e) => {
      if (!quiet) ssd.error = String(e);
    })
    .finally(() => {
      asking = null;
    });
  return asking;
}

/** Check `volume`; returns when the check ends. `whole`: large files are read
 *  to their end, not in pieces. */
export const startScan = (volume: string, whole: boolean) => start(volume, (v) => api.ssdScan(v, whole));

/** Move the slow files of `volume`'s last check, or go on where a stop left;
 *  returns when it ends. */
export const startRefresh = (volume: string) => start(volume, api.ssdRefresh);

/** Ask what a refresh of `volume` would do, and show the warnings. */
export async function askRefresh(volume: string): Promise<void> {
  ssd.error = '';
  ssd.asking = true;
  try {
    const facts = await api.ssdPreflight(volume);
    if (ssd.selected === volume && !ssd.running) ssd.preflight = facts;
  } catch (e) {
    ssd.error = String(e);
  } finally {
    ssd.asking = false;
  }
}

async function start(volume: string, run: (volume: string) => Promise<SsdLastScan>): Promise<void> {
  ssd.preflight = null;
  ssd.error = '';
  ssd.selected = volume;
  ssd.waiting = volume;
  ssd.cancelling = false;
  try {
    const last = await run(volume);
    if (ssd.selected === volume) ssd.last = last;
  } catch (e) {
    ssd.error = String(e);
  } finally {
    ssd.waiting = null;
  }
}

/** Stop the check under way. Not offered while it waits for the slot: the
 *  service's general stop would reach what holds the slot as well. */
export async function stopScan(): Promise<void> {
  if (!ssd.running) return;
  ssd.cancelling = true;
  await api.ssdCancel().catch((e) => (ssd.error = String(e)));
}

let listening = false;
/** An event came before the first state: one more ask is planned. */
let askAgain = false;

/** Heard for the whole life of the window, not only while the page is open:
 *  a check that ends while another section is shown must still end here. */
export async function listenSsd(): Promise<void> {
  if (listening) return;
  listening = true;
  await listen<SsdEvent>('ssd-refresh-progress', (e) => {
    const ev = e.payload;
    // The first answer is still on its way and may describe a moment before
    // this event: ask again once it is in.
    if (ssd.admin === null) {
      if (!askAgain) {
        askAgain = true;
        void loadState().then(() => {
          askAgain = false;
          return loadState();
        });
      }
      return;
    }
    if (ev.phase === 'started') {
      ssd.waiting = null;
      ssd.preflight = null;
      ssd.running = { mode: ev.mode, volume: ev.volume, started_at: ev.started_at, progress: null };
      ssd.selected = ev.volume;
      ssd.last = null;
      ssd.ended = null;
      setMap(ev.volume, ev.map);
    } else if (ev.phase === 'progress') {
      if (!ssd.running || ssd.running.volume !== ev.volume || ssdMap.volume !== ev.volume) {
        // Opened in the middle of a check this window did not see start.
        void loadState();
        return;
      }
      ssd.running.progress = ev.progress;
      // Changes the map already shows (it came from `state` after them).
      if (ev.map.seq <= ssdMap.seq) return;
      for (const [cell, state] of ev.map.changes) {
        if (cell < ssdMap.cells.length) ssdMap.cells[cell] = state;
      }
      ssdMap.current = ev.map.current;
      ssdMap.writing = ev.map.writing;
      ssdMap.totals = ev.map.totals;
      ssdMap.seq = ev.map.seq;
      ssd.mapTick++;
    } else if (ev.phase === 'finished') {
      ssd.running = null;
      ssd.cancelling = false;
      ssdMap.current = [];
      ssdMap.writing = [];
      ssd.mapTick++;
      if (ev.error) ssd.error = ev.error;
      ssd.ended = ev.last ? { volume: ev.volume, last: ev.last } : null;
      if (!ssd.admin) return;
      // At once, not when the table is read again: the row would show the
      // record from before this run for a moment.
      const row = ssd.volumes?.find((v) => v.volume === ev.volume);
      if (row && ev.last) row.last = ev.last;
      void loadVolumes();
      if (ssd.selected === ev.volume) void loadLast(ev.volume);
    }
  });
}

let followed: Promise<void> | null = null;

/** From the window's start, whatever section it opens with: the check that
 *  goes on in the service, and every one after it. Asked again whenever the
 *  service is reached again — a restarted one has no check any more. */
export function followSsd(): Promise<void> {
  followed ??= (async () => {
    await listenSsd();
    await listen('service-events', () => void loadState(true));
    await loadState(true);
  })();
  return followed;
}
