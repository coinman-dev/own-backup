<script lang="ts">
  // The volume map of «Обновление SSD», as defragmenters drew theirs: the
  // volume from its start to its end, left to right and top to bottom, one
  // square per cell (up to 16384 of them). A cell shows the most important of
  // what lies in it; the cells being read now blink.
  //
  // Drawn on a canvas, not as elements: the map changes four times a second
  // and has thousands of cells. The cells live in `ssdMap` (not reactive);
  // `tick` says they changed.
  import { onMount } from 'svelte';
  import { ssdMap } from '../lib/ssdStore.svelte';
  import { effectiveTheme } from '../lib/themeStore.svelte';
  import { formatBytes } from '../lib/format';
  import { m } from '../lib/paraglide/messages';

  interface Props {
    tick: number;
    /** A check runs: the cells being read blink. */
    live: boolean;
  }
  let { tick, live }: Props = $props();

  /** The cell states' colours, by state number (crates/refresh/src/map.rs). */
  const TOKENS = ['--map-free', '--map-used', '--map-ok', '--map-check', '--map-slow', '--map-moved', '--map-still-slow'];
  const MAX_HEIGHT = 300;

  let host: HTMLDivElement | undefined = $state();
  let canvas: HTMLCanvasElement | undefined = $state();
  let width = $state(0);
  let colors: string[] = [];
  let current = '';
  let blinkOn = $state(true);
  let hover = $state('');

  /** Square size (with its gap), columns, rows: the largest squares that
   *  keep the map within MAX_HEIGHT. */
  const grid = $derived.by(() => {
    void tick;
    const n = ssdMap.cells.length;
    const w = Math.max(width, 1);
    for (let s = 14; s >= 2; s--) {
      const cols = Math.max(1, Math.floor(w / s));
      const rows = Math.ceil(n / cols);
      if (rows * s <= MAX_HEIGHT || s === 2) return { s, cols, rows, gap: s >= 5 ? 1 : 0 };
    }
    return { s: 2, cols: Math.floor(w / 2), rows: 1, gap: 0 };
  });

  function readColors() {
    const css = getComputedStyle(document.documentElement);
    colors = TOKENS.map((t) => css.getPropertyValue(t).trim() || '#888');
    current = css.getPropertyValue('--map-current').trim() || '#000';
  }

  function draw() {
    if (!canvas) return;
    const { s, cols, rows, gap } = grid;
    const dpr = window.devicePixelRatio || 1;
    const cssW = cols * s;
    const cssH = Math.max(rows * s, s);
    if (canvas.width !== Math.round(cssW * dpr) || canvas.height !== Math.round(cssH * dpr)) {
      canvas.width = Math.round(cssW * dpr);
      canvas.height = Math.round(cssH * dpr);
      canvas.style.width = `${cssW}px`;
      canvas.style.height = `${cssH}px`;
    }
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, cssW, cssH);
    const cells = ssdMap.cells;
    const size = s - gap;
    // One colour at a time: thousands of squares, a handful of fills.
    for (let state = 0; state < colors.length; state++) {
      ctx.fillStyle = colors[state];
      for (let i = 0; i < cells.length; i++) {
        if (cells[i] === state) ctx.fillRect((i % cols) * s, Math.floor(i / cols) * s, size, size);
      }
    }
    if (live && blinkOn) {
      ctx.fillStyle = current;
      for (const i of ssdMap.current) {
        if (i < cells.length) ctx.fillRect((i % cols) * s, Math.floor(i / cols) * s, size, size);
      }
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
    m.ssd_legend_used,
    m.ssd_legend_ok,
    m.ssd_legend_check,
    m.ssd_legend_slow,
    m.ssd_legend_moved,
    m.ssd_legend_still_slow,
  ];

  function onMove(e: MouseEvent) {
    if (!canvas) return;
    const r = canvas.getBoundingClientRect();
    const { s, cols } = grid;
    const col = Math.floor((e.clientX - r.left) / s);
    const row = Math.floor((e.clientY - r.top) / s);
    const i = row * cols + col;
    if (col < 0 || col >= cols || i < 0 || i >= ssdMap.cells.length) {
      hover = '';
      return;
    }
    const from = i * ssdMap.cellBytes;
    const to = Math.min(from + ssdMap.cellBytes, ssdMap.volumeBytes);
    hover = m.ssd_map_cell_title({
      from: formatBytes(from),
      to: formatBytes(to),
      state: NAMES[ssdMap.cells[i]]?.() ?? '',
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
