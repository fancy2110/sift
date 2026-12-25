<script lang="ts">
  import { onMount, type Component } from 'svelte';
  import { store } from '../lib/store.svelte';
  import { formatSize } from '../lib/format';
  import { t } from '../lib/i18n.svelte';
  import Icon from '../lib/components/Icon.svelte';
  import ScanSwitch from '../lib/components/ScanSwitch.svelte';
  import QuickView from '../lib/components/QuickView.svelte';

  const busy = $derived(store.scanning || store.switching || store.cleaning || store.analysisPhase === 'analyzing');

  let SettingsDialog = $state<Component | null>(null);
  $effect(() => {
    if (store.settingsOpen && !SettingsDialog) {
      import('../lib/components/SettingsDialog.svelte').then(module => SettingsDialog = module.default);
    }
  });

  const volume = $derived(store.scanVolume);
  const target = $derived(store.scopePath ?? volume?.mountPoint);
  const name = $derived(volume?.name || target?.split(/[/\\]/).filter(Boolean).pop() || target || '—');
  const status = $derived(t('home.scan.' + store.scanStatus));
  const suggestions = $derived(store.analysisPhase === 'ready' && !store.analysisStale && store.hasFindings);
  const used = $derived(store.usedPercent);
  const live = $derived(store.scanPhase === 'completed' ? store.liveScope : null);

  function browse() {
    if (target) void store.openExplorer(target);
    store.goSub('explorer');
  }

  onMount(() => {
    void store.refreshVolumes();
    const timer = setInterval(() => { if (!store.quickView) void store.refreshVolumes(); }, 60_000);
    return () => clearInterval(timer);
  });
</script>

<div class="hub">
  <header data-tauri-drag-region="deep">
    <span class="brand"><Icon name="spark" size={15} />{t('home.siftAi')}</span>
    <span class="hub-scope" role="img" title={target} aria-label={t('home.scan.scope', [target ?? '—'])}>
      <Icon name="hardDrive" size={19} /><span>{name}</span>
    </span>
    <button class="btn-icon hub-settings-btn" aria-label={t('home.settings')}
      title={t('home.settings')} onclick={() => store.openSettings()}>
      <Icon name="settings" size={17} />
    </button>
  </header>

  <div class="hub-center"><ScanSwitch /></div>
  <div class="hub-stats" id="scan-state">
    <span class="hub-eyebrow" role="status" class:sr-only={suggestions}
      class:problem={store.scanPhase === 'failed' || store.scanStatus === 'error'}>
      {store.scanPhase === 'idle' ? t('disk.start') + ' · ' + t('quick.full') : store.awaitingVerification ? t('batch.unknown') : status}
    </span>
    {#if suggestions}
      <button class="btn btn-primary suggestions" onclick={() => store.goSub('smart')}>
        {t('batch.view', [store.smartItems.length])}<Icon name="chevronRight" size={15} />
      </button>
    {:else if store.scanning || (store.hasProgress && !store.analysisStale && !store.partialScan)}
      <span>{t('home.scan.files', [store.progress.files.toLocaleString()])}</span>
    {/if}
    {#if store.analysisStale}
      <span>{t('disk.readonly')} · {t('home.scan.previous')} · {t('home.scan.files', [store.progress.files.toLocaleString()])}</span>
      {#if live?.bytes != null}
        <span class="live-size">{t('home.scan.currentSpace')} {live.exact ? '' : '≥ '}{formatSize(live.bytes)}</span>
      {/if}
    {:else if store.partialScan && store.scanPhase === 'completed'}
      <span class="warning">{store.stale ? t('explorer.unverified') : t('batch.unread', [store.unread])} · {t('disk.readonly')}</span>
    {/if}
    {#if store.scanError}<span class="problem" title={store.scanError}>{store.scanError}</span>{/if}
  </div>

  <div class="quick-actions">
    <button class="btn btn-ghost quick-open" disabled={busy} onclick={() => store.quickView = 'locations'}>
      <Icon name="bolt" />{t('quick.title')}
    </button>
    <button class="btn btn-ghost quick-pick" disabled={busy} onclick={() => store.quickView = 'picker'}>
      <Icon name="folder" />{t('quick.pick')}
    </button>
  </div>
  {#if store.quickView}<QuickView picker={store.quickView === 'picker'} />{/if}

  <div class="hub-cards">
    <button class="hub-card" onclick={() => store.goFolders()}>
      <span class="glyph"><Icon name="pie" size={19} /></span>
      <span class="card-title">{t('home.card.dashboard')} · {name}</span>
      <strong aria-label={used == null ? undefined : t('location.used', [Math.round(used), name])}>
        {used == null ? '—' : Math.round(used) + '%'}
      </strong>
      <span>{volume && used != null ? t('home.healthFree', [formatSize(volume.availableBytes)]) : t('home.card.dashboardSub')}</span>
      {#if used != null}
        <span class="bar" aria-hidden="true"><span class:low={used > 80} class:critical={used > 92} style:width={used + '%'}></span></span>
      {/if}
    </button>
    <button class="hub-card" onclick={() => store.goSub('smart')}>
      <span class="glyph violet"><Icon name="spark" size={19} /></span>
      <span class="card-title">{t('home.card.smart')}</span>
      <strong>{suggestions ? formatSize(store.totalReclaimable) : '—'}</strong>
      <span>{suggestions ? t('dash.itemCount', [store.smartItems.length]) + (store.partialScan ? ' · ' + t('disk.readonly') : '')
        : store.analysisStale ? t('disk.readonly') : store.scanning || store.scanPhase === 'idle' ? t('disk.wait') : status}</span>
    </button>
    <button class="hub-card" onclick={browse}>
      <span class="glyph"><Icon name="layers" size={19} /></span>
      <span class="card-title">{t('home.card.explorer')}</span>
      <strong>{t('home.browse')}</strong>
      <span title={target}>{name}</span>
    </button>
    <button class="hub-card" onclick={() => store.goSub('history')}>
      <span class="glyph green"><Icon name="clock" size={19} /></span>
      <span class="card-title">{t('home.card.history')}</span>
      <strong>{formatSize(store.allTimeReclaimed)}</strong>
      <span>{t('dash.kpi.totalFreed')}</span>
    </button>
  </div>
  {#if SettingsDialog}<SettingsDialog />{/if}
</div>

<style>
  .hub {
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding-bottom: 26px;
    overflow: hidden;
  }
  header {
    width: 100%;
    height: 82px;
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: var(--titlebar-inset-y, 0px) 45px 0;
    color: var(--color-muted);
  }
  .brand, .hub-scope { display: flex; align-items: center; gap: 9px; font-weight: 600; }
  .brand { font: 600 12px var(--font-mono); letter-spacing: .06em; }
  .brand :global(svg) { color: var(--color-pri); }
  .hub-scope { position: absolute; left: 50%; transform: translateX(-50%); max-width: 50%; margin-top: 22px; }
  .hub-center { width: 100%; min-height: 0; flex: 1; display: grid; place-items: center; container-type: size; }
  .hub-stats {
    height: 46px;
    margin-bottom: 13px;
    max-width: 92%;
    display: flex;
    gap: 15px;
    align-items: center;
    justify-content: center;
    font-size: 13px;
    color: var(--color-muted);
    font-variant-numeric: tabular-nums;
  }
  .quick-actions { display: flex; gap: 10px; margin-bottom: 15px; }
  .quick-actions :global(svg) { color: var(--color-pri); }
  .quick-actions button:disabled { opacity: .5; }
  .suggestions { height: 36px; padding: 0 18px; border-radius: 12px; }
  .problem { color: var(--color-danger); }
  .warning { color: var(--color-warn); }
  .hub-cards { width: 91%; display: grid; grid-template-columns: repeat(4,minmax(0,1fr)); gap: 20px; }
  .hub-card {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    padding: 20px 23px;
    height: 186px;
    border-radius: var(--radius-card);
    border: 1px solid var(--color-border);
    background: var(--color-surface);
    box-shadow: 0 7px 20px -14px var(--color-shadow);
    font-size: 13px;
    color: var(--color-muted);
    text-align: left;
    min-width: 0;
  }
  .hub-card:hover { border-color: var(--color-stroke); }
  .hub-card > *, .hub-scope span, .hub-stats span:not(.sr-only) {
    max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .glyph {
    display: grid;
    place-items: center;
    width: 38px;
    height: 38px;
    border-radius: 11px;
    margin-bottom: 7px;
    color: var(--color-accent);
    background: color-mix(in srgb, var(--color-sky) 17%, var(--color-surface));
  }
  .green { color: var(--color-ok); background: var(--color-mint); }
  .violet { color: var(--color-pri); background: var(--color-tint); }
  .card-title { font-weight: 600; }
  strong { font-size: 25px; font-weight: 650; line-height: 1.2; color: var(--color-fg); }
  .bar { margin-top: auto; width: 100%; height: 4px; border-radius: 4px; background: var(--color-surface-3); }
  .bar span { display: block; height: 100%; background: var(--color-ok); border-radius: inherit; }
  .bar .low { background: var(--color-warn); }
  .bar .critical { background: var(--color-danger); }
  @media (max-height: 780px), (max-width: 1100px) {
    header { height: 62px; padding-inline: 27px; }
    .hub { padding-bottom: 16px; }
    .hub-stats { height: 38px; margin-bottom: 8px; font-size: 12px; }
    .hub-cards { width: 93%; gap: 14px; }
    .hub-card { height: 142px; padding: 12px 15px; gap: 3px; font-size: 12px; }
    .glyph { width: 30px; height: 30px; margin-bottom: 3px; }
    strong { font-size: 22px; }
  }
</style>
