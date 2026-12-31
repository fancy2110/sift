<script lang="ts">
  /**
   * Single-list browser: always shows the current directory. The top bar
   * carries navigation and AI actions. Directory totals stay below the
   * scrollable list, including when only the first page has been loaded.
   */
  import Icon from './Icon.svelte';
  import LocationPicker from './LocationPicker.svelte';
  import { store } from '../store.svelte';
  import { streamPage } from '../streamPage.svelte';
  import { formatSize } from '../format';
  import type { DirEntry } from '../ipc';
  import { t } from '../i18n.svelte';
  import { tick } from 'svelte';
  import { MediaQuery } from 'svelte/reactivity';
  const narrow = new MediaQuery('(max-width: 1080px)');

  const icons = $props.id();
  let pathBar = $state<HTMLElement>();
  /** Rendered rows; the rest appear on demand so huge folders stay smooth. */
  let visibleCount = $state(300);
  let hoverTimer: ReturnType<typeof setTimeout> | undefined;
  let files: HTMLElement;
  let restorePath = $state('');

  function rememberPosition() {
    const path = store.explorerPath;
    if (!path || !files || !store.explorerRight.length) return;
    const top = files.getBoundingClientRect().top;
    const anchor = Array.from(files.querySelectorAll<HTMLElement>('.fx-file'))
      .find(row => row.getBoundingClientRect().bottom > top);
    const positions = store.explorerPositions;
    positions.delete(path);
    if (positions.size >= 32) positions.delete(positions.keys().next().value!);
    positions.set(path, {
      visible: Math.min(visibleCount, 3600), anchor: anchor?.title,
      offset: anchor ? anchor.getBoundingClientRect().top - top : 0, scroll: files.scrollTop
    });
  }

  function navigate(path: string) {
    if (hoverTimer) clearTimeout(hoverTimer);
    rememberPosition();
    void store.explorerAt(path);
  }

  async function showMore() {
    const path = store.explorerPath;
    if (visibleCount >= rowCount) await store.moreExplorer();
    if (path !== store.explorerPath) return;
    visibleCount += 300;
    rememberPosition();
  }

  $effect(() => {
    const path = store.explorerPath;
    visibleCount = store.explorerPositions.get(path)?.visible ?? 300;
    restorePath = path;
  });

  $effect(() => {
    const path = restorePath;
    if (!path || store.explorerReading || path !== store.explorerPath) return;
    const saved = store.explorerPositions.get(path);
    void tick().then(() => {
      if (!files || path !== store.explorerPath || store.explorerReading) return;
      const anchor = saved?.anchor && Array.from(files.querySelectorAll<HTMLElement>('.fx-file'))
        .find(row => row.title === saved.anchor);
      // The browser clamps the fallback if a deletion shortened the list.
      if (anchor) files.scrollTop += anchor.getBoundingClientRect().top - files.getBoundingClientRect().top - saved.offset;
      else files.scrollTop = saved?.scroll ?? 0;
      restorePath = '';
    });
  });

  // Re-read the directory whenever the tab becomes active, so sizes and the
  // largest-first order are fresh each time.
  let wasActive = false;
  $effect(() => {
    const active = store.subTab === 'explorer';
    if (active && !wasActive) {
      if (store.explorerPath) void store.refreshExplorer();
      else void store.openExplorer(store.scopePath ?? undefined);
    }
    wasActive = active;
  });

  // A refresh can replace a row without changing the selection. Only
  // navigation, selection and actual layout changes should reveal it.
  const selectedPath = $derived(store.explorerSelected?.path);
  const previewOpen = $derived(!!store.explorerPreview);
  $effect(() => {
    const bar = pathBar;
    const path = store.explorerPath;
    const selection = selectedPath;
    if (!bar || !path) return;
    // The selected-file label changes the available width without changing
    // the directory. Observe layout, never scroll events or listing updates.
    let frame = 0;
    const reveal = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        if (bar !== pathBar || path !== store.explorerPath ||
            selection !== selectedPath) return;
        const last = bar.querySelector<HTMLElement>('.fx-seg-on');
        if (!last) return;
        const bounds = bar.getBoundingClientRect();
        const rect = last.getBoundingClientRect();
        if (rect.right > bounds.right || rect.left < bounds.left) {
          bar.scrollLeft = bar.scrollWidth - bar.clientWidth;
        }
      });
    };
    const observer = new ResizeObserver(reveal);
    observer.observe(bar);
    reveal();
    return () => { observer.disconnect(); cancelAnimationFrame(frame); };
  });

  const volume = $derived(
    [...store.volumes]
      .filter((item) => store.explorerPath === item.mountPoint ||
        store.explorerPath.startsWith(item.mountPoint.replace(/\/$/, '') + '/'))
      .sort((a, b) => b.mountPoint.length - a.mountPoint.length)[0] ?? null
  );
  const crumbs = $derived.by(() => {
    const mount = volume ? volume.mountPoint.replace(/\/$/, '') : '';
    const parts = (mount ? store.explorerPath.slice(mount.length) : store.explorerPath)
      .split('/')
      .filter(Boolean);
    // The root is always the first item, so the trail can walk back up.
    const out: { label: string; path: string }[] = [
      { label: '/', path: volume?.mountPoint ?? '/' }
    ];
    let acc = mount;
    for (const part of parts) {
      acc += `/${part}`;
      out.push({ label: part, path: acc });
    }
    return out;
  });
  const denied = $derived(store.explorerQuality === 'rejected');
  const sortedEntries = $derived(
    [...store.explorerRight].sort(
      (a, b) => b.size - a.size || Number(b.isDir) - Number(a.isDir)
    )
  );
  // The tab pager keeps inactive panels mounted. Do not materialize
  // another 300 rows behind the overview while the scan is streaming.
  const hiddenStream = $derived(store.scanning && store.subTab !== 'explorer');
  const rowCount = $derived(hiddenStream ? 0 : store.streamedDirs?.length ?? sortedEntries.length);
  const pageSize = streamPage(() => !hiddenStream && !!store.streamedDirs?.length);
  const visibleEntries = $derived(hiddenStream ? [] : store.streamedDirs
    ? store.streamedRows(pageSize(visibleCount)) : sortedEntries.slice(0, visibleCount));
  // Only verified root folders can be compared to the whole volume.
  const capacity = $derived(volume && store.explorerPath === volume.mountPoint &&
    !store.explorerUnverified && !store.stale && store.volumeUsedPercent(volume) != null
    ? volume.totalBytes : null);
  function folderShare(entry: DirEntry) {
    if (!capacity || !entry.isDir || entry.special || entry.known === false || entry.sizeVerified === false ||
        entry.quality !== 'exact' || !Number.isFinite(entry.size) || entry.size < 0 || entry.size > capacity) return '';
    return (entry.size / capacity * 100).toFixed(1) + '%';
  }
  function quantity(size:number|null,quality?:string){
    if(quality==='rejected')return t('ctx.noPermission');
    if(size===null)return '…';
    const value=formatSize(size);
    return quality==='partial'? '≥ '+value : quality==='estimated'? '≈ '+value : value;
  }

  function openDisk(id: string) {
    const volume = store.volumes.find((item) => item.id === id);
    if (volume) navigate(volume.mountPoint);
  }

  function ageDays(entry: { modifiedMs?: number | null }): number | null {
    return entry.modifiedMs
      ? Math.max(0, Math.floor((Date.now() - entry.modifiedMs) / 86_400_000))
      : null;
  }

  let previousIndex = 0;
  let previewTrigger: HTMLElement | null = null;
  let closeButton = $state<HTMLButtonElement>();

  function returnToRow() {
    const row = previewTrigger;
    previewTrigger = null;
    if (!row || store.subTab !== 'explorer') return;
    const rows = files.querySelectorAll<HTMLElement>('.fx-open');
    (row.isConnected ? row : rows[Math.min(previousIndex, rows.length - 1)] ??
      pathBar?.querySelector<HTMLElement>('.fx-seg-on'))?.focus();
  }

  $effect(() => {
    if (!previewOpen && previewTrigger) returnToRow();
    else if (closeButton && previewTrigger) closeButton.focus();
  });

  // Anchor the first visible path across live re-sorts within this folder.
  let previousPath = '';
  $effect.pre(() => {
    const path = store.explorerPath;
    const rows = visibleEntries;
    const same = previousPath === path;
    previousPath = path;
    if (!same || !files || !files.scrollTop || !rows.length || restorePath || store.subTab !== 'explorer') return;
    const top = files.getBoundingClientRect().top;
    const anchor = Array.from(files.querySelectorAll<HTMLElement>('.fx-file'))
      .find(row => row.getBoundingClientRect().bottom > top);
    if (!anchor) return;
    const offset = anchor.getBoundingClientRect().top;
    void tick().then(() => {
      if (anchor.isConnected && path === store.explorerPath) files.scrollTop += anchor.getBoundingClientRect().top - offset;
    });
  });

  function closePreview() {
    store.closeFilePreview();
    store.previewNotice = '';
  }
</script>

<svelte:window onkeydown={e => {
  if (e.key === 'Escape' && !e.defaultPrevented && previewOpen && store.subTab === 'explorer' &&
      !document.querySelector('dialog[open], [role=menu]')) closePreview();
}} />

<div class="fx">
  <div class="fx-bar">
    <LocationPicker onselect={openDisk} {volume} />
    <button class="btn btn-quiet btn-sm" aria-label={t('batch.up')} disabled={crumbs.length < 2}
      onclick={() => navigate(crumbs[crumbs.length - 2].path)}><Icon name="chevronUp" size={14} /></button>
    <nav aria-label={t('disk.path')} class="fx-path" bind:this={pathBar}>
      {#each crumbs as crumb, i (crumb.path)}
        <button
          type="button"
          class="fx-seg"
          class:fx-seg-first={i === 0}
          class:fx-seg-on={i === crumbs.length - 1}
          aria-current={i === crumbs.length - 1 ? 'location' : undefined}
          title={crumb.path}
          onclick={() => navigate(crumb.path)}
        >
          {crumb.label}
        </button>
      {/each}
    </nav>
    {#if store.explorerSelected}
      <span class="fx-selected">
        <span class="fx-selected-name" title={store.explorerSelected.name}>{store.explorerSelected.name}</span>
        <span class="fx-selected-size">{formatSize(store.explorerSelected.size)}</span>
      </span>
    {/if}
    {#if !denied && !store.explorerReadError}
      <button
        type="button"
        class="fx-ai"
        disabled={!store.explorerPath || store.explorerReading || store.explorerAi.loading || store.explorerRightLoading}
        onclick={async () => {
          const path = store.explorerPath;
          await store.refreshExplorer(true);
          if (path === store.explorerPath) await store.askExplorerAi();
        }}
      >
        <span class="fx-spin-wrap" class:fx-spin={store.explorerAi.loading}>
          <Icon name={store.explorerAi.loading ? 'refresh' : 'spark'} size={12} />
        </span>
        {store.explorerAi.loading ? t('explorer.aiReading') : t('explorer.aiButton')}
      </button>
    {/if}
  </div>
  {#if store.previewNotice}<p class="notice" role="status">{store.previewNotice}</p>{/if}

  <div class="fx-main">
    {#if !denied && !store.explorerReadError && (store.explorerAi.error || store.explorerAi.summary)}
      <p class="fx-purpose" class:fx-ai-error={!!store.explorerAi.error} role="status"
        inert={previewOpen && narrow.current}>
        {store.explorerAi.error || store.explorerAi.summary}
      </p>
    {/if}

    <svg width="0" height="0" class="absolute" aria-hidden="true">
      <defs>
        <Icon id={icons + '-folder'} name="folder" size={14} />
        <Icon id={icons + '-file'} name="file" size={14} />
      </defs>
    </svg>
    <div class="fx-files" bind:this={files} inert={previewOpen && narrow.current}>
      {#if denied || store.explorerReadError}
        <div class="fx-unavailable">
          <p class="fx-hint" role="status">{denied ? t('explorer.deniedHint') : store.explorerReadError}</p>
          {#if denied}
            <button type="button" class="btn btn-quiet btn-sm" onclick={() => store.showPermissions(store.explorerPath)}>
              {t('permission.drawerTab')}
            </button>
          {/if}
          <button type="button" class="btn btn-quiet btn-sm fx-retry" disabled={store.explorerRightLoading}
            onclick={() => void store.refreshExplorer(true)}>
            <Icon name="refresh" size={12} />{t('env.refresh')}
          </button>
        </div>
      {:else}
        {#each visibleEntries as entry (entry.path)}
          {@const finding = store.findingForPath(entry.path)}
          {@const isQueued = finding ? store.isSelected(finding.id) : false}
          {@const verdict = store.explorerAi.items[entry.name]}
          {@const size = entry.known===false ? store.dirSize(entry.path) : entry.size}
          {@const share = folderShare(entry)}
          <div
            class="fx-file"
            class:fx-file-on={store.explorerSelected?.path === entry.path}
            title={entry.path}
          >
            <button
              class="fx-open" type="button" title={entry.path}
              onmouseenter={() => {
                if (!entry.isDir) return;
                // Give the pointer a moment, then warm the next folder's cache.
                hoverTimer = setTimeout(() => store.prefetchDir(entry.path), 120);
              }}
              onmouseleave={() => {
                if (hoverTimer) clearTimeout(hoverTimer);
              }}
              onclick={event => {
                if (entry.isDir) navigate(entry.path);
                else {
                  previewTrigger = event.currentTarget;
                  previousIndex = visibleEntries.indexOf(entry);
                  void store.openFilePreview(entry);
                }
              }}
              onkeydown={event => {
                if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
                event.preventDefault();
                const row = event.currentTarget.parentElement;
                const next = event.key === 'ArrowDown' ? row?.nextElementSibling : row?.previousElementSibling;
                next?.querySelector<HTMLElement>('.fx-open')?.focus();
              }}
            >
              <svg width="14" height="14" aria-hidden="true">
                <use href={'#' + icons + (entry.isDir ? '-folder' : '-file')}/>
              </svg>
              <span class="fx-file-name">{entry.name}</span>
              <span class="fx-file-dir">
                {entry.isDir ? t('explorer.folderBadge') : ''}
                {#if entry.special}
                  · {t('explorer.independentVolume')}
                {/if}
                {#if entry.isDir && (ageDays(entry) ?? 0) >= 180}
                  · {t('explorer.unusedDays', [String(ageDays(entry) ?? 0)])}
                {/if}
              </span>
              {#if verdict}
                <span
                  class="fx-verdict"
                  class:fx-verdict-safe={verdict.verdict === 'safe'}
                  class:fx-verdict-keep={verdict.verdict === 'keep'}
                  title={verdict.purpose}
                >
                  {verdict.verdict === 'safe'
                    ? t('explorer.verdictSafe')
                    : verdict.verdict === 'keep'
                      ? t('explorer.verdictKeep')
                      : t('explorer.verdictCaution')}
                </span>
              {/if}
              {#if share}<span class="fx-share" title={t('disk.share')}>{share}</span>{/if}
              <span class="fx-size">{quantity(size,entry.quality)}</span>
            </button>
            <button
              type="button"
              class="fx-act"
              disabled={!store.canClean || !store.queueable(entry.path) || store.explorerReading || entry.quality === 'rejected'}
              class:fx-act-on={isQueued}
              title={!store.canClean || !store.queueable(entry.path) ? t('batch.readonly') : isQueued ? t('sub.remove') : t('batch.add')}
              aria-label={`${isQueued ? t('sub.remove') : t('batch.add')} ${entry.name}`}
              onclick={(event) => {
                event.stopPropagation();
                void store.toggleExplorerCandidate(entry);
              }}
            >
              {isQueued ? '−' : '+'}
            </button>
          </div>
        {:else}
          <p class="fx-hint">{store.explorerReading ? t('explorer.loading') : t('list.folderEmpty')}</p>
        {/each}
        {#if rowCount > visibleCount || store.explorerCursor}
          <button
            type="button"
            class="fx-more"
            onclick={showMore}
          >
            {t('explorer.showMore', [
              String(Math.max(0, Math.max(rowCount, store.explorerCount) - visibleCount))
            ])}
          </button>
        {/if}
      {/if}
    </div>

    {#if !denied && !store.explorerReadError}
      <footer class="fx-folder-meta" inert={previewOpen && narrow.current}>
        {#if store.explorerReading}
          {t('explorer.loading')}
        {:else}
          {#if store.explorerUnverified}{t('explorer.unverified')} · {/if}
          {t('explorer.itemsSummary', [
            String(store.explorerCount),
            quantity(store.explorerTotal, store.explorerQuality)
          ])}
          {#if store.explorerUnverified}
            <button type="button" aria-label={t('env.refresh')} title={t('env.refresh')}
              disabled={store.explorerRightLoading} onclick={() => void store.refreshExplorer(true)}>
              <Icon name="refresh" size={12} />
            </button>
          {/if}
        {/if}
      </footer>
    {/if}

    {#if store.explorerPreview}
      {@const preview = store.explorerPreview}
      <aside class="fx-preview" aria-label={t('explorer.preview')}>
        <header class="fx-preview-head">
          <span class="fx-preview-name" title={preview.data?.path ?? ''}>
            {preview.data?.name ?? store.explorerSelected?.name ?? ''}
          </span>
          <button
            type="button"
            class="fx-preview-close" bind:this={closeButton}
            aria-label={t('common.close')}
            onclick={closePreview}
          >
            <Icon name="x" size={12} />
          </button>
        </header>
        {#if preview.loading}
          <p class="fx-hint">{t('explorer.loading')}</p>
        {:else if preview.error}
          <p class="fx-hint">{preview.error}</p>
          <button class="btn btn-quiet" onclick={() => store.explorerSelected && store.openFilePreview(store.explorerSelected)}>{t('env.refresh')}</button>
        {:else if preview.data}
          {#if preview.data.size === 0}
            <p class="fx-preview-note">{t('explorer.emptyFile')} · {formatSize(0)}</p>
          {:else if preview.data.kind === 'text'}
            <pre class="fx-preview-text">{preview.data.text}</pre>
            {#if preview.data.truncated}
              <p class="fx-preview-note">{t('explorer.previewTruncated')}</p>
            {/if}
          {:else if preview.data.kind === 'image'}
            <img class="fx-preview-img" src={preview.data.dataUrl ?? ''} alt={preview.data.name} />
          {:else}
            <p class="fx-preview-note">{t('explorer.previewUnsupported')}</p>
            <dl class="fx-details">
              <dt>{t('explorer.previewType')}</dt>
              <dd>{(preview.data.name.split('.').pop() ?? '').toUpperCase() || '—'}</dd>
              <dt>{t('explorer.previewSize')}</dt>
              <dd>{formatSize(preview.data.size)}</dd>
              <dt>{t('explorer.previewPath')}</dt>
              <dd class="fx-details-path">{preview.data.path}</dd>
            </dl>
          {/if}
        {/if}
      </aside>
    {/if}
  </div>
</div>

<style>
  .fx {
    height: 100%;
    display: flex;
    flex-direction: column;
    min-height: 0;
  }
  .fx-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    flex: none;
    padding: 10px 14px;
    border-bottom: 1px solid var(--color-border);
  }
  /* Finder-style path bar: interlocking chevron segments. */
  .fx-path {
    flex: 1;
    min-width: min(220px, 40%);
    display: flex;
    align-items: center;
    gap: 0;
    height: 30px;
    padding: 2px;
    border-radius: 8px;
    background: color-mix(in oklch, var(--color-bg) 55%, transparent);
    overflow-x: auto;
    scrollbar-width: none;
  }
  .fx-path::-webkit-scrollbar {
    display: none;
  }
  .fx-seg {
    flex: none;
    height: 26px;
    max-width: 200px;
    padding: 0 11px 0 14px;
    border: none;
    background: var(--color-segment);
    color: var(--color-muted);
    font-size: 12px;
    font-weight: 520;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: pointer;
    clip-path: polygon(
      0 0,
      calc(100% - 7px) 0,
      100% 50%,
      calc(100% - 7px) 100%,
      0 100%,
      7px 50%
    );
  }
  .fx-seg + .fx-seg {
    margin-left: -5px;
  }
  .fx-seg-first {
    padding-left: 10px;
    border-top-left-radius: 6px;
    border-bottom-left-radius: 6px;
    clip-path: polygon(
      0 0,
      calc(100% - 7px) 0,
      100% 50%,
      calc(100% - 7px) 100%,
      0 100%
    );
  }
  .fx-seg:hover {
    background: var(--color-segment-hover);
    color: var(--color-fg);
  }
  .fx-seg-on, .fx-seg-on:hover {
    background: var(--color-segment-current);
    color: var(--color-fg);
    font-weight: 640;
  }
  .fx-seg:focus-visible {
    text-decoration: underline 2px var(--color-accent);
    text-underline-offset: 3px;
  }
  .fx-selected {
    flex: 0 1 auto;
    min-width: 0;
    max-width: 35%;
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font-size: 12px;
    color: var(--color-muted);
    white-space: nowrap;
  }
  .fx-selected-name {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .fx-selected-size {
    flex: none;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--color-faint);
  }
  .fx-main {
    position: relative;
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .fx-preview {
    position: absolute;
    top: 0;
    right: 0;
    bottom: 0;
    width: 50%;
    display: flex;
    flex-direction: column;
    border-left: 1px solid var(--color-border);
    background: color-mix(in oklch, var(--color-surface) 92%, transparent);
    backdrop-filter: blur(14px);
    z-index: 5;
  }
  @media (min-width: 1081px) {
    .fx-main:has(.fx-preview) > :is(.fx-purpose, .fx-files, .fx-folder-meta) { width: 50%; }
  }
  @media (max-width: 1080px) {
    .fx-preview { width: 100%; background: var(--color-surface); }
  }
  .fx-preview-head {
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 12px;
    border-bottom: 1px solid var(--color-border);
  }
  .fx-preview-name {
    flex: 1;
    min-width: 0;
    font-size: 12.5px;
    font-weight: 620;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .fx-preview-close {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: 6px;
    border: 1px solid var(--color-border);
    background: transparent;
    color: var(--color-faint);
    cursor: pointer;
  }
  .fx-preview-close:hover {
    color: var(--color-fg);
  }
  .fx-preview-text {
    flex: 1;
    margin: 0;
    padding: 12px 14px;
    overflow: auto;
    font-family: var(--font-mono, monospace);
    font-size: 11.5px;
    line-height: 1.6;
    white-space: pre-wrap;
    word-break: break-word;
    color: var(--color-fg);
  }
  .fx-preview-img {
    flex: 1;
    min-height: 0;
    width: 100%;
    object-fit: contain;
    padding: 12px;
  }
  .fx-preview-note {
    margin: 10px 14px 0;
    font-size: 11.5px;
    color: var(--color-faint);
  }
  .fx-details {
    margin: 10px 14px;
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 6px 12px;
    font-size: 11.5px;
  }
  .fx-details dt {
    color: var(--color-faint);
  }
  .fx-details dd {
    margin: 0;
    color: var(--color-fg);
    word-break: break-all;
  }
  .fx-details-path {
    font-family: var(--font-mono, monospace);
    font-size: 11px;
  }
  .fx-folder-meta {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: center;
    min-height: 32px;
    padding: 4px 16px;
    border-top: 1px solid var(--color-border);
    color: var(--color-muted);
    font-size: 11.5px;
    font-variant-numeric: tabular-nums;
  }
  .fx-folder-meta button {
    display: inline-grid;
    place-items: center;
    width: 24px;
    height: 24px;
    margin-left: 4px;
    border-radius: 6px;
    cursor: pointer;
  }
  .fx-folder-meta button:hover { background: var(--color-segment-hover); }
  .fx-unavailable {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px;
  }
  .fx-purpose {
    flex: none;
    margin: 0;
    padding: 10px 16px;
    max-height: 30%;
    overflow: auto;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
    border-bottom: 1px solid var(--color-border);
    font-size: 12px;
    line-height: 1.6;
    color: var(--color-muted);
  }
  .fx-ai-error { color: var(--color-warn); }
  .fx-ai {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 6px 11px;
    border-radius: 8px;
    border: 1px solid color-mix(in oklch, var(--color-violet) 50%, transparent);
    background: transparent;
    color: var(--color-violet);
    font-size: 11.5px;
    font-weight: 600;
    cursor: pointer;
  }
  .fx-ai:hover:not(:disabled) {
    background: color-mix(in oklch, var(--color-violet) 10%, transparent);
  }
  .fx-ai:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .fx-spin-wrap {
    display: inline-flex;
  }
  .fx-spin {
    animation: fx-spin 0.9s linear infinite;
  }
  @keyframes fx-spin {
    to {
      transform: rotate(360deg);
    }
  }
  .fx-files {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 6px 8px;
  }
  .fx-file {
    display: flex;
    align-items: center;
    gap: 9px;
    min-height: 36px;
    padding: 0 9px;
    border-radius: 8px;
    color: var(--color-fg);
    cursor: pointer;
  }
  .fx-open { display: flex; flex: 1; align-items: center; min-width: 0; gap: 9px;
    text-align: left; min-height: 36px; cursor: pointer; }
  .notice { display: flex; align-items: center; gap: 8px; padding: 6px 14px;
    color: var(--color-warn); font-size: 12px; overflow-wrap: anywhere; }
  .fx-file:hover {
    background: color-mix(in oklch, var(--color-surface-2) 70%, transparent);
  }
  .fx-file-on {
    background: color-mix(in oklch, var(--color-violet) 22%, transparent);
  }
  .fx-file :global(svg) {
    flex: none;
    color: var(--color-faint);
  }
  .fx-file-name {
    flex: none;
    max-width: 46%;
    font-size: 13.5px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .fx-file-dir {
    flex: 1;
    min-width: 0;
    font-size: 11px;
    color: var(--color-faint);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .fx-verdict {
    flex: none;
    padding: 1px 7px;
    border-radius: 999px;
    border: 1px solid color-mix(in oklch, var(--color-warn) 45%, transparent);
    color: var(--color-warn);
    font-size: 10px;
    font-weight: 600;
    white-space: nowrap;
  }
  .fx-verdict-safe {
    color: var(--color-ok);
    border-color: color-mix(in oklch, var(--color-ok) 45%, transparent);
  }
  .fx-verdict-keep {
    color: var(--color-faint);
    border-color: var(--color-border);
  }
  .fx-share { flex: none; color: var(--color-muted); font-size: 12px; font-variant-numeric: tabular-nums; }
  .fx-size {
    flex: none;
    font-family: var(--font-mono);
    font-size: 11.5px;
    color: var(--color-faint);
  }
  .fx-act {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: 6px;
    border: 1px solid var(--color-border);
    background: transparent;
    color: var(--color-faint);
    cursor: pointer;
    opacity: 0.75;
    transition: opacity 0.12s ease;
  }
  .fx-file:hover .fx-act,
  .fx-act:focus-visible {
    opacity: 1;
  }
  .fx-act-on {
    opacity: 1;
    color: var(--color-violet);
    border-color: color-mix(in oklch, var(--color-violet) 45%, transparent);
  }
  .fx-act:disabled { opacity: .35; cursor: default; }
  .fx-act:hover {
    color: var(--color-fg);
  }
  .fx-more {
    display: block;
    margin: 10px auto 6px;
    padding: 6px 14px;
    border-radius: 8px;
    border: 1px solid var(--color-border);
    background: transparent;
    color: var(--color-muted);
    font-size: 12px;
    cursor: pointer;
  }
  .fx-more:hover {
    color: var(--color-fg);
  }
  .fx-hint {
    margin: 12px 10px;
    font-size: 12px;
    color: var(--color-faint);
  }
</style>
