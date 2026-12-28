<script lang="ts">
  // The volume map of «Обновление SSD», as defragmenters drew theirs: the
  // volume from its start to its end, left to right and top to bottom, one
  // square per cell. The service counts in up to 16384 cells; neighbours are
  // merged here until the squares are large enough to see. A square shows the
  // most important of what lies in it; those being read or
  // written now blink.
  //
  // Drawn on a canvas, not as elements: the map changes every second
  // and has thousands of cells. The cells live in `ssdMap` (not reactive);
  // `tick` says they changed.
  import { onMount } from 'svelte';
  import { ssdMap } from '../lib/ssdStore.svelte';
  import { effectiveTheme } from '../lib/themeStore.svelte';
  import { formatBytes } from '../lib/format';
  import { m } from '../lib/paraglide/messages';

  interface Props {
    tick: number;
    /** A run is under way: the cells being read or written blink. */
    live: boolean;
    /** Files are read and written back to the same place: the two follow each
     *  other within a square many times a second, so they are one mark. */
    inPlace?: boolean;
    /** Out: bytes of the volume in one square, for the caption. */
    squareBytes?: number;
  }
  let { tick, live, inPlace = false, squareBytes = $bindable(0) }: Props = $props();

  /** The cell states' colours, by state number (crates/refresh/src/map.rs). */
  const TOKENS = ['--map-free', '--map-used', '--map-skipped', '--map-ok', '--map-check', '--map-slow', '--map-moved', '--map-still-slow'];
  /** A square with its gap, in CSS pixels. 3 pixels (the first build, every
   *  service cell drawn) could not be made out (owner, 2026-12-25). */
  const SQUARE = 8;
  const MAX_HEIGHT = 360;

  let host: HTMLDivElement | undefined = $state();
  let canvas: HTMLCanvasElement | undefined = $state();
  let width = $state(0);
  let colors: string[] = [];
  let current = '';
  let writing = '';
  let blinkOn = $state(true);
  let hover = $state('');

  /** Columns, rows, and how many of the service's cells one square stands
   *  for: as few as keep the map within MAX_HEIGHT. */
  const grid = $derived.by(() => {
    void tick;
    const n = ssdMap.cells.length;
    const cols = Math.max(1, Math.floor(width / SQUARE));
    const group = Math.max(1, Math.ceil(n / (cols * Math.floor(MAX_HEIGHT / SQUARE))));
    const squares = Math.ceil(n / group);
    return { cols, group, squares, rows: Math.max(1, Math.ceil(squares / cols)) };
  });

  $effect(() => {
    void tick;
    squareBytes = ssdMap.cellBytes * grid.group;
  });

  /** What a square shows: states are numbered least important first. */
  function stateOf(square: number): number {
    const { group } = grid;
    const to = Math.min((square + 1) * group, ssdMap.cells.length);
    let state = 0;
    for (let c = square * group; c < to; c++) if (ssdMap.cells[c] > state) state = ssdMap.cells[c];
    return state;
  }

  function readColors() {
    const css = getComputedStyle(document.documentElement);
    colors = TOKENS.map((t) => css.getPropertyValue(t).trim() || '#888');
    current = css.getPropertyValue('--map-current').trim() || '#000';
    writing = css.getPropertyValue('--map-writing').trim() || '#f0f';
  }

  function draw() {
    if (!canvas || width === 0) return;
    const { cols, rows, group, squares } = grid;
    // Whole device pixels: at 125 % a one-pixel gap would otherwise blur.
    const dpr = window.devicePixelRatio || 1;
    const step = Math.max(2, Math.floor(SQUARE * dpr));
    const size = step - Math.max(1, Math.round(dpr));
    if (canvas.width !== cols * step || canvas.height !== rows * step) {
      canvas.width = cols * step;
      canvas.height = rows * step;
      canvas.style.width = `${(cols * step) / dpr}px`;
      canvas.style.height = `${(rows * step) / dpr}px`;
    }
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    const fill = (i: number, color: string) => {
      ctx.fillStyle = color;
      ctx.fillRect((i % cols) * step, Math.floor(i / cols) * step, size, size);
    };
    for (let i = 0; i < squares; i++) fill(i, colors[stateOf(i)]);
    if (!live) return;
    const squaresOf = (cells: number[]) => new Set(cells.filter((c) => c < ssdMap.cells.length).map((c) => Math.floor(c / group)));
    const read = squaresOf(ssdMap.current);
    const written = squaresOf(ssdMap.writing);
    if (inPlace) {
      if (blinkOn) for (const i of new Set([...read, ...written])) fill(i, current);
      return;
    }
    // A square both read and written shows one, then the other.
    if (blinkOn) {
      for (const i of read) fill(i, current);
      for (const i of written) fill(i, writing);
    } else {
      for (const i of read) if (written.has(i)) fill(i, current);
    }
  }

  $effect(() => {
    void effectiveTheme();
    readColors();
    draw();
  });

  $effect(() => {
    void tick;
    void grid;
    void blinkOn;
    void live;
    void inPlace;
    draw();
  });

  onMount(() => {
    const ro = new ResizeObserver(() => {
      width = host?.clientWidth ?? 0;
    });
    if (host) ro.observe(host);
    width = host?.clientWidth ?? 0;
    const blink = setInterval(() => (blinkOn = !blinkOn), 500);
    return () => {
      ro.disconnect();
      clearInterval(blink);
    };
  });

  const NAMES = [
    m.ssd_legend_free,
    () => (live ? m.ssd_legend_used() : m.ssd_legend_unread()),
    m.ssd_legend_skipped,
    m.ssd_legend_ok,
    m.ssd_legend_check,
    m.ssd_legend_slow,
    m.ssd_legend_moved,
    m.ssd_legend_still_slow,
  ];

  function onMove(e: MouseEvent) {
    if (!canvas) return;
    const r = canvas.getBoundingClientRect();
    const { cols, rows, squares } = grid;
    const col = Math.floor(((e.clientX - r.left) / r.width) * cols);
    const row = Math.floor(((e.clientY - r.top) / r.height) * rows);
    const i = row * cols + col;
    if (col < 0 || col >= cols || row < 0 || i >= squares) {
      hover = '';
      return;
    }
    const from = i * squareBytes;
    const to = Math.min(from + squareBytes, ssdMap.volumeBytes);
    hover = m.ssd_map_cell_title({
      from: formatBytes(from),
      to: formatBytes(to),
      state: NAMES[stateOf(i)]?.() ?? '',
    });
  }
</script>

<div class="map-host" bind:this={host}>
  <canvas
    bind:this={canvas}
    onmousemove={onMove}
    onmouseleave={() => (hover = '')}
    aria-label={m.ssd_map_title({ volume: ssdMap.volume })}
  ></canvas>
  <div class="hover">{hover}</div>
</div>

<style>
  .map-host { width: 100%; }
  canvas { display: block; image-rendering: pixelated; }
  .hover { min-height: 18px; margin-top: 4px; font-size: 12px; color: var(--text-muted); font-variant-numeric: tabular-nums; }
</style>
