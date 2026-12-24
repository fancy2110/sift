<script lang="ts">
  import { store } from '../store.svelte';
  import { t } from '../i18n.svelte';
  import Icon from './Icon.svelte';

  // A partial scan can mask an analysis error. An uncertain receipt takes
  // precedence over file changes, even if a later revision clears the list.
  const status = $derived(store.scanPhase === 'completed' && store.analysisPhase !== 'ready'
    ? store.analysisStatus : store.scanStatus);
  const title = $derived(store.awaitingVerification ? t('batch.unknown') : t('home.scan.' + status));
  const retry = $derived(store.scanPhase === 'completed' || store.scanPhase === 'failed' || store.scanPhase === 'stopped');
  const hint = $derived(store.awaitingVerification || !retry || status === 'analyzing'
    ? t('disk.readonly') : t(status === 'partial' && store.restricted ? 'sub.partialHint' : 'sub.refreshHint'));
</script>

<div class="scan-state" class:compact={store.smartItems.length > 0}>
  <span class="symbol"><Icon name={status === 'outdated' ? 'clock' : 'info'} size={21} /></span>
  <div class="copy">
    <div role="status" aria-live={store.scanError === title ? 'assertive' : 'polite'} aria-atomic="true">
      <h3>{title}</h3>
      <p>{hint}</p>
    </div>
    {#if store.scanError && store.scanError !== title}
      <p role="alert">{store.scanError}</p>
    {/if}
  </div>
  <div class="actions">
    {#if retry}
      <button class="btn btn-primary" type="button" disabled={store.scanning || !store.scopePath}
        onclick={() => void store.rescan()}>
        <Icon name="refresh" size={14} />{t('home.scan.rescan')}
      </button>
    {/if}
    {#if store.restricted}
      <button class="btn btn-quiet permissions" type="button" aria-haspopup="dialog"
        onclick={() => store.showPermissions()}>
        {t('sub.permissions', [store.unread || store.permissionRequests.length])}<Icon name="chevronRight" size={14} />
      </button>
    {/if}
  </div>
</div>

<style>
  .scan-state {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    align-items: center;
    gap: 16px 14px;
    padding: 28px 4px 12px;
    border-top: 1px solid var(--color-border);
  }
  .symbol {
    display: grid;
    place-items: center;
    width: 42px;
    height: 42px;
    border-radius: 13px;
    color: var(--color-pri);
    background: color-mix(in oklch, var(--color-violet) 12%, transparent);
  }
  .copy { overflow-wrap: anywhere; }
  h3 { font-size: 16px; font-weight: 630; }
  p { margin: 4px 0 0; font-size: 13px; line-height: 1.55; color: var(--color-muted); }
  [role=alert] { color: var(--color-warn); }
  .actions { grid-column: 2; display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .permissions { gap: 4px; padding-inline: 10px; color: var(--color-pri); }
  .compact { grid-template-columns: auto minmax(0, 1fr) auto; padding-block: 16px; }
  .compact .actions { grid-column: 3; }
  .compact h3 { font-size: 14px; }
  .compact p { font-size: 12px; }
</style>
