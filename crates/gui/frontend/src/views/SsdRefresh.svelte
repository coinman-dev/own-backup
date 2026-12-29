<script lang="ts">
  // «Обновление SSD» (PLAN §6в): the speed check. It reads every file of a
  // volume on an internal SSD and finds those that read slowly — old data
  // whose cells have weakened — and has the slow ones written anew.
  import { onMount } from 'svelte';
  import { api } from '../lib/api';
  import { m } from '../lib/paraglide/messages';
  import { isWindows } from '../lib/platformStore.svelte';
  import { formatBytes, formatDate, formatDuration, formatTimeLeft } from '../lib/format';
  import { ssd, ssdMap, listenSsd, loadLast, loadState, loadVolumes, askRefresh, startRefresh, startScan, stopScan } from '../lib/ssdStore.svelte';
  import type { SsdLastBrief, SsdPreflight, SsdSince, SsdProgress, SsdVolumeRow } from '../lib/types';
  import Modal from '../components/Modal.svelte';
  import SsdFilesModal from '../components/SsdFilesModal.svelte';
  import SsdVolumeMap from '../components/SsdVolumeMap.svelte';

  const FS: Record<string, string> = {
    ntfs: 'NTFS', fat32: 'FAT32', ex_fat: 'exFAT', ext4: 'ext4', xfs: 'XFS', btrfs: 'Btrfs', re_fs: 'ReFS',
  };
  const fsName = (v: SsdVolumeRow) => v.fs_name || (FS[v.file_system] ?? v.file_system);

  onMount(() => {
    void listenSsd();
    void loadState().then(async () => {
      if (!ssd.admin) return;
      await loadVolumes();
      if (ssd.selected && !ssd.running && !ssd.last) void loadLast(ssd.selected);
    });
  });

  const busy = $derived(!!ssd.running || !!ssd.waiting);
  const selectedRow = $derived(ssd.volumes?.find((v) => v.volume === ssd.selected) ?? null);

  function pick(v: SsdVolumeRow) {
    if (busy || v.unsuitable || ssd.selected === v.volume) return;
    ssd.selected = v.volume;
    ssd.last = null;
    ssd.preflight = null;
    ssd.error = '';
    void loadLast(v.volume);
  }

  function why(v: SsdVolumeRow): string {
    switch (v.unsuitable) {
      case 'no_disk': return m.ssd_why_no_disk();
      case 'virtual': return m.ssd_why_virtual();
      case 'external': return m.ssd_why_external();
      case 'unknown_type': return m.ssd_why_unknown_type();
      case 'file_system': return isWindows() ? m.ssd_why_file_system({ fs: fsName(v) }) : m.ssd_why_file_system_linux({ fs: fsName(v) });
      case 'btrfs_layout': return m.ssd_why_btrfs_layout();
      case 'ntfs_driver': return m.ssd_why_ntfs_driver();
      default: return '';
    }
  }

  function lastText(l: SsdLastBrief | null): string {
    if (!l) return m.ssd_never();
    if (l.refresh_status && l.refreshed_at) {
      const what = { date: formatDate(l.refreshed_at), count: l.moved_files };
      if (l.refresh_status === 'mismatch') return m.ssd_last_mismatch(what);
      return l.refresh_status === 'stopped' ? m.ssd_last_refresh_stopped(what) : m.ssd_last_refreshed(what);
    }
    const date = formatDate(l.finished_at);
    if (l.status === 'stopped') return m.ssd_last_stopped({ date });
    if (l.slow_files === 0) return m.ssd_last_clean({ date });
    return m.ssd_last_slow({ date, count: l.slow_files, size: formatBytes(l.slow_file_bytes) });
  }

  /** The last column of the table. The record of a volume at work says
   *  «stopped» until the end, for a service that dies in the middle: what
   *  goes on now is told by the run itself. */
  function rowText(v: SsdVolumeRow): string {
    if (ssd.running?.volume !== v.volume) return lastText(v.last);
    const p = ssd.running.progress;
    const refresh = ssd.running.mode === 'refresh';
    if (!p || p.total_files === 0) return refresh ? m.ssd_row_refresh() : m.ssd_row_scan();
    const files = { done: p.files_done, total: p.total_files };
    return refresh ? m.ssd_row_refresh_files(files) : m.ssd_row_scan_files(files);
  }

  function stageText(p: SsdProgress | null): string {
    if (!p) return m.ssd_stage_starting();
    switch (p.stage) {
      case 'find': return m.ssd_stage_find();
      case 'read': return p.whole ? m.ssd_stage_read_whole() : m.ssd_stage_read();
      case 'recheck': return m.ssd_stage_recheck();
      case 'refresh':
        if (p.step === 'rewrite') return m.ssd_stage_rewrite();
        return p.step === 'move' ? m.ssd_stage_move() : p.step === 'check' ? m.ssd_stage_compare() : m.ssd_stage_hash();
      default: return p.stage;
    }
  }

  /** What is done with the file named under the map. */
  function fileText(p: SsdProgress): string {
    if (p.stage !== 'refresh') return m.ssd_file_read();
    switch (p.step) {
      case 'move': return m.ssd_file_move();
      case 'rewrite': return m.ssd_file_rewrite();
      case 'check': return m.ssd_file_check();
      default: return m.ssd_file_read();
    }
  }

  /** The counts under the stage: files, bytes, speed, what is left. */
  function countsText(p: SsdProgress | null): string {
    if (!p) return '';
    const parts: string[] = [];
    if (p.total_files === 0) parts.push(m.ssd_files_found({ count: p.files_done }));
    else parts.push(m.ssd_files_done({ done: p.files_done, total: p.total_files }));
    if (p.total_bytes > 0) parts.push(m.ssd_bytes_done({ done: formatBytes(p.bytes_done), total: formatBytes(p.total_bytes) }));
    if (p.mbps > 0) parts.push(m.ssd_speed({ speed: Math.round(p.mbps) }));
    if (p.eta_secs != null) parts.push(m.ssd_eta({ time: formatTimeLeft(p.eta_secs) }));
    else if (p.stage !== 'find') parts.push(m.ssd_eta_wait());
    return parts.join(' · ');
  }

  function findingsText(p: SsdProgress | null): string {
    if (!p) return '';
    const parts: string[] = [];
    if (p.stage === 'refresh') {
      parts.push(m.ssd_count_moved({ count: p.moved }));
      if (p.kept > 0) parts.push(m.ssd_count_kept({ count: p.kept }));
      if (p.failed > 0) parts.push(m.ssd_count_failed({ count: p.failed }));
      return parts.join(' · ');
    }
    if (p.stage === 'read') parts.push(m.ssd_count_check({ count: p.check }));
    if (p.stage === 'recheck' || p.slow > 0) parts.push(m.ssd_count_slow({ count: p.slow }));
    if (p.errors > 0) parts.push(m.ssd_count_errors({ count: p.errors }));
    return parts.join(' · ');
  }

  /** Of the whole check by time, as the service reckons it: neither the
   *  files nor the bytes pass evenly. */
  /** Files are written where they lie, not moved to a new place. */
  const inPlace = $derived(ssd.running?.progress?.stage === 'refresh' && ssd.running.progress.step === 'rewrite');
  const percent = $derived(ssd.running?.progress?.percent ?? null);

  function healthText(status: string): string {
    if (status === 'healthy') return m.ssd_health_healthy();
    if (status === 'failing') return m.ssd_health_failing();
    return m.ssd_health_unknown();
  }

  async function elevate() {
    try {
      await api.relaunchElevated('ssd');
    } catch (e) {
      ssd.error = String(e);
    }
  }

  function hint(): string {
    if (!ssd.admin && !ssd.running) return '';
    if (ssd.running && ssd.running.volume !== ssd.selected) return m.ssd_other_running({ volume: ssd.running.volume });
    if (ssd.waiting && !ssd.running) return m.ssd_stage_waiting();
    if (ssd.running) return stageText(ssd.running.progress);
    if (!selectedRow || selectedRow.unsuitable) return m.ssd_pick_hint();
    if (unfinished) return m.ssd_resume_hint({ volume: selectedRow.volume });
    if (canRefresh) return m.ssd_refresh_ready({ volume: selectedRow.volume, count: toRefresh?.slow_files ?? 0 });
    return m.ssd_ready_hint({ volume: selectedRow.volume });
  }

  /** The last check of the selected volume, while nothing runs. */
  const shownLast = $derived(ssd.last && ssd.last.volume === ssd.selected && !busy ? ssd.last : null);
  const toRefresh = $derived(shownLast?.summary ?? null);
  /** A refresh that was stopped can go on; one that is over needs a new
   *  check first. */
  const unfinished = $derived(shownLast?.refresh?.summary.status === 'stopped');
  const canRefresh = $derived(!!toRefresh && toRefresh.slow_files > 0 && (!shownLast?.refresh || unfinished));

  /** The driver of Linux does not tell where files packed by NTFS lie: they are
   *  neither checked nor refreshed here. On Windows both work. */
  const packedStay = $derived(!isWindows() && selectedRow?.file_system === 'ntfs');

  /** The window where the person chooses how to check. */
  let choosing = $state(false);
  function check(whole: boolean) {
    choosing = false;
    if (selectedRow) void startScan(selectedRow.volume, whole);
  }

  let agreed = $state(false);
  /** Focus goes into the window with the warnings, so that Escape closes it. */
  const focus = (node: HTMLElement) => node.focus({ preventScroll: true });
  function ask() {
    agreed = false;
    if (ssd.selected) void askRefresh(ssd.selected);
  }

  /** Hours are enough for a guess that is rough. */
  function roughTime(secs: number): string {
    return secs >= 7200 ? m.ssd_pre_hours({ count: Math.round(secs / 3600) }) : formatTimeLeft(Math.max(60, secs));
  }

  const DAY = 86_400_000;
  /** What the person should know before the refresh, with this volume's
   *  numbers; those that call for something to be done first are marked. */
  function warnings(p: SsdPreflight): { text: string; strong?: boolean }[] {
    const size = formatBytes(p.bytes);
    // On btrfs what lies around the slow files moves with them.
    const btrfs = selectedRow?.file_system === 'btrfs';
    const write = formatBytes(p.write_bytes);
    const w: { text: string; strong?: boolean }[] = [];
    if (btrfs) w.push({ text: m.ssd_pre_what_btrfs({ count: p.files, size, write }) }, { text: m.ssd_pre_verify_btrfs() });
    else if (p.in_place) w.push({ text: m.ssd_pre_what_in_place({ count: p.files, size }) });
    else w.push({ text: isWindows() ? m.ssd_pre_what({ count: p.files, size }) : m.ssd_pre_what_linux({ count: p.files, size }) });
    // On Windows some files are moved all the same.
    const windowsInPlace = p.in_place && isWindows();
    if (windowsInPlace && p.moved_files > 0) w.push({ text: m.ssd_pre_moved({ count: p.moved_files, size: formatBytes(p.moved_bytes) }) });
    w.push({ text: m.ssd_pre_time({ time: roughTime(p.secs) }) });
    const fresh = p.jobs.filter((j) => j.last_copy && Date.now() - Date.parse(j.last_copy) < 14 * DAY);
    if (p.jobs.length === 0) w.push({ text: m.ssd_pre_no_job({ volume: p.volume }), strong: true });
    else if (fresh.length === 0) w.push({ text: m.ssd_pre_old_copy({ jobs: jobList(p) }), strong: true });
    else w.push({ text: m.ssd_pre_copy({ jobs: jobList(p) }) });
    const grows = p.jobs.filter((j) => j.grows);
    if (grows.length > 0) w.push({ text: m.ssd_pre_grows({ jobs: grows.map((j) => `«${j.name}»`).join(', '), size: p.in_place ? formatBytes(p.moved_bytes) : write }) });
    else if (p.in_place && p.jobs.length > 0) w.push({ text: windowsInPlace ? m.ssd_pre_same_windows() : m.ssd_pre_same() });
    if (p.shadow_copies) {
      // Windows makes room for its own; a snapshot of LVM that is full is lost.
      if (isWindows()) w.push({ text: m.ssd_pre_shadow({ count: p.shadow_copies }) });
      else w.push({ text: m.ssd_pre_shadow_linux({ count: p.shadow_copies, size: write }), strong: true });
    }
    w.push({ text: m.ssd_pre_wear({ size: write }) });
    if (selectedRow && p.bytes > selectedRow.used_bytes / 2) w.push({ text: m.ssd_pre_most({ percent: Math.min(100, Math.round((100 * p.bytes) / selectedRow.used_bytes)) }), strong: true });
    if (p.on_battery) w.push({ text: m.ssd_pre_battery(), strong: true });
    w.push({ text: m.ssd_pre_exclusive() });
    const packed = shownLast?.summary;
    if (packedStay && packed && packed.compressed_files > 0) {
      w.push({ text: m.ssd_compressed_linux({ count: packed.compressed_files, size: formatBytes(packed.compressed_bytes) }), strong: true });
    }
    w.push({ text: btrfs ? m.ssd_pre_left_btrfs() : windowsInPlace ? m.ssd_pre_left_windows() : p.in_place ? m.ssd_pre_left_in_place() : m.ssd_pre_left() });
    return w;
  }
  const jobList = (p: SsdPreflight) =>
    p.jobs.map((j) => `«${j.name}» — ${j.last_copy ? formatDate(j.last_copy) : m.ssd_pre_never()}`).join('; ');

  const REASONS: Record<string, () => string> = {
    fast: m.ssd_kept_fast,
    busy: m.ssd_kept_busy,
    protected: m.ssd_kept_protected,
    changed: m.ssd_kept_changed,
    kind: m.ssd_kept_kind,
    space: m.ssd_kept_space,
    failed: m.ssd_kept_failed,
  };
  const reasonText = (code: string) => (REASONS[code] ?? m.ssd_kept_failed)();

  /** Whole days from `then` to `now` (ms). */
  const days = (then: number, now: number) => Math.floor((now - then) / DAY);

  /** What the refreshed files say of the disk, at a check made at `checked`. */
  function sinceVerdict(s: SsdSince, checked: number): { text: string; advice?: string } {
    if (s.slow_again > 0) {
      const worn = s.slow_again_bytes * 10 >= s.bytes;
      const what = { count: s.slow_again, size: formatBytes(s.slow_again_bytes) };
      return worn
        ? { text: m.ssd_since_worn(what), advice: m.ssd_since_worn_do() }
        : { text: m.ssd_since_some(what), advice: m.ssd_since_some_do() };
    }
    return { text: days(s.to * 1000, checked) < 2 ? m.ssd_since_early() : m.ssd_since_good() };
  }

  /** The list of files shown in its own window: `slow`, `slow_again`, or a
   *  reason. */
  let openList = $state<string | null>(null);

  const LEGEND = [
    { state: 0, token: '--map-free', label: m.ssd_legend_free, key: null },
    { state: 1, token: '--map-used', label: () => (ssd.running ? m.ssd_legend_used() : m.ssd_legend_unread()), key: 'used' },
    { state: 2, token: '--map-skipped', label: m.ssd_legend_skipped, key: 'skipped' },
    { state: 3, token: '--map-ok', label: m.ssd_legend_ok, key: 'ok' },
    { state: 4, token: '--map-check', label: m.ssd_legend_check, key: 'check' },
    { state: 5, token: '--map-slow', label: m.ssd_legend_slow, key: 'slow' },
    { state: 6, token: '--map-moved', label: m.ssd_legend_moved, key: 'moved' },
    { state: 7, token: '--map-still-slow', label: m.ssd_legend_still_slow, key: 'still_slow' },
  ] as const;

  // `ssdMap` is not reactive: `ssd.mapTick` says it changed.
  const showMap = $derived.by(() => {
    void ssd.mapTick;
    return ssdMap.volume !== '' && ssdMap.volume === ssd.selected && ssdMap.cells.length > 0;
  });
  const totals = $derived.by(() => {
    void ssd.mapTick;
    return ssdMap.totals ? { ...ssdMap.totals } : null;
  });
  const mapVolume = $derived.by(() => {
    void ssd.mapTick;
    return ssdMap.volume;
  });
  /** What one square of the map stands for: the map decides by its width. */
  let squareBytes = $state(0);
</script>

<div class="page">
  <div class="scroll">
    <div class="title-row">
      <h1>{m.ssd_title()}</h1>
      <span class="grow"></span>
      {#if ssd.admin}
        <button class="btn outline" disabled={ssd.loading || busy} onclick={() => loadVolumes()}>{m.ssd_refresh_list()}</button>
      {/if}
    </div>
    <p class="lead">{m.ssd_lead()}</p>
    <p class="lead later">{m.ssd_lead_refresh()}</p>

    {#if ssd.admin === false}
      <div class="elevate">
        {#if isWindows()}
          <span>{m.ssd_elevate_hint()}</span>
          <button class="files-btn" onclick={elevate}>{m.cl_elevate()}</button>
        {:else}
          <span>{m.ssd_elevate_hint_linux()}</span>
        {/if}
      </div>
      {#if ssd.ended}
        <div class="card">
          <div class="cap" class:path={!isWindows()}>{m.ssd_result_title({ volume: ssd.ended.volume })}</div>
          <div class="when">{lastText(ssd.ended.last)}</div>
        </div>
      {/if}
    {/if}

    {#if ssd.admin}
      <div class="card table-card">
        {#if !ssd.volumes}
          <p class="muted pad">{m.ssd_loading()}</p>
        {:else if ssd.volumes.length === 0}
          <p class="muted pad">{m.ssd_no_volumes()}</p>
        {:else}
          <table class="vols">
            <thead>
              <tr>
                <th class="radio"></th>
                <th>{m.ssd_col_volume()}</th>
                <th>{m.ssd_col_disk()}</th>
                <th class="num">{m.ssd_col_used()}</th>
                <th>{m.ssd_col_last()}</th>
              </tr>
            </thead>
            <tbody>
              {#each ssd.volumes as v (v.volume)}
                <tr
                  class:off={!!v.unsuitable}
                  class:sel={ssd.selected === v.volume}
                  onclick={() => pick(v)}
                >
                  <td class="radio">
                    <input
                      type="radio"
                      name="ssd-volume"
                      checked={ssd.selected === v.volume}
                      disabled={!!v.unsuitable || busy}
                      onchange={() => pick(v)}
                    />
                  </td>
                  <td>
                    <div class="vname">
                      {v.volume}
                      {#if v.label && isWindows()}<span class="label">{v.label}</span>{/if}
                      {#if v.is_system}<span class="chip">{m.ssd_system()}</span>{/if}
                    </div>
                    <!-- A mount point is long and often ends with the label: it has a line of its own. -->
                    <div class="sub">{#if v.label && !isWindows()}<span class="label">{v.label}</span>{' '}{/if}{fsName(v)}{#if v.also.length}{` · ${m.ssd_also_mounted({ places: v.also.join(', ') })}`}{/if}</div>
                  </td>
                  <td>
                    {#each v.disks as d, i (i)}
                      <div class="disk">{d.model || '—'}</div>
                      {#if d.media_type}<div class="sub">{d.media_type}</div>{/if}
                    {/each}
                    {#if v.unsuitable}<div class="why">{why(v)}</div>{/if}
                  </td>
                  <td class="num">
                    {m.ssd_used_of({ used: formatBytes(v.used_bytes), size: formatBytes(v.size_bytes) })}
                  </td>
                  <td class="last">{v.unsuitable ? '' : rowText(v)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        {/if}
      </div>

      {#if !busy && selectedRow && !selectedRow.unsuitable && !ssd.last}
        <div class="card warn">
          <div class="cap">{m.ssd_warn_title()}</div>
          <ul>
            <li>{m.ssd_warn_readonly()}</li>
            <li>{m.ssd_warn_time()}</li>
            <li>{m.ssd_warn_exclusive()}</li>
            {#if packedStay}<li>{m.ssd_warn_compressed_linux()}</li>{/if}
          </ul>
        </div>
      {/if}
    {/if}

    {#if ssd.running && ssd.running.volume === ssd.selected}
      {@const p = ssd.running.progress}
      <div class="card progress">
        <div class="stage">{stageText(p)}</div>
        <div class="bar"><div style:width={percent == null ? '0%' : `${percent}%`}></div></div>
        {#if countsText(p)}<div class="counts">{countsText(p)}</div>{/if}
        {#if findingsText(p)}<div class="counts">{findingsText(p)}</div>{/if}
        {#if p && p.compressed_files > 0}
          <p class="muted small note">{m.ssd_compressed_skip({ count: p.compressed_files, size: formatBytes(p.compressed_bytes) })}</p>
        {/if}
        <p class="muted small note">{ssd.running.mode === 'refresh' ? m.ssd_refresh_goes_on() : m.ssd_goes_on()}</p>
      </div>
    {/if}

    {#if showMap}
      <div class="card map-card">
        <div class="map-head">
          <span class="cap" class:path={!isWindows()}>{m.ssd_map_title({ volume: mapVolume })}</span>
          <span class="grow"></span>
          <span class="muted small">{m.ssd_map_cell({ size: formatBytes(squareBytes) })}</span>
        </div>
        <SsdVolumeMap bind:squareBytes tick={ssd.mapTick} live={!!ssd.running && ssd.running.volume === mapVolume} {inPlace} />
        {#if ssd.running && ssd.running.volume === mapVolume}
          {@const p = ssd.running.progress}
          <div class="now-file">
            {#if p?.file}
              <span class="what">{fileText(p)}</span>
              <span class="file" title={p.file}><bdi>{p.file}</bdi></span>
              <span class="muted">{formatBytes(p.file_size)}</span>
            {:else if p?.step === 'move' && selectedRow?.file_system === 'btrfs'}
              <span class="muted">{m.ssd_file_chunk()}</span>
            {/if}
          </div>
        {/if}
        <div class="legend">
          {#each LEGEND.filter((l) => !['skipped', 'moved', 'still_slow'].includes(l.key ?? '') || (l.key && totals?.[l.key])) as l (l.state)}
            <span class="item">
              <i style:background={`var(${l.token})`}></i>
              {l.label()}
              {#if l.key && totals}<span class="muted">{formatBytes(totals[l.key])}</span>{/if}
            </span>
          {/each}
          {#if ssd.running}
            <span class="item"><i class="cur"></i>{inPlace ? m.ssd_legend_both() : m.ssd_legend_current()}</span>
            {#if ssd.running.progress?.stage === 'refresh' && !inPlace}
              <span class="item"><i class="cur writing"></i>{m.ssd_legend_writing()}</span>
            {/if}
          {/if}
        </div>
        <p class="muted small note">{m.ssd_map_note()}</p>
      </div>
    {/if}

    {#if ssd.admin}
      {#if shownLast?.refresh}
        {@const r = shownLast.refresh}
        {@const s = r.summary}
        <div class="card result">
          <div class="cap" class:path={!isWindows()}>{m.ssd_done_title({ volume: shownLast.volume })}</div>
          <div class="when">{m.ssd_done_when({ date: formatDate(r.finished_at), duration: formatDuration(r.duration_secs) })}</div>
          {#if s.status === 'mismatch'}
            <div class="banner err">{m.ssd_done_mismatch({ files: s.damaged.join(', ') })}</div>
          {:else if s.status === 'stopped'}
            <div class="banner warn">{m.ssd_done_stopped({ done: s.done_files, total: s.total_files })}</div>
          {/if}
          <div class="stats">
            <div><span class="k">{m.ssd_done_moved()}</span><span class="v">{s.moved_files > 0 ? `${s.moved_files} (${formatBytes(s.moved_bytes)})` : s.moved_files}</span></div>
            {#if s.moved_files > 0}
              <div><span class="k">{m.ssd_done_before()}</span><span class="v">{m.ssd_speed({ speed: Math.round(s.before_mbps) })}</span></div>
              <div><span class="k">{m.ssd_done_after()}</span><span class="v">{m.ssd_speed({ speed: Math.round(s.after_mbps) })}</span></div>
            {/if}
            {#if s.still_slow > 0}<div><span class="k">{m.ssd_done_still_slow()}</span><span class="v bad">{s.still_slow}</span></div>{/if}
            {#each Object.entries(s.kept) as [why, count] (why)}
              <div>
                <span class="k">{reasonText(why)}</span>
                {#if why === 'fast'}
                  <span class="v">{count}</span>
                {:else}
                  <button class="open-list" title={m.ssd_show_list()} onclick={() => (openList = why)}>{count}<span>{m.ssd_show_list()}</span></button>
                {/if}
              </div>
            {/each}
          </div>
          {#if s.status === 'completed' && s.moved_files > 0}
            {@const passed = days(Date.parse(r.finished_at), Date.now())}
            {#if passed >= 3}
              <p class="attention">{m.ssd_done_check_now({ days: passed })}</p>
            {:else}
              <p class="muted small note">{m.ssd_done_again()}</p>
            {/if}
          {/if}
        </div>
      {/if}

      {#if ssd.last && ssd.last.volume === ssd.selected && !ssd.running}
        {@const l = ssd.last}
        {@const s = l.summary}
        <div class="card result">
          <div class="cap" class:path={!isWindows()}>{m.ssd_result_title({ volume: l.volume })}</div>
          <div class="when">{m.ssd_result_when({ date: formatDate(l.finished_at), duration: formatDuration(l.duration_secs) })}</div>
          {#if s.status === 'stopped'}<div class="banner warn">{m.ssd_result_stopped()}</div>{/if}
          {#if s.health.status === 'failing'}
            <div class="banner err">{m.ssd_failing_warn({ detail: s.health.detail })}</div>
          {/if}
          <div class="stats">
            <div><span class="k">{m.ssd_res_files()}</span><span class="v">{s.total_files}</span></div>
            <div><span class="k">{m.ssd_res_measured()}</span><span class="v">{s.measured_files}</span></div>
            {#if s.skipped_files > 0}<div><span class="k">{m.ssd_res_skipped()}</span><span class="v">{s.skipped_files}</span></div>{/if}
            {#if s.in_use_files > 0}<div><span class="k">{m.ssd_res_in_use()}</span><span class="v">{s.in_use_files}</span></div>{/if}
            <!-- `error_files` counts those in use too. -->
            {#if s.error_files > s.in_use_files}<div><span class="k">{m.ssd_res_errors()}</span><span class="v">{s.error_files - s.in_use_files}</span></div>{/if}
            <div>
              <span class="k">{m.ssd_res_slow()}</span>
              {#if s.slow_files > 0}
                <button class="open-list bad" title={m.ssd_show_list()} onclick={() => (openList = 'slow')}>{s.slow_files}<span>{m.ssd_show_list()}</span></button>
              {:else}
                <span class="v">0</span>
              {/if}
            </div>
            {#if s.slow_files > 0}<div><span class="k">{m.ssd_res_slow_size()}</span><span class="v">{formatBytes(s.slow_file_bytes)}</span></div>{/if}
            <div><span class="k">{m.ssd_res_mode()}</span><span class="v">{s.whole ? m.ssd_mode_whole() : m.ssd_mode_quick()}</span></div>
            <div><span class="k">{m.ssd_res_read()}</span><span class="v">{formatBytes(s.read_bytes)}</span></div>
            <div><span class="k">{m.ssd_res_threshold()}</span><span class="v">{m.ssd_speed({ speed: Math.round(s.threshold_mbps) })}</span></div>
            <div>
              <span class="k">{m.ssd_res_health()}</span>
              <span class="v" class:bad={s.health.status === 'failing'} title={s.health.detail}>{healthText(s.health.status)}</span>
            </div>
          </div>
          {#if l.since}
            {@const e = l.since}
            {@const verdict = sinceVerdict(e, Date.parse(l.finished_at))}
            <div class="since">
              <div class="k">{m.ssd_since_title({ count: e.files, size: formatBytes(e.bytes), date: formatDate(new Date(e.from * 1000).toISOString()) })}</div>
              <div class="stats">
                <div><span class="k">{m.ssd_since_before()}</span><span class="v">{m.ssd_speed({ speed: Math.round(e.before_mbps) })}</span></div>
                <div><span class="k">{m.ssd_since_after()}</span><span class="v">{m.ssd_speed({ speed: Math.round(e.after_mbps) })}</span></div>
                <div><span class="k">{m.ssd_since_now()}</span><span class="v">{m.ssd_speed({ speed: Math.round(e.now_mbps) })}</span></div>
                <div><span class="k">{m.ssd_since_again()}</span><span class="v" class:bad={e.slow_again > 0}>{e.slow_again}</span></div>
                {#if e.still_slow > 0}<div><span class="k">{m.ssd_since_still()}</span><span class="v bad">{e.still_slow}</span></div>{/if}
                {#if e.fast_since > 0}<div><span class="k">{m.ssd_since_faster()}</span><span class="v">{e.fast_since}</span></div>{/if}
              </div>
              {#if verdict.advice}
                <p class="attention plain">
                  {verdict.text}, <button class="in-text" onclick={() => (openList = 'slow_again')}>{m.ssd_show_list()}</button>.
                  {verdict.advice}
                </p>
              {:else}
                <p class="good">{verdict.text}</p>
              {/if}
            </div>
          {/if}
          {#if s.fast_after_wait > 0}<p class="muted small">{m.ssd_fast_after_wait({ count: s.fast_after_wait })}</p>{/if}
          {#if s.slow_files === 0 && s.status !== 'stopped'}
            <p class="good">{s.compressed_files > 0 ? m.ssd_none_slow_read() : m.ssd_none_slow()}</p>
          {/if}
          {#if s.compressed_files > 0}
            {@const packed = { count: s.compressed_files, size: formatBytes(s.compressed_bytes) }}
            {#if packedStay}
              <p class="attention">{m.ssd_compressed_linux(packed)}</p>
            {:else}
              <p class="muted small note">{m.ssd_compressed_skip(packed)}</p>
            {/if}
          {/if}
          <p class="muted small note">{s.whole ? m.ssd_whole_note() : m.ssd_sample_note()}</p>
        </div>
      {/if}
    {/if}

    {#if ssd.error}
      <div class="banner err">{ssd.error}</div>
    {/if}
  </div>

  <div class="footer">
    <div class="hint">
      {hint()}
      {#if busy && ssd.running?.volume === ssd.selected && countsText(ssd.running?.progress ?? null)}
        <div class="now">{countsText(ssd.running?.progress ?? null)}</div>
      {/if}
    </div>
    {#if ssd.running}
      <button class="btn danger" disabled={ssd.cancelling} onclick={stopScan}>
        {ssd.cancelling ? m.ssd_stopping() : m.ssd_stop()}
      </button>
    {:else if ssd.admin && canRefresh && !ssd.waiting}
      <button class="btn outline" onclick={() => (choosing = true)}>{m.ssd_check_again()}</button>
      <button class="btn green" disabled={ssd.asking} onclick={ask}>{unfinished ? m.ssd_resume_ask() : m.ssd_refresh_ask()}</button>
    {:else if ssd.admin && !ssd.waiting}
      <button
        class="btn green"
        disabled={!selectedRow || !!selectedRow.unsuitable}
        onclick={() => (choosing = true)}>{m.ssd_check()}</button
      >
    {/if}
  </div>
</div>

{#if choosing && selectedRow && !busy}
  <Modal open wide title={m.ssd_mode_title({ volume: selectedRow.volume })} onClose={() => (choosing = false)}>
    <div class="modes">
      <button class="mode" use:focus onclick={() => check(false)}>
        <b>{m.ssd_mode_quick()}</b>
        <span>{m.ssd_mode_quick_what()}</span>
        <span class="muted">{m.ssd_mode_quick_when()}</span>
      </button>
      <button class="mode" onclick={() => check(true)}>
        <b>{m.ssd_mode_whole()}</b>
        <span>{m.ssd_mode_whole_what({ size: formatBytes(selectedRow.used_bytes) })}</span>
        <span class="muted">{m.ssd_mode_whole_when()}</span>
      </button>
    </div>
    {#if unfinished}<p class="attention">{m.ssd_mode_unfinished()}</p>{/if}
  </Modal>
{/if}

{#if ssd.preflight && ssd.preflight.volume === ssd.selected && !busy}
  {@const p = ssd.preflight}
  {@const failing = p.health.status === 'failing'}
  <Modal
    open
    wide
    title={p.resumes ? m.ssd_pre_title_resume({ volume: p.volume }) : m.ssd_pre_title({ volume: p.volume })}
    onClose={() => (ssd.preflight = null)}
    onConfirm={failing ? undefined : () => startRefresh(p.volume)}
    confirmLabel={p.resumes ? m.ssd_resume() : m.ssd_refresh_start()}
    confirmDisabled={!agreed}
    cancelLabel={failing ? m.common_close() : undefined}
  >
    {#if failing}
      <div class="banner err">{m.ssd_failing_warn({ detail: p.health.detail })}</div>
    {:else}
      <ul class="warnings">
        {#each warnings(p) as w (w.text)}<li class:strong={w.strong}>{w.text}</li>{/each}
      </ul>
      <label class="agree"><input type="checkbox" bind:checked={agreed} use:focus />{m.ssd_pre_agree()}</label>
    {/if}
  </Modal>
{/if}

{#if openList && shownLast}
  <SsdFilesModal volume={shownLast.volume} list={openList} reason={reasonText(openList)} onClose={() => (openList = null)} />
{/if}

<style>
  .modes { display: flex; flex-direction: column; gap: 10px; }
  .mode { display: flex; flex-direction: column; gap: 4px; padding: 12px 16px; text-align: left; font: inherit; font-size: 13px; line-height: 1.5; color: var(--text); background: var(--card-bg); border: 1px solid var(--border-strong); border-radius: 8px; cursor: pointer; }
  .mode b { font-size: 14px; color: var(--head); }
  .mode:hover, .mode:focus-visible { border-color: var(--accent-text); background: var(--accent-soft); }
  .modes + .attention { margin: 12px 0 0; }
  .page { height: 100%; display: flex; flex-direction: column; }
  .scroll { flex: 1; overflow: auto; padding: 30px 44px; display: flex; flex-direction: column; gap: 16px; }
  .title-row { display: flex; align-items: center; gap: 16px; }
  .title-row h1 { margin: 0; }
  .grow { flex: 1; }
  h1 { font-size: 24px; font-weight: 300; color: var(--head); }
  .lead { font-size: 13px; color: var(--text-secondary); margin: 0; line-height: 1.5; }
  .lead.later { margin-top: -8px; color: var(--text-muted); }
  .elevate { display: flex; align-items: center; gap: 12px; padding: 8px 14px; font-size: 13px; color: var(--text); background: var(--panel2); border: 1px solid var(--border); border-radius: 8px; }
  .elevate span { flex: 1; }
  .files-btn { background: transparent; border: 1px solid var(--border-strong); border-radius: 5px; padding: 2px 9px; font-size: 12px; color: var(--accent-text); cursor: pointer; font-family: var(--font); }
  .files-btn:hover { background: var(--accent-soft); }
  .card { border: 1px solid var(--border); border-radius: 8px; background: var(--card-bg); padding: 14px 18px; }
  .table-card { padding: 4px 0; }
  .pad { padding: 10px 18px; margin: 0; }
  .muted { color: var(--text-muted); }
  .small { font-size: 12px; }
  /* A mount point is told by its case. */
  .cap.path.path { text-transform: none; }
  .cap { font-size: 12px; font-weight: 600; text-transform: uppercase; letter-spacing: .04em; color: var(--text-muted); }

  table { width: 100%; border-collapse: collapse; font-size: 13px; color: var(--text); }
  th { text-align: left; font-weight: 600; font-size: 12px; color: var(--text-muted); padding: 8px 10px; border-bottom: 1px solid var(--border); }
  td { padding: 8px 10px; vertical-align: top; border-bottom: 1px solid var(--border); }
  tbody tr:last-child td { border-bottom: none; }
  .vols th:first-child, .vols td:first-child { padding-left: 18px; }
  .vols tbody tr { cursor: pointer; }
  .vols tbody tr:hover:not(.off) { background: var(--panel2); }
  .vols tbody tr.sel { background: var(--accent-soft); }
  .vols tbody tr.off { cursor: default; color: var(--text-muted); }
  .radio { width: 28px; }
  .radio input { margin: 2px 0 0; width: auto; }
  .vname { font-weight: 600; color: var(--head); display: flex; align-items: center; gap: 8px; }
  tr.off .vname { color: var(--text-muted); }
  .label { font-weight: 400; color: var(--text); }
  .chip { font-size: 11px; font-weight: 600; padding: 1px 7px; border-radius: 10px; background: var(--info-soft); color: var(--info-text); border: 1px solid var(--info-line); }
  .sub { font-size: 12px; color: var(--text-muted); }
  .why { font-size: 12px; color: var(--warning-text); margin-top: 2px; }
  .num { white-space: nowrap; text-align: right; font-variant-numeric: tabular-nums; }
  th.num { text-align: right; }
  .last { color: var(--text-secondary); }

  .warn ul { margin: 8px 0 0; padding-left: 20px; font-size: 13px; line-height: 1.5; color: var(--text); display: flex; flex-direction: column; gap: 4px; }

  .warnings { margin: 0; padding-left: 20px; font-size: 13px; line-height: 1.5; color: var(--text); display: flex; flex-direction: column; gap: 8px; }
  .warnings li.strong { color: var(--warning-text); font-weight: 600; }
  .agree { display: flex; align-items: center; gap: 8px; margin-top: 18px; font-size: 13px; color: var(--head); font-weight: 600; cursor: pointer; }
  .agree input { width: auto; margin: 0; }

  .progress .stage { font-size: 14px; font-weight: 600; color: var(--head); }
  .progress .bar { margin: 10px 0 8px; height: 6px; border-radius: 3px; background: var(--track); overflow: hidden; }
  .progress .bar > div { height: 100%; background: var(--primary); border-radius: 3px; transition: width .25s linear; }
  .counts { font-size: 13px; color: var(--text-secondary); font-variant-numeric: tabular-nums; }

  .map-head { display: flex; align-items: center; margin-bottom: 10px; }
  /* Its height stays between two files. */
  .now-file { display: flex; gap: 8px; min-height: 20px; line-height: 20px; margin-top: 4px; font-size: 13px; color: var(--text); white-space: nowrap; }
  .now-file .what { color: var(--text-secondary); }
  /* The end of a path says more than its start. */
  .now-file .file { min-width: 0; overflow: hidden; text-overflow: ellipsis; direction: rtl; text-align: left; font-weight: 600; }
  .legend { display: flex; flex-wrap: wrap; gap: 6px 18px; font-size: 12px; color: var(--text); margin-top: 6px; }
  .legend .item { display: inline-flex; align-items: center; gap: 6px; }
  .legend i { width: 11px; height: 11px; border-radius: 2px; display: inline-block; }
  .legend i.cur { background: var(--map-current); animation: blink 1s steps(1) infinite; }
  .legend i.cur.writing { background: var(--map-writing); }
  @keyframes blink { 50% { opacity: 0.2; } }
  .note { margin: 8px 0 0; }

  .when { font-size: 13px; color: var(--text-secondary); margin: 4px 0 10px; }
  .stats { display: grid; grid-template-columns: repeat(auto-fill, minmax(190px, 1fr)); gap: 8px 18px; font-size: 13px; }
  .stats > div { display: flex; flex-direction: column; gap: 2px; }
  .stats .k { color: var(--text-muted); font-size: 12px; }
  .stats .v { color: var(--head); font-weight: 600; }
  .stats .v.bad { color: var(--error-text); }
  .since { margin-top: 14px; padding-top: 12px; border-top: 1px solid var(--border); font-size: 13px; }
  .since > .k { color: var(--text-secondary); margin-bottom: 8px; }
  .open-list { display: inline-flex; align-items: baseline; gap: 8px; align-self: flex-start; background: none; border: none; padding: 0; font: inherit; font-weight: 600; color: var(--head); cursor: pointer; }
  .open-list.bad { color: var(--error-text); }
  .open-list span { font-size: 12px; font-weight: 400; color: var(--accent-text); text-decoration: underline; text-underline-offset: 2px; }
  .open-list:hover span { text-decoration-thickness: 2px; }
  .in-text { background: none; border: none; padding: 0; font: inherit; color: var(--accent-text); text-decoration: underline; text-underline-offset: 2px; cursor: pointer; }
  .in-text:hover { text-decoration-thickness: 2px; }
  .attention { font-size: 13px; line-height: 1.5; font-weight: 600; color: var(--warning-text); margin: 12px 0 0; }
  .attention.plain { font-weight: 400; }
  .good { font-size: 13px; color: var(--success-text); margin: 12px 0 0; }
  .banner { padding: 10px 14px; font-size: 13px; border-radius: 8px; overflow-wrap: anywhere; margin-bottom: 10px; }
  .banner.err { color: var(--error-text); background: var(--error-soft); border: 1px solid var(--error-line); }
  .banner.warn { color: var(--warning-text); background: var(--warning-soft); border: 1px solid var(--warning-line); }

  .hint { flex: 1; min-width: 0; font-size: 13px; color: var(--text-secondary); }
  .hint .now { margin-top: 3px; font-size: 12px; color: var(--text-muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .btn { border-radius: 6px; padding: 10px 24px; font-size: 14px; font-weight: 600; font-family: var(--font); cursor: pointer; border: 1px solid transparent; transition: background-color .15s ease; }
  .btn:disabled { opacity: .45; cursor: default; }
  .btn.outline { background: transparent; border-color: var(--primary); color: var(--accent-text); padding: 7px 18px; }
  .btn.outline:hover:not(:disabled) { background: var(--accent-soft); }
  .btn.green { background: var(--green); color: #fff; }
  .btn.green:hover:not(:disabled) { background: var(--green-hover); }
  .btn.danger { background: transparent; border-color: var(--error); color: var(--error-text); }
  .btn.danger:hover:not(:disabled) { background: var(--error-soft); }
</style>
