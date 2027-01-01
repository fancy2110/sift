<script lang="ts">
  import EnvironmentPanel from '../lib/components/EnvironmentPanel.svelte';
  import SmartScanStatus from '../lib/components/SmartScanStatus.svelte';
  import Icon from '../lib/components/Icon.svelte';
  import CleanupReview from '../lib/components/CleanupReview.svelte';
  import { uniqueTargets, recyclable } from '../lib/review';
  import RoutineComposer from '../lib/components/RoutineComposer.svelte';
  import TaskMoreMenu from '../lib/components/TaskMoreMenu.svelte';
  import ExplorerColumns from '../lib/components/ExplorerColumns.svelte';
  import { store, type SubTab } from '../lib/store.svelte';
  import { formatSize } from '../lib/format';
  import type { Node, Routine } from '../lib/types';
  import type { CleanupRule } from '../lib/ipc';
  import { onMount, tick } from 'svelte';
  import { fade, scale } from 'svelte/transition';
  import { cubicOut } from 'svelte/easing';
  import { t, tr } from '../lib/i18n.svelte';
  import { kindTitle, reasonText, cleanupCommandText } from '../lib/reasons';

  onMount(() => {
    void store.loadCleanupRules();
  });

  /** One entry point for editing a rule, used by the menu and the card. */
  function openRuleEditor(rule: CleanupRule) {
    store.requestEditRule(rule);
    window.dispatchEvent(new CustomEvent('sift:edit-rule', { detail: rule }));
  }

  /** One entry point for editing a routine; the composer prefills every field. */
  function openRoutineEditor(routine: Routine) {
    store.requestEditRoutine(routine);
    window.dispatchEvent(new CustomEvent('sift:edit-routine', { detail: routine }));
  }

  function selectAllSmart() {
    store.selectedIds = new Set([...store.selectedIds, ...store.safeItems.map(i => i.id)]);
  }
  function deselectAllSmart() {
    store.selectedIds = new Set();
  }

  // Review mode: show only the rows that are currently queued for deletion,
  // so the user can confirm exactly what the button will remove.
  let smartFilter = $state<'all' | 'selected'>('all');
  // Defer the inactive panel until its first visit. Keep it mounted
  // afterwards so a return trip can restore the original trigger and scroll.
  let visitedSmart = $state(false);
  let visitedExplorer = $state(false);
  $effect(() => {
    if (store.subTab === 'smart') visitedSmart = true;
    if (store.subTab === 'explorer') visitedExplorer = true;
  });
  const smartRows = $derived(
    !visitedSmart && store.subTab !== 'smart' ? [] : smartFilter === 'selected'
      ? store.smartItems.filter((item) => store.isSelected(item.id))
      : store.smartItems
  );
  const inlineStatus = $derived(store.partialScan || store.analysisStale ||
    ['failed', 'stopped', 'error', 'pending'].includes(store.scanStatus));
  const inSuggestions = $derived(store.subTab === 'smart');
  const emptyStatus = $derived(inSuggestions && !store.smartItems.length);
  const changedItems = $derived(store.smartItems.some(item => store.changeAffects(item.path)));

  // Family-driven icon: never infer from a (possibly localized) path string.
  function kindIcon(item: { kind: string; isDir: boolean; safety: string }): string {
    switch (item.kind) {
      case 'packageInstaller':
        return 'download';
      case 'archive':
        return 'layers';
      case 'trash':
        return 'trash';
      case 'log':
        return 'info';
      case 'duplicateGroup':
        return 'layers';
      case 'rebuildableCache':
      case 'cacheDirectory':
      case 'tempFile':
        return 'bolt';
      default:
        return item.isDir ? 'folder' : item.safety === 'safe' ? 'bolt' : 'file';
    }
  }

  let expanded = $state('');
  let origin = $state.raw<HTMLElement | null>(null);
  const receipt = $derived(store.receipt);
  const succeeded = $derived(receipt?.results.filter(r => r.ok).length ?? 0);
  const skipped = $derived(receipt?.results.filter(r => r.cancelled).length ?? 0);

  function drill(path: string, trigger: HTMLElement) {
    origin = trigger;
    void store.openExplorer(path);
    store.setSubTab('explorer');
    void tick().then(() => document.querySelector<HTMLElement>('.return-source')?.focus());
  }

  async function changeTab(tab: SubTab, restore = true) {
    const previous = origin;
    if (tab === 'smart') origin = null;
    store.setSubTab(tab);
    if (!restore || !previous || tab !== 'smart') return;
    await tick();
    if (store.subTab !== tab) return;
    if (previous.isConnected) {
      previous.focus({ preventScroll: true });
      previous.scrollIntoView({ block: 'nearest' });
    } else document.getElementById('tab-smart')?.focus();
  }

  let review: CleanupReview;
  const queue = $derived(uniqueTargets(store.candidates));

  let listCtx = $state<{ x: number; y: number; node: Node; inQueue: boolean } | null>(null);

  function openListContext(e: MouseEvent, node: Node) {
    e.preventDefault();
    const host = (e.currentTarget as HTMLElement).closest<HTMLElement>('[data-od-id="explorer-list"]');
    const r = host?.getBoundingClientRect();
    const MENU_W = 196;
    let x = r ? e.clientX - r.left : 0;
    let y = r ? e.clientY - r.top : 0;
    if (r) {
      x = Math.min(Math.max(0, x), r.width - MENU_W - 4);
      y = Math.min(Math.max(0, y), r.height - 44);
    }
    const insight = store.insightFor(node.id);
    listCtx = {
      x,
      y,
      node,
      inQueue: !!insight && store.isSelected(insight.id)
    };
  }

  function confirmListContext() {
    const c = listCtx;
    listCtx = null;
    if (!c) return;
    const insight = store.insightFor(c.node.id);
    if (c.inQueue && insight) {
      store.toggleSelected(insight.id);
      store.toast(t('list.removedFromQueue', [nameOfPath(c.node.path)]));
    } else {
      store.addManualCandidate(c.node);
    }
  }

  function confirmRoutineContext() {
    const c = listCtx;
    listCtx = null;
    if (c) store.addRoutineFromNode(c.node);
  }

  function nameOfPath(path: string): string {
    if (path === '/' || path === '') return '/';
    return path.slice(path.lastIndexOf('/') + 1);
  }

  function ago(ts: number): string {
    const d = Math.round((Date.now() - ts) / 86400000);
    if (d <= 0) return t('time.today');
    if (d === 1) return t('time.yesterday');
    return t('time.daysAgo', [d]);
  }
  function clockAt(ts: number): string {
    return new Date(ts).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  }

  function listIn(_el: Element, { index, base = 0 }: { index: number; base?: number }) {
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) return { duration: 0 };
    return {
      duration: 300,
      delay: base + Math.min(index, 8) * 30,
      easing: cubicOut,
      css: (tm: number) =>
        `opacity:${tm};transform:translateY(${(12 * (1 - tm)).toFixed(1)}px) scale(${(0.99 + 0.01 * tm).toFixed(4)})`
    };
  }

  const TABS = $derived<[SubTab, string, string][]>([
    ['smart', 'spark', t('sub.tab.smart')],
    ['explorer', 'layers', t('sub.tab.explorer')],
    ['history', 'clock', t('sub.tab.history')],
    ['routines', 'routine', t('sub.tab.routines')]
  ]);
  const tabIndex: Record<SubTab, number> = {
    smart: 0,
    explorer: 1,
    history: 2,
    routines: 3
  };
  const panelWidth = $derived(100 / TABS.length);
  const pagerOffset = $derived(tabIndex[store.subTab] * panelWidth);

  /** Stored cadences were once `cadence.weekly`; map them to the dict keys. */
  function cadenceLabel(cadence: string) {
    return t(cadence.startsWith('routine.') ? cadence : `routine.${cadence}`);
  }

  // Escape dismisses the open context menu; without this the only way out is
  // choosing an item.
  $effect(() => {
    if (!listCtx) return;
    function onKey(e: KeyboardEvent) {
      if (e.key === 'Escape') listCtx = null;
    }
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

</script>

<div class="subpage">
  <header class="sp-head" data-tauri-drag-region>
    <!-- Limit deep dragging to the volume group. The review dialog and tab bar
         are also mounted in this header. -->
    <div class="heading-left" data-tauri-drag-region="deep">
      <button type="button" class="btn btn-quiet sp-back" onclick={() => store.goHome()} aria-label={t('common.back')}>
        <Icon name="chevronLeft" size={16} />
      </button>

      {#if origin && store.subTab === 'explorer'}
        <button class="btn btn-quiet return-source" onclick={() => changeTab('smart')}>
          <Icon name="chevronLeft" size={14} />{t('disk.return')}
        </button>
      {/if}
      {#if store.subTab !== 'explorer'}
        <span class="sp-total" title={store.scopePath ?? ''}>
          <Icon name="hardDrive" size={16} />{store.scanVolume?.name ?? store.scopePath ?? '—'}
        </span>
      {/if}
    </div>
    {#if store.receipt}
      <button class="btn btn-quiet receipt-link" onclick={e => review.open(e.currentTarget, true)}>{t('batch.result')}</button>
    {/if}
    <CleanupReview bind:this={review} />
    <div class="sp-tabbar">
      <div
        class="segmented"
        style="--tabs:{TABS.length}"
        role="tablist"
        aria-label={t('sub.tabsLabel')}
      >
        <span
          class="segmented-thumb"
          style="width: calc(100%/{TABS.length}); transform: translateX({tabIndex[store.subTab] * 100}%)"
          aria-hidden="true"
        ></span>
        {#each TABS as [tabId, icon, label]}
          <button
            type="button"
            role="tab"
            id={'tab-' + tabId}
            tabindex={store.subTab === tabId ? 0 : -1}
            onkeydown={e => {
              if (!['ArrowRight','ArrowLeft'].includes(e.key)) return;
              e.preventDefault();
              const next = TABS[(tabIndex[tabId] + (e.key === 'ArrowLeft' ? -1 : 1) + TABS.length) % TABS.length][0];
              void changeTab(next, false);
              document.getElementById('tab-' + next)?.focus();
            }}
            aria-selected={store.subTab === tabId}
            class="seg-tab"
            class:seg-tab-on={store.subTab === tabId}
            onclick={() => changeTab(tabId)}
          >
            <Icon name={icon} size={13.5} />
            {label}
          </button>
        {/each}
      </div>
    </div>
  </header>

  <div class="sp-body" class:overview-active={store.subTab === 'smart'}>
    <div class="pager" style="width:{TABS.length * 100}%; transform: translateX(-{pagerOffset}%)">
      <!-- SMART -->
      <div class="pager-panel" role="tabpanel" aria-labelledby="tab-smart" inert={store.subTab !== 'smart'} style="width:{panelWidth}%">
        <div class="smart-scroll">
          <section class="smart-sheet" aria-label={t('home.card.smart')}>
            {#if store.smartItems.length}
              <h2>{t('home.scan.count', [store.smartItems.length])}</h2>
            {/if}
            {#if inlineStatus}
              <SmartScanStatus />
            {:else if store.scanError}
              <p class="sched-banner-text" role="alert">{store.scanError}</p>
            {/if}
            {#if changedItems && !inlineStatus}
              <div class="sched-banner">
                <div class="sched-banner-text" role="status">{t('disk.changedSuggestions')}</div>
                <button type="button" class="sched-banner-btn" disabled={store.scanning}
                  onclick={() => store.rescan()}>{t('home.scan.rescan')}</button>
              </div>
            {/if}
            {#if store.scheduledPending}
              <div class="sched-banner">
                <span class="sched-banner-text">
                  {t('scheduled.pending', [String(store.scheduledPending.pending + store.scheduledPending.ruleMatches)])}
                </span>
                <button type="button" class="sched-banner-btn" onclick={() => store.dismissScheduledPending()}>
                  {t('scheduled.later')}
                </button>
              </div>
            {/if}
            {#each smartRows as item, i (item.id)}
              {@const checked = store.isSelected(item.id)}
              {@const changed = store.changeAffects(item.path)}
              <article class="smart-card" in:listIn={{ index: i }}>
                <button
                  type="button"
                  role="checkbox"
                  aria-checked={checked}
                  disabled={!store.canClean || !store.eligible(item.path)}
                  aria-label={item.path + ' · ' + (changed ? t('disk.changed') : item.safety === 'safe' && recyclable(item) ? t('dash.comp.safe') : t('sub.reviewBadge'))}
                  class="check-box"
                  class:check-on={checked}
                  onclick={() => store.toggleSelected(item.id)}
                >
                  <Icon name="check" size={12} stroke={2.4} class="check-icon" />
                </button>

                <span
                  class="type-tile"
                  style="color: {item.safety === 'safe' ? 'var(--color-ok)' : 'var(--color-warn)'}"
                >
                  <Icon
                    name={kindIcon(item)}
                    size={16}
                  />
                </span>

                <div class="smart-info">
                  <button class="smart-name" aria-expanded={expanded === item.id}
                    onclick={() => expanded = expanded === item.id ? '' : item.id}>
                    {item.name || kindTitle(item)} {expanded === item.id ? '⌄' : '›'}
                  </button>
                  {#if item.reason}
                    <p class="smart-reason" class:summary={expanded !== item.id}>{reasonText(item)}</p>
                  {/if}
                  {#if expanded === item.id}
                    <button class="smart-meta" dir="auto"
                      onclick={e => drill(item.isDir ? item.path : item.path.slice(0, item.path.lastIndexOf('/')) || '/', e.currentTarget)}>
                      {item.path} →
                    </button>
                    <p class="smart-source">{t('disk.' + (item.source || 'catalog'))} · {kindTitle(item)}</p>
                    {#if cleanupCommandText(item)}
                      <details class="smart-clean">
                        <summary class="clean-method">{t('batch.suggestion')}</summary>
                        <code>{cleanupCommandText(item)}</code>
                      </details>
                    {/if}
                  {/if}
                </div>
                <b>{formatSize(item.size)}</b>

                <button
                  type="button"
                  disabled={!store.canClean || !store.eligible(item.path)}
                  class="routine-mini"
                  title={t('sub.addRoutine')}
                  aria-label={t('sub.addRoutine')}
                  onclick={() => store.addRoutineFromFinding(item)}
                >
                  <Icon name="clock" size={14} />
                </button>

                <span class="ai-badge" class:caution={changed || item.safety !== 'safe' || !recyclable(item)}>
                  {changed ? t('disk.changed') : item.safety === 'safe' && recyclable(item) ? t('dash.comp.safe') : t('sub.reviewBadge')}
                </span>
              </article>
            {:else}
              {#if !inlineStatus || store.smartItems.length}
                <div class="panel-empty" in:fade={{ duration: 300 }}>
                  <Icon name="info" size={24} />
                  <p role="status">{store.smartItems.length ? t('sub.noSelected') : t('home.scan.' + store.scanStatus)}</p>
                </div>
              {/if}
            {/each}
          </section>
        </div>
      </div>

      <!-- EXPLORER -->
      <div class="pager-panel" role="tabpanel" aria-labelledby="tab-explorer" inert={store.subTab !== 'explorer'} style="width:{panelWidth}%">
        {#if visitedExplorer || store.subTab === 'explorer'}<ExplorerColumns />{/if}
      </div>

      <!-- HISTORY -->
      <div class="pager-panel" role="tabpanel" aria-labelledby="tab-history" inert={store.subTab !== 'history'} style="width:{panelWidth}%">
        <div class="hist-scroll">
          {#if receipt}
            <button class="hist-card latest" onclick={e => review.open(e.currentTarget, true)}>
              <b>{t('batch.result')}</b>
              {#if receipt.unknown}
                <span class="caution">{t('batch.unknown')}</span>
              {:else}
                <span>{t('batch.counts', [succeeded, receipt.results.length - succeeded - skipped, skipped])}</span>
                <span>{t('batch.processed', [formatSize(receipt.bytes)])}</span>
              {/if}
              <Icon name="chevronRight" />
            </button>
          {/if}
          {#each store.history as rec, i (rec.id)}
            <article class="hist-card" in:listIn={{ index: i }}>
              <span class="hist-status">
                <Icon name="check" size={17} stroke={2.6} />
              </span>

              <div class="hist-info">
                <div class="hist-card-top">
                  <p class="hist-card-title">
                    {rec.automatic ? t('hist.autoTitle') : t('hist.manualTitle')}
                  </p>
                  {#if rec.automatic}
                    <span class="hist-auto-badge"><Icon name="bolt" size={10} /> {t('hist.autoBadge')}</span>
                  {/if}
                </div>
                <p class="hist-when">
                  {t('hist.when', [ago(rec.atMs), clockAt(rec.atMs), rec.items])}
                </p>

                <div class="hist-chips">
                  {#each rec.titles as title}
                    <span class="hist-chip">{title}</span>
                  {/each}
                </div>
              </div>

              <div class="hist-released">
                <span class="num hist-bytes">{formatSize(rec.bytes)}</span>
                <span class="hist-released-label">{t('hist.released')}</span>
              </div>
            </article>
          {:else}
            {#if !receipt}<div class="panel-empty" in:fade={{ duration: 300 }}>
              <Icon name="clock" size={24} style="color: var(--color-faint)" />
              <p>{t('hist.empty')}</p>
            </div>{/if}
          {/each}
        </div>
      </div>

      <!-- ROUTINES -->
      <div class="pager-panel" role="tabpanel" aria-labelledby="tab-routines" inert={store.subTab !== 'routines'} style="width:{panelWidth}%">
        <div class="routine-scroll">
          <div class="rt-block">
            <div class="rt-block-head">
              <h3 class="rt-block-title">{t('routines.tasksTitle')}</h3>
              <span class="rt-count chip">{store.routines.length + store.cleanupRules.length}</span>
              <RoutineComposer />
            </div>
            {#each store.routines as r, i (r.id)}
              <article class="rt-card" class:rt-card-off={!r.enabled} in:listIn={{ index: i }}>
                <span class="rt-card-icon" class:rt-card-icon-on={r.mode === 'auto'}>
                  <Icon name={r.mode === 'auto' ? 'bolt' : 'clock'} size={15} />
                </span>
                <div class="rt-card-body">
                  <div class="rt-card-top">
                    <p class="rt-card-name">{r.title}</p>
                    <span class="rt-chip" class:rt-chip-on={r.mode === 'auto'}>
                      {r.mode === 'auto' ? t('routine.mode.auto') : t('routine.mode.approve')}
                    </span>
                  </div>
                  <p class="rt-card-meta num">
                    {cadenceLabel(r.cadence)} · ≈{formatSize(r.averageBytes)}
                  </p>
                  {#if r.paths.length}
                    <p class="rt-card-path" title={r.paths.join(', ')}>{r.paths[0]}</p>
                  {/if}
                </div>
                <div class="rt-card-actions">
                  <button
                    type="button"
                    class="switch"
                    class:switch-on={r.enabled}
                    role="switch"
                    aria-checked={r.enabled}
                    aria-label={t('routines.toggleAria', [r.title])}
                    title={t('routines.toggleAria', [r.title])}
                    onclick={() => store.setSavedRoutineEnabled(r.id, !r.enabled)}
                  >
                    <span class="switch-knob"></span>
                  </button>
                  <TaskMoreMenu
                    entityTitle={r.title}
                    enabled={r.enabled}
                    onRun={() => void store.runSavedRoutine(r.id)}
                    onEdit={() => openRoutineEditor(r)}
                    onDelete={() => void store.deleteSavedRoutine(r.id)}
                  />
                </div>
              </article>
            {/each}

            {#each store.cleanupRules as rule (rule.id)}
              <div class="rt-card" class:rt-card-off={!rule.enabled}>
                <!-- A real button (not role="button" on the card) so the switch
                     and menu stay independent accessibility nodes. -->
                <button type="button" class="rt-card-main" title={t('settings.edit')} onclick={() => openRuleEditor(rule)}>
                  <span class="rt-card-icon">
                    <Icon name="filter" size={14} />
                  </span>
                  <div class="rt-card-body">
                    <div class="rt-card-top">
                      <p class="rt-card-name">{rule.name}</p>
                      <span class="rt-chip">{t('routines.ruleBadge')}</span>
                    </div>
                    <p class="rt-card-meta" title={`${rule.dir} · ${rule.pattern}`}>
                      {rule.dir} · <code>{rule.pattern}</code>
                      {#if rule.olderThanDays > 0}
                        · {t('settings.ruleDays', [String(rule.olderThanDays)])}
                      {/if}
                    </p>
                  </div>
                </button>
                <div class="rt-card-actions">
                  <button
                    type="button"
                    class="switch"
                    class:switch-on={rule.enabled}
                    role="switch"
                    aria-checked={rule.enabled}
                    aria-label={t('routines.toggleAria', [rule.name])}
                    title={t('routines.toggleAria', [rule.name])}
                    onclick={() => void store.toggleCleanupRule(rule)}
                  >
                    <span class="switch-knob"></span>
                  </button>
                  <TaskMoreMenu
                    entityTitle={rule.name}
                    enabled={rule.enabled}
                    onRun={() => void store.runCleanupRule(rule)}
                    onEdit={() => openRuleEditor(rule)}
                    onDelete={() => void store.removeCleanupRule(rule.id)}
                  />
                </div>
              </div>
            {/each}

            {#if store.routines.length === 0 && store.cleanupRules.length === 0}
              <p class="rt-empty">{t('routines.empty2')}</p>
            {/if}
          </div>

          {#if store.subTab === 'routines'}
            <EnvironmentPanel />
          {/if}
        </div>
      </div>

    </div>
  </div>

  <footer class="sp-status">
    <span class="sp-status-l">
      {#if emptyStatus && store.scopePath}
        <span class="status-scope" title={store.scopePath}>{t('home.scan.scope', [store.scopePath])}</span>
      {:else if store.subTab === 'smart' || store.subTab === 'explorer'}
        {t('sub.statusOrder')}
      {/if}
      {#if store.scanPhase === 'scanning'}
        <span class="status-progress">· {t('sub.statusScanning', [Math.min(99, Math.round(store.progress.percent))])}</span>
      {:else if !inSuggestions}
        <span class="status-progress">· {store.scanStatus === 'suggestions'
          ? t('sub.statusAnalysed', [String(store.smartItems.length)]) : t('home.scan.' + store.scanStatus)}</span>
      {/if}
    </span>
    {#if inSuggestions && !emptyStatus}
      <span class="sp-status-r">
        <button
          type="button"
          class="status-link"
          class:status-link-on={smartFilter === 'selected'}
          aria-pressed={smartFilter === 'selected'}
          title={t('sub.onlySelectedHint')}
          onclick={() =>
            (smartFilter = smartFilter === 'selected' ? 'all' : 'selected')}
        >
          {t('sub.onlySelected')}
        </button>
        <button type="button" class="status-link" disabled={!store.canClean || !store.safeItems.length} onclick={selectAllSmart}>{t('batch.safe')}</button>
        <button type="button" class="status-link" onclick={deselectAllSmart}>{t('sub.deselectAll')}</button>
      </span>
    {/if}
    <button type="button" class="sp-confirm" disabled={!store.canClean || !queue.length || queue.some(item => !store.eligible(item.path))}
      title={queue.length && (!store.canClean || queue.some(item => !store.eligible(item.path))) ? t('batch.readonly') : undefined}
      onclick={e => review.open(e.currentTarget)}>
      {queue.length ? t('batch.review', [queue.length]) + ' · ≈ ' + formatSize(queue.reduce((n, f) => n + f.size, 0)) : t('sub.noSelected')}
    </button>
  </footer>
</div>

<style>
  .subpage {
    height: 100%;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  .heading-left { min-width: 0; display: flex; align-items: center; gap: 12px; }
  .receipt-link { grid-column: 3; justify-self: end; }
  .sp-head {
    display: grid;
    grid-template-columns: 1fr min(46vw, 480px) 1fr;
    align-items: center;
    gap: 12px;
    padding: calc(10px + var(--titlebar-inset-y, 0px)) clamp(14px, 2.6vw, 32px) 8px;
    flex: none;
  }
  .sp-back {
    width: 34px;
    height: 34px;
    padding: 0;
    border-radius: 10px;
    border: 1px solid var(--color-border);
  }
  .sp-total {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
    color: var(--color-muted);
    font-size: 13px;
    font-weight: 550;
  }
  .sp-confirm {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 34px;
    padding: 0 18px;
    border: none;
    border-radius: 10px;
    background: var(--color-cta-bg);
    color: var(--color-cta-fg);
    font-size: 13px;
    font-weight: 620;
    white-space: nowrap;
    cursor: default;
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 60%, transparent) inset,
      0 14px 30px -14px var(--color-shadow);
  }
  .sp-confirm:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .sp-tabbar { grid-column: 2; grid-row: 1; }
  .segmented {
    position: relative;
    display: grid;
    grid-template-columns: repeat(var(--tabs, 4), 1fr);
    padding: 3px;
    border-radius: 12px;
    background: var(--color-surface);
    box-shadow: inset 0 0 0 1px var(--color-border);
  }
  .segmented-thumb {
    position: absolute;
    top: 3px;
    bottom: 3px;
    left: 0;
    border-radius: 9px;
    background: var(--color-cta-bg);
    box-shadow: inset 0 0 0 1px color-mix(in oklch, var(--color-violet) 50%, transparent);
    transition: transform 0.26s cubic-bezier(0.4, 0, 0.2, 1);
  }
  .seg-tab {
    position: relative;
    z-index: 1;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    height: 30px;
    border: none;
    background: transparent;
    border-radius: 9px;
    font-size: 12.5px;
    font-weight: 550;
    color: var(--color-muted);
    cursor: default;
  }
  .seg-tab-on,
  .seg-tab-on:hover {
    color: var(--color-cta-fg);
  }
  .sp-body {
    flex: 1;
    min-height: 0;
    margin: 14px clamp(14px, 2.6vw, 32px) 0;
    /* Keyboard focus during the slide must not scroll the pager itself. */
    overflow: clip;
    border-radius: 16px;
    border: 1px solid var(--color-border);
    background: color-mix(in oklch, var(--color-surface) 40%, transparent);
  }
  .overview-active { background: transparent; border-color: transparent; }
  .pager {
    display: flex;
    height: 100%;
    transition: transform 0.32s cubic-bezier(0.22, 1, 0.36, 1);
  }
  @media (prefers-reduced-motion: reduce) {
    .pager, .segmented-thumb { transition: none; }
  }
  .pager-panel {
    min-width: 0;
    height: 100%;
    overflow: hidden;
  }
  .sched-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin: 12px 16px 0;
    padding: 9px 12px;
    border-radius: 10px;
    border: 1px solid color-mix(in oklch, var(--color-violet) 40%, transparent);
    background: color-mix(in oklch, var(--color-violet) 10%, transparent);
  }
  .sched-banner-text {
    overflow-wrap: anywhere;
    font-size: 12px;
    color: var(--color-fg);
  }
  .sched-banner-btn {
    flex: none;
    padding: 4px 10px;
    border-radius: 7px;
    border: 1px solid var(--color-border);
    background: transparent;
    color: var(--color-muted);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
  }
  .status-scope { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .status-progress {
    margin-left: 2px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--color-muted);
  }
  .sp-status {
    display: flex;
    align-items: center;
    flex: none;
    padding: 12px 3%; gap: 16px;
  }
  .sp-status-l {
    flex: 1; min-width: 0;
    display: inline-flex;
    align-items: center;
    gap: 10px;
    font-family: var(--font-mono);
    font-size: 12px;
    letter-spacing: normal;
    color: var(--color-faint);
  }
  .sp-status-r {
    max-width: 48%;
    margin-left: auto;
    display: inline-flex;
    gap: 14px;
  }
  .status-link {
    border: none;
    background: transparent;
    padding: 0;
    font-family: var(--font-mono);
    font-size: 12px;
    letter-spacing: normal;
    color: var(--color-faint);
    cursor: default;
  }
  .status-link:hover {
    color: var(--color-fg);
  }
  .status-link-on {
    color: var(--color-violet);
  }
  .panel-empty {
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    font-size: 12.5px;
    color: var(--color-faint);
  }
  .check-box {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 20px;
    height: 20px;
    flex: none;
    border-radius: 6px;
    border: 1px solid var(--color-stroke);
    background: transparent;
    color: transparent;
    cursor: default;
  }
  .check-box.check-on {
    background: var(--color-cta-bg);
    border-color: var(--color-cta-bg);
    color: var(--color-cta-fg);
    box-shadow: 0 0 0 3px color-mix(in oklch, var(--color-violet) 22%, transparent);
  }
  .check-box :global(.check-icon) {
    transition: transform 0.18s cubic-bezier(0.2, 1.4, 0.4, 1);
    transform: scale(0.6);
  }
  .check-box.check-on :global(.check-icon) {
    transform: scale(1);
  }
  .smart-scroll { height: 100%; overflow-y: auto; padding: 0 14px 14px; }
  .smart-sheet {
    max-width: 990px;
    margin: 8px auto;
    padding: 0 22px;
    background: var(--color-surface);
    border: 1px solid var(--color-border);
    border-radius: 19px;
    box-shadow: 0 7px 20px -14px var(--color-shadow);
  }
  .smart-sheet h2 { padding: 16px 6px; font-size: 15px; font-weight: 630; }
  .smart-sheet .panel-empty { min-height: 146px; }
  .smart-card {
    display: flex;
    align-items: center;
    gap: 13px;
    padding: 11px 6px;
    border-top: 1px solid var(--color-border);
  }
  .latest { justify-content: space-between; width: 100%; }
  .caution, .ai-badge.caution { border-color: transparent; color: var(--color-warn); background: var(--color-amber-bg); }
  .type-tile {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 36px;
    height: 36px;
    flex: none;
    border-radius: 10px;
    background: color-mix(in oklch, currentColor 13%, transparent);
  }
  .smart-info {
    min-width: 0;
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .smart-name {
    margin: 0;
    font-size: 13.5px;
    font-weight: 620;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .smart-name, .smart-meta { text-align: left; align-self: flex-start; max-width: 100%; }
  .smart-meta {
    font: 12px/1.6 var(--font-mono);
    color: var(--color-pri);
    overflow-wrap: anywhere;
  }
  .smart-meta:hover { text-decoration: underline; }
  .smart-reason, .smart-source {
    margin: 0;
    font-size: 12px;
    color: var(--color-muted);
    overflow-wrap: anywhere;
  }
  .summary { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .smart-clean {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 3px 0 0;
    font-size: 12px;
    color: var(--color-faint);
  }
  .smart-clean code {
    overflow-wrap: anywhere;
    padding: 1px 6px;
    border-radius: 6px;
    background: color-mix(in srgb, var(--color-text) 8%, transparent);
    font-size: 12px;
  }
  .ai-badge {
    flex: none;
    display: inline-flex;
    align-items: center;
    height: 22px;
    padding: 0 10px;
    border-radius: 7px;
    font-family: var(--font-mono);
    font-size: 12px;
    font-weight: 650;
    letter-spacing: 0.06em;
  }
  .ai-badge {
    color: var(--color-ok);
    border: 1px solid color-mix(in oklch, var(--color-ok) 55%, transparent);
    background: var(--color-mint);
  }
  .routine-mini {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 28px;
    height: 28px;
    border-radius: 8px;
    border: 1px solid var(--color-border);
    background: transparent;
    color: var(--color-faint);
    cursor: default;
    transition: color 0.15s ease, border-color 0.15s ease, background 0.15s ease;
  }
  .routine-mini:hover {
    color: var(--color-accent);
    border-color: color-mix(in oklch, var(--color-accent) 55%, var(--color-border));
    background: color-mix(in oklch, var(--color-accent) 8%, transparent);
  }
  .hist-scroll {
    height: 100%;
    overflow-y: auto;
    padding: 16px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .hist-card {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 15px 17px;
    border-radius: 13px;
    border: 1px solid var(--color-border);
    background: linear-gradient(
      180deg,
      color-mix(in oklch, var(--color-surface) 96%, var(--color-sheen) 1%),
      color-mix(in oklch, var(--color-surface) 98%, var(--color-shadow) 4%)
    );
  }
  .hist-status {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 40px;
    height: 40px;
    flex: none;
    border-radius: 11px;
    color: var(--color-ok);
    background: color-mix(in oklch, var(--color-ok) 15%, transparent);
  }
  .hist-info {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 5px;
  }
  .hist-card-top {
    display: flex;
    align-items: center;
    gap: 9px;
  }
  .hist-card-title {
    margin: 0;
    font-size: 14px;
    font-weight: 630;
  }
  .hist-auto-badge {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 19px;
    padding: 0 7px;
    border-radius: 6px;
    font-size: 12px;
    font-weight: 600;
    color: var(--color-accent-hi);
    background: color-mix(in oklch, var(--color-accent) 14%, transparent);
  }
  .hist-when {
    margin: 0;
    font-size: 12px;
    color: var(--color-faint);
  }
  .hist-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 2px;
  }
  .hist-chip {
    font-size: 12px;
    padding: 3px 9px;
    border-radius: 7px;
    background: color-mix(in oklch, var(--color-surface-2) 80%, transparent);
    color: var(--color-muted);
  }
  .hist-released {
    flex: none;
    display: flex;
    flex-direction: column;
    align-items: flex-end;
    gap: 2px;
  }
  .hist-bytes {
    font-size: 22px;
    font-weight: 650;
    letter-spacing: -0.02em;
    color: var(--color-ok);
  }
  .hist-released-label {
    font-family: var(--font-mono);
    font-size: 12px;
    letter-spacing: 0.14em;
    color: color-mix(in oklch, var(--color-ok) 80%, var(--color-sheen));
  }

  /* ---- routines page ---- */
  .routine-scroll {
    height: 100%;
    overflow-y: auto;
    padding: 18px 20px;
    display: flex;
    flex-direction: column;
    gap: 26px;
  }
  .rt-block-head {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 12px;
  }
  .rt-block-title {
    margin: 0;
    font-size: 13px;
    font-weight: 650;
    letter-spacing: -0.01em;
  }
  .rt-count {
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--color-faint);
  }
  .switch {
    position: relative;
    width: 34px;
    height: 20px;
    padding: 0;
    border-radius: 999px;
    border: 1px solid var(--color-border);
    background: var(--color-surface-3);
    cursor: pointer;
    transition: background 0.15s ease, border-color 0.15s ease;
  }
  .switch-knob {
    position: absolute;
    top: 2px;
    left: 2px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: var(--color-surface);
    box-shadow: 0 1px 2px rgb(0 0 0 / 0.2);
    transition: transform 0.15s ease;
  }
  .switch-on {
    background: var(--color-violet);
    border-color: transparent;
  }
  .switch-on .switch-knob {
    transform: translateX(14px);
  }
  .rt-card-off {
    opacity: 0.55;
  }
  .rt-card {
    display: flex;
    align-items: center;
    gap: 13px;
    padding: 13px 15px;
    margin-bottom: 10px;
    border-radius: 13px;
    border: 1px solid var(--color-border);
    background: linear-gradient(
      180deg,
      color-mix(in oklch, var(--color-surface) 96%, var(--color-sheen) 1%),
      color-mix(in oklch, var(--color-surface) 98%, var(--color-shadow) 4%)
    );
  }
  /* Clickable rule-card body: a real button so nested controls stay their
     own accessibility nodes (the old role="button" wrapper swallowed them). */
  .rt-card-main {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 13px;
    padding: 0;
    border: none;
    background: transparent;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: default;
  }
  .rt-card-main:focus-visible {
    outline: 2px solid var(--color-violet);
    outline-offset: 3px;
    border-radius: 8px;
  }
  .rt-card-icon {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 34px;
    height: 34px;
    flex: none;
    border-radius: 10px;
    color: var(--color-muted);
    background: var(--color-surface-2);
  }
  .rt-card-icon-on {
    color: var(--color-accent-hi);
    background: color-mix(in oklch, var(--color-accent) 15%, transparent);
  }
  .rt-card-body {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .rt-card-top {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .rt-card-name {
    margin: 0;
    font-size: 13.5px;
    font-weight: 630;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .rt-card-meta {
    margin: 0;
    font-size: 12px;
    color: var(--color-faint);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .rt-card-path {
    margin: 0;
    font-size: 12px;
    color: var(--color-faint);
    opacity: 0.85;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .rt-chip {
    flex: none;
    font-family: var(--font-mono);
    font-size: 12px;
    font-weight: 600;
    letter-spacing: 0.04em;
    padding: 2px 8px;
    border-radius: 6px;
    background: var(--color-surface-2);
    color: var(--color-muted);
  }
  .rt-chip-on {
    background: color-mix(in oklch, var(--color-accent) 16%, transparent);
    color: var(--color-accent-hi);
  }
  .rt-card-actions {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .rt-empty {
    margin: 6px 0 10px;
    font-size: 12px;
    color: var(--color-faint);
  }

</style>
