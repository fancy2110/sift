<script lang="ts">
  import { store } from '../store.svelte';
  import { t } from '../i18n.svelte';
  import Icon from './Icon.svelte';

  let visible = $state(true);
  let hover = $state(false);
  let focus = $state(false);
  $effect(() => {
    if (!visible || hover || focus) return;
    const timeout = setTimeout(() => visible = false, 4500);
    return () => clearTimeout(timeout);
  });
</script>

<!-- Smart suggestions already have a persistent status and rescan action. -->
{#if visible && !(store.view === 'sub' && store.subTab === 'smart' && !store.showFolders)}
  <aside class="change-notice" class:below={store.view !== 'home'} onpointerenter={() => hover = true} onpointerleave={() => hover = false}
    onfocusin={() => focus = true} onfocusout={() => focus = false}>
    <Icon name="refresh" size={15} />
    <span role="status">{t('disk.changed')}</span>
    <button disabled={store.cleaning || store.switching || !store.scopePath}
      onclick={() => store.rescan()}>{t('home.scan.rescan')}</button>
    <button class="btn-icon" aria-label={t('common.close')} onclick={() => visible = false}>
      <Icon name="x" size={14} />
    </button>
  </aside>
{/if}

<style>
  aside {
    position: fixed;
    top: 154px;
    right: 20px;
    z-index: 55;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 11px 9px 14px;
    border-radius: 16px;
    background: var(--color-surface);
    border: 1px solid var(--color-border);
    box-shadow: 0 12px 36px -10px var(--color-shadow);
    font-size: 13px;
    max-width: 31vw;
  }
  .below { top: auto; bottom: 84px; }
  button:first-of-type { color: var(--color-pri); font-weight: 640; }
</style>
