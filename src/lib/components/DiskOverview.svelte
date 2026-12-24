<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { DirEntry } from '../ipc';
  import { t } from '../i18n.svelte';
  import { formatSize } from '../format';
  import { store } from '../store.svelte';
  import { streamPage } from '../streamPage.svelte';
  import Icon from './Icon.svelte';

  let { children, drill, inlineStatus }: {
    children: Snippet;
    drill: (path: string, trigger: HTMLElement) => void;
    inlineStatus: boolean;
  } = $props();
  const volume = $derived(store.scanVolume);
  const used = $derived(store.usedPercent);
  const icons = $props.id();
  let visibleCount = $state(300);
  const atRoot = $derived(store.explorerPath === volume?.mountPoint);
  const active = $derived(atRoot && store.showFolders && (!store.scanning || store.subTab === 'smart'));
  const pageSize = streamPage(() => active && !!store.streamedDirs?.length);
  const folders = $derived(!active ? [] : store.streamedDirs
    ? store.streamedRows(pageSize(visibleCount))
    : store.explorerRight.filter(row => row.isDir).sort((a,b) => b.size - a.size));
  let hover = $state('');
  let focus = $state('');
  const current = $derived(store.showFolders ? folders.find(row => row.path === (hover || focus)) : undefined);
  const share = $derived(current ? ratio(current) : used);

  function folderSize(row: DirEntry) {
    if (row.quality === 'rejected') return t('ctx.noPermission');
    if (row.known === false) return '…';
    const prefix = row.quality === 'partial' ? '≥ ' : row.quality === 'estimated' ? '≈ ' : '';
    return prefix + formatSize(row.size);
  }

  function ratio(row: DirEntry) {
    if (!volume || used == null || row.special || row.known === false || row.sizeVerified === false ||
        row.quality !== 'exact' || !Number.isFinite(row.size) || row.size < 0 ||
        row.size > volume.totalBytes || store.explorerUnverified || store.stale) return null;
    return row.size / volume.totalBytes * 100;
  }
</script>

<section class="overview">
  <div class="metrics">
    <div class="numbers">
      <div><strong>{volume && used != null ? formatSize(volume.availableBytes) : '—'}</strong> {t('dash.available')}</div>
      <p class="detail" title={current?.path}>
        {#if current}
          {current.name} · {folderSize(current)}{share != null ? ' / ' + share.toFixed(1) + '%' : ''}
        {:else if volume && used != null}
          {t('home.healthUsed', [formatSize(volume.totalBytes - volume.availableBytes)])} / {formatSize(volume.totalBytes)}
        {/if}
      </p>
      {#if store.showFolders || !inlineStatus}
        <p class:warning={store.partialScan || store.analysisStale}>
          {store.awaitingVerification ? t('batch.unknown') : store.analysisStale ? t('disk.readonly') : t('home.scan.' + store.scanStatus)}
        </p>
      {/if}
    </div>
    {#if used != null}
      <div class="gauge">
        <svg viewBox="0 0 200 200" fill="none" aria-hidden="true">
          <circle cx="100" cy="100" r="92" stroke="var(--color-surface-3)" stroke-width="7" />
          {#if share != null}
            <circle cx="100" cy="100" r="92" stroke={current ? 'var(--color-violet)' : 'var(--color-sky)'}
              stroke-width="7" stroke-linecap="round" pathLength="100" stroke-dasharray={share + ' 100'}
              transform="rotate(-90 100 100)" />
          {/if}
          <circle cx="100" cy="100" r="79" stroke="var(--color-stroke)" stroke-dasharray="1 7" stroke-width="4" />
        </svg>
        <b>{share == null ? '—' : share.toFixed(current ? 1 : 0) + '%'}</b>
        {current ? t('disk.share') : t('disk.used')}
      </div>
    {/if}
  </div>

  <div class="sheet">
    <div class="choices">
      <button aria-pressed={!store.showFolders} onclick={() => store.showFolders = false}>{t('home.card.smart')}</button>
      <button aria-pressed={store.showFolders} onclick={() => store.goFolders()}>{t('disk.folders')}</button>
      <button onclick={() => store.go('dashboard')}>{t('home.card.dashboardSub')} ›</button>
    </div>
    {#if store.showFolders}
      <!-- Share the two static Lucide trees across every keyed row. -->
      <svg width="0" height="0" class="absolute" aria-hidden="true">
        <defs>
          <Icon id={icons + '-folder'} name="folder" />
          <Icon id={icons + '-next'} name="chevronRight" size={14} />
        </defs>
      </svg>
      {#each folders as row (row.path)}
        {@const value = ratio(row)}
        <button class="folder" title={row.path} data-path={row.path}
          onpointerenter={() => hover = row.path} onpointerleave={() => hover = ''}
          onfocus={() => focus = row.path} onblur={() => focus = ''}
          onclick={event => drill(row.path, event.currentTarget)}>
          <svg width="16" height="16" aria-hidden="true"><use href={'#' + icons + '-folder'}/></svg>
          <span>{row.name}</span>
          {#if value != null}
            <span class="track"><span style:width={value + '%'}></span></span>
          {:else}<span></span>{/if}
          <b>{folderSize(row)}</b>
          <span>{value == null ? '—' : value.toFixed(1) + '%'}</span>
          <svg width="14" height="14" aria-hidden="true"><use href={'#' + icons + '-next'}/></svg>
        </button>
      {:else}
        <p role="status">{store.explorerReadError || (store.explorerQuality === 'rejected' ? t('ctx.noPermission')
          : store.explorerReading ? t('explorer.loading') : t('list.folderEmpty'))}</p>
      {/each}
      {#if active && store.streamedDirs && store.streamedDirs.length > visibleCount}
        <button class="btn btn-quiet" onclick={() => visibleCount += 300}>
          {t('explorer.showMore', [String(store.streamedDirs.length - visibleCount)])}
        </button>
      {:else if store.explorerCursor}
        <button class="btn btn-quiet" onclick={() => store.moreExplorer()}>{t('routines.more')}</button>
      {/if}
    {:else}
      {@render children()}
    {/if}
  </div>
</section>

<style>
  section { max-width: 990px; margin: auto; }
  .sheet { padding: 8px 22px 18px; background: var(--color-surface); border: 1px solid var(--color-border); border-radius: 19px; box-shadow: 0 7px 20px -14px var(--color-shadow); }
  .metrics { display: flex; align-items: center; justify-content: space-between; padding: 8px 10% 28px 5%; color: var(--color-muted); }
  .numbers { min-width: 0; width: 62%; }
  /* Reserve the detail line even when there is no volume total or gauge. */
  .detail { min-height: 1lh; }
  strong { font-size: clamp(32px, 7vh, 64px); letter-spacing: -.04em; color: var(--color-fg); }
  p { margin-block: 6px; font-size: 13px; white-space: nowrap; text-overflow: ellipsis; overflow: hidden; }
  .warning { color: var(--color-warn); }
  .gauge { width: min(21vh, 190px); aspect-ratio: 1; display: flex; flex-direction: column; align-items: center; justify-content: center; position: relative; font-size: 12px; }
  .gauge b { font-size: clamp(24px, 4vh, 40px); color: var(--color-fg); }
  .gauge svg { position: absolute; inset: 0; }
  .choices { display: flex; gap: 24px; color: var(--color-muted); font-weight: 600; }
  .choices button { padding-block: 10px; }
  .choices button:last-child { margin-left: auto; font-size: 12px; }
  [aria-pressed=true] { border-bottom: 2px solid; color: var(--color-pri); }
  .folder {
    display: grid; grid-template-columns: auto 28% 1fr 110px 65px auto;
    width: 100%; gap: 14px; align-items: center; padding: 16px 10px;
    border-top: 1px solid var(--color-border); text-align: right; font-variant-numeric: tabular-nums;
  }
  .folder span:first-of-type { text-align: left; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .folder:is(:hover,:focus-visible) { background: var(--color-surface-2); }
  .track { height: 5px; background: var(--color-surface-3); border-radius: 5px; overflow: hidden; }
  .track span { display: block; height: 100%; background: var(--color-sky); }
</style>
