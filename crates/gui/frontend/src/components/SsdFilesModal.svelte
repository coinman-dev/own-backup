<script lang="ts">
  // The files a speed check found slow, or those a refresh left where they
  // were: hundreds, so in a window of their own, fifty to a page. The service
  // reads each page from its report.
  import { onMount } from 'svelte';
  import Modal from './Modal.svelte';
  import { api } from '../lib/api';
  import { formatBytes } from '../lib/format';
  import { m } from '../lib/paraglide/messages';
  import type { SsdKeptFile, SsdSlowFile } from '../lib/types';

  interface Props {
    volume: string;
    /** `slow`, `slow_again` (refreshed before), or the reason the files were
     *  left for. */
    list: string;
    /** That reason in words. */
    reason: string;
    onClose: () => void;
  }
  let { volume, list, reason, onClose }: Props = $props();

  const found = $derived(list === 'slow' || list === 'slow_again');
  const title = $derived(
    list === 'slow' ? m.ssd_slow_title({ volume }) : list === 'slow_again' ? m.ssd_again_title({ volume }) : m.ssd_kept_title({ volume }),
  );
  const PAGE = 50;
  let page = $state(0);
  let total = $state<number | null>(null);
  let slow = $state<SsdSlowFile[]>([]);
  let kept = $state<SsdKeptFile[]>([]);
  let loading = $state(false);
  let error = $state('');
  let scroller: HTMLDivElement | undefined = $state();
  const pages = $derived(Math.max(1, Math.ceil((total ?? 0) / PAGE)));

  async function go(to: number) {
    if (loading) return;
    loading = true;
    error = '';
    try {
      if (list === 'slow' || list === 'slow_again') {
        const p = await api.ssdFiles<SsdSlowFile>(volume, list, null, to * PAGE, PAGE);
        [slow, total] = [p.files, p.total];
      } else {
        const p = await api.ssdFiles<SsdKeptFile>(volume, 'kept', list, to * PAGE, PAGE);
        [kept, total] = [p.files, p.total];
      }
      page = to;
      scroller?.scrollTo({ top: 0 });
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  onMount(() => void go(0));

  const speed = (mbps: number) => m.ssd_speed({ speed: mbps.toFixed(1) });
</script>

<Modal
  open
  xwide
  {title}
  {onClose}
  cancelLabel={m.common_close()}
>
  {#if error}<div class="err">{error}</div>{/if}
  {#if total !== null}
    <div class="head">
      <span>{m.ssd_files_range({ from: Math.min(total, page * PAGE + 1), to: Math.min(total, (page + 1) * PAGE), total })}</span>
      <span class="muted">{found ? m.ssd_slow_order() : reason}</span>
    </div>
    <div class="list" class:paged={pages > 1} bind:this={scroller}>
      <table>
        <thead>
          <tr>
            <th>{m.ssd_col_file()}</th>
            <th class="num">{m.ssd_col_size()}</th>
            {#if found}
              <th class="num">{m.ssd_col_speed()}</th>
              <th class="num">{m.ssd_col_worst()}</th>
            {/if}
          </tr>
        </thead>
        <tbody>
          {#if found}
            {#each slow as f (f.path)}
              <tr>
                <td class="path" title={f.path}><bdi>{f.path}</bdi></td>
                <td class="num">{formatBytes(f.size)}</td>
                <td class="num">{speed(f.mbps)}</td>
                <td class="num">{f.min_mbps != null ? speed(f.min_mbps) : '—'}</td>
              </tr>
            {/each}
          {:else}
            {#each kept as f (f.path)}
              <tr title={f.detail}>
                <td class="path" title={f.path}><bdi>{f.path}</bdi></td>
                <td class="num">{formatBytes(f.size)}</td>
              </tr>
            {/each}
          {/if}
        </tbody>
      </table>
    </div>
    {#if pages > 1}
      <div class="pager">
        <button disabled={loading || page === 0} onclick={() => go(page - 1)}>‹ {m.act_prev()}</button>
        <span>{m.act_page({ n: page + 1, count: pages })}</span>
        <button disabled={loading || page >= pages - 1} onclick={() => go(page + 1)}>{m.act_next()} ›</button>
      </div>
    {/if}
  {/if}
</Modal>

<style>
  .head { display: flex; justify-content: space-between; gap: 12px; font-size: 13px; color: var(--text-secondary); margin-bottom: 8px; }
  .muted { color: var(--text-muted); }
  .err { font-size: 13px; color: var(--error-text); margin-bottom: 8px; }
  .list { max-height: 54vh; overflow: auto; border: 1px solid var(--border); border-radius: 6px; }
  /* The same height on the last page: the buttons stay under the pointer. */
  .list.paged { height: 54vh; }
  table { width: 100%; border-collapse: collapse; font-size: 13px; color: var(--text); }
  th { position: sticky; top: 0; background: var(--card-bg); text-align: left; font-weight: 600; font-size: 12px; color: var(--text-muted); padding: 8px 12px; border-bottom: 1px solid var(--border); }
  td { padding: 6px 12px; border-bottom: 1px solid var(--border); }
  tbody tr:last-child td { border-bottom: none; }
  /* The end of a path says more than its start. */
  .path { max-width: 0; width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; direction: rtl; text-align: left; }
  .num { white-space: nowrap; text-align: right; font-variant-numeric: tabular-nums; }
  .pager { display: flex; align-items: center; justify-content: center; gap: 14px; margin-top: 12px; font-size: 13px; color: var(--text-secondary); }
  .pager button { background: transparent; border: 1px solid var(--primary); color: var(--accent-text); border-radius: 6px; padding: 6px 14px; font-size: 13px; font-weight: 600; cursor: pointer; font-family: var(--font); }
  .pager button:disabled { opacity: .45; cursor: default; }
</style>
