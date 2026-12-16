<script lang="ts">
  import { store } from '../store.svelte';
  import { t } from '../i18n.svelte';
  import Icon from './Icon.svelte';
  import { fly } from 'svelte/transition';
  import { cubicOut } from 'svelte/easing';

  // Grantable TCC entries (an open panel genuinely authorizes these);
  // system/POSIX entries cannot be granted from the app and are read-only.
  let grantable = $derived(
    store.permissionRequests.filter((req) => req.tcc));
  let readonly = $derived(
    store.permissionRequests.filter((req) => !req.tcc));

  // Floating panel on the right edge so the permission list never reflows the
  // home layout. It stays collapsed by default — only the tab with the count
  // badge is visible; the user opens it on demand.
  let panel = $state<HTMLDialogElement>();
  $effect(() => {
    if (store.permissionsOpen && panel) panel.showModal();
  });
</script>

{#if store.restricted && store.view === 'home' && (store.scanning || store.scanPhase === 'completed')}
    <button
      type="button"
      class="drawer-tab" aria-haspopup="dialog"
      onclick={() => store.showPermissions()}
      in:fly={{ x: 80, duration: 260, easing: cubicOut }}
    >
      <span class="tab-badge">{store.unread}</span>
      <Icon name="shield" size={14} />
      <span class="tab-text">{t('permission.drawerTab')}</span>
      <Icon name="chevronLeft" size={13} />
    </button>
  {/if}

  {#if store.permissionsOpen}
    <dialog bind:this={panel} aria-label={t('permission.drawerTab')} onclose={() => store.permissionsOpen = false}
      class="drawer"
      in:fly={{ x: 380, duration: 300, easing: cubicOut }}
      out:fly={{ x: 380, duration: 220, easing: cubicOut }}
    >
      <header class="drawer-head">
        <span class="drawer-title">{store.permissionRequests.length
          ? t('permission.heading', [store.permissionRequests.length]) : t('permission.title')}</span>
        <div class="head-actions">
          {#if grantable.length}
            <button type="button" class="head-btn" onclick={() => store.skipAllPermissions()}>
              {t('permission.skipAll')}
            </button>
          {/if}
          <button
            type="button"
            class="head-icon"
            aria-label={t('permission.collapse')}
            onclick={() => panel?.close()}
          >
            <Icon name="chevronRight" size={15} />
          </button>
        </div>
      </header>

      <div class="drawer-scroll">
        {#if store.permissionError}<p class="ro-foot" role="alert">{store.permissionError}</p>{/if}
        <p class="ro-foot">{t('batch.unread', [store.unread])} · {t('batch.readonly')}</p>
        {#if store.permissionTarget}<p class="ro-foot">{store.permissionTarget}</p>{/if}
        {#if (!store.permissionRequests.length && store.unread && !store.onlySkippedUnread) || (store.permissionTarget && !grantable.some(req => req.path === store.permissionTarget))}
          <p class="ro-foot">{t('permission.systemFoot')}</p>
        {/if}
        {#if store.analysisStale}
          <p class="ro-foot" role="status">{t('home.scan.outdated')} · {store.scopePath}</p>
        {/if}
        {#if grantable.length}
          <p class="group-label">{t('permission.groupGrantable', [grantable.length])}</p>
          {#each grantable as req (req.id)}
            <div class="perm-card">
              <p class="perm-title">
                <span class="perm-tag">{t('permission.tccTag')}</span>
                <span class="perm-name">{req.name}</span>
              </p>
              <p class="perm-msg">{req.path}</p>
              <p class="perm-msg">{t('permission.message', [req.name])}</p>
              <div class="perm-actions">
                <button
                  type="button"
                  class="perm-btn primary"
                  onclick={() => store.grantPermission(req)}
                >
                  {t('permission.grant')}
                </button>
                <button
                  type="button"
                  class="perm-btn"
                  onclick={() => store.skipPermission(req)}
                >
                  {t('permission.skip')}
                </button>
              </div>
            </div>
          {/each}
        {/if}

        {#each store.skippedUnread as path}
          <p class="ro-foot" dir="auto">{t('permission.skip')} · {path}</p>
        {/each}
        {#if readonly.length}
          <p class="group-label">{t('permission.groupSystem', [readonly.length])}</p>
          {#each readonly as req (req.id)}
            <div class="ro-row" title={req.path}>
              <span class="ro-tag">{t('permission.adminTag')}</span>
              <span class="ro-name">{req.name}</span>
            </div>
          {/each}
          <p class="ro-foot">{t('permission.systemFoot')}</p>
        {/if}
        {#if store.scanPhase === 'completed' && store.scopePath && (store.partialScan || store.analysisStale)}
          {#if !store.analysisStale}
            <p class="ro-foot">{t('home.scan.scope', [store.scopePath])}</p>
          {/if}
          <button type="button" class="btn btn-ghost btn-sm mt-3 shrink-0"
            onclick={() => { panel?.close(); void store.rescan(); }}>{t('home.scan.rescan')}</button>
        {/if}
      </div>
    </dialog>
  {/if}

<style>
  .drawer-tab {
    position: fixed;
    top: 104px;
    right: 0;
    z-index: 60;
    display: inline-flex;
    align-items: center;
    gap: 7px;
    padding: 9px 12px 9px 10px;
    border-radius: 12px 0 0 12px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 60%, transparent);
    border-right: none;
    background: color-mix(in oklch, var(--color-surface) 94%, var(--color-shadow) 4%);
    color: var(--color-fg);
    box-shadow: -14px 22px 44px -26px var(--color-shadow);
    cursor: default;
    white-space: nowrap;
    transition: background 0.15s ease;
  }
  .drawer-tab:hover {
    background: color-mix(in oklch, var(--color-surface-3, var(--color-surface-2)) 80%, transparent);
  }
  .tab-badge {
    min-width: 18px;
    height: 18px;
    padding: 0 5px;
    border-radius: 9px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    background: var(--color-pri);
    color: var(--color-surface);
    font-size: 10.5px;
    font-weight: 700;
  }
  .tab-text {
    font-family: var(--font-mono);
    font-size: 11.5px;
    font-weight: 600;
    letter-spacing: 0.08em;
  }

  .drawer {
    position: fixed;
    margin: 0; left: auto; color: var(--color-fg); height: calc(100vh - 134px); overflow-wrap: anywhere;
    top: 104px;
    right: 14px;
    bottom: 30px;
    width: 326px;
    max-width: calc(100vw - 28px);
    z-index: 60;
    display: flex;
    flex-direction: column;
    border-radius: 16px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 55%, transparent);
    background: color-mix(in oklch, var(--color-surface) 96%, var(--color-shadow) 3%);
    box-shadow: 0 34px 80px -28px var(--color-shadow);
    overflow: hidden;
  }
  .drawer-head {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 13px 10px 12px 16px;
    border-bottom: 1px solid color-mix(in oklch, var(--color-border-strong) 36%, transparent);
  }
  .drawer-title {
    min-width: 0;
    flex: 0 1 auto;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.1em;
    color: var(--color-faint);
  }
  .head-actions {
    flex: none;
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .head-btn {
    height: 26px;
    padding: 0 10px;
    border-radius: 8px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 60%, transparent);
    background: transparent;
    color: var(--color-faint);
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.06em;
    white-space: nowrap;
    cursor: default;
    transition: background 0.15s ease, color 0.15s ease;
  }
  .head-btn:hover {
    background: color-mix(in oklch, var(--color-surface-3, var(--color-surface-2)) 70%, transparent);
    color: var(--color-fg);
  }
  .head-icon {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 26px;
    padding: 0;
    border: none;
    border-radius: 8px;
    background: transparent;
    color: var(--color-faint);
    cursor: default;
    transition: background 0.15s ease, color 0.15s ease;
  }
  .head-icon:hover {
    background: color-mix(in oklch, var(--color-surface-3, var(--color-surface-2)) 70%, transparent);
    color: var(--color-fg);
  }

  .drawer-scroll {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    padding: 12px 12px 14px;
    overflow-y: auto;
    overscroll-behavior: contain;
    scrollbar-width: thin;
    scrollbar-color:
      color-mix(in oklch, var(--color-border-strong) 80%, transparent)
      transparent;
  }
  .drawer-scroll::-webkit-scrollbar {
    width: 8px;
  }
  .drawer-scroll::-webkit-scrollbar-track {
    background: transparent;
  }
  .drawer-scroll::-webkit-scrollbar-thumb {
    border-radius: 8px;
    background: color-mix(in oklch, var(--color-border-strong) 70%, transparent);
  }

  .group-label {
    margin: 2px 2px 8px;
    font-family: var(--font-mono);
    font-size: 9.5px;
    font-weight: 600;
    letter-spacing: 0.12em;
    color: var(--color-faint);
  }

  .perm-card {
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 12px 14px;
    margin-bottom: 10px;
    border-radius: 14px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 55%, transparent);
    background: color-mix(in oklch, var(--color-surface) 92%, var(--color-shadow) 6%);
    box-shadow: 0 16px 36px -24px var(--color-shadow);
  }
  .perm-title {
    margin: 0;
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .perm-tag {
    flex: none;
    padding: 2px 8px;
    border-radius: 7px;
    font-size: 9.5px;
    letter-spacing: 0.12em;
    color: var(--color-violet);
    background: color-mix(in oklch, var(--color-violet) 14%, transparent);
  }
  .perm-name {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-family: var(--font-mono);
    font-size: 11.5px;
    font-weight: 600;
    color: var(--color-fg);
  }
  .perm-msg {
    margin: 0;
    font-size: 12px;
    line-height: 1.5;
    color: var(--color-faint);
  }
  .perm-actions {
    display: flex;
    gap: 8px;
    align-self: flex-end;
  }
  .perm-btn {
    padding: 7px 14px;
    border-radius: 10px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 60%, transparent);
    background: transparent;
    color: var(--color-fg);
    font-size: 12px;
    font-weight: 600;
    white-space: nowrap;
    cursor: default;
    transition: background 0.15s ease, border-color 0.15s ease;
  }
  .perm-btn:hover {
    background: color-mix(in oklch, var(--color-surface-3, var(--color-surface-2)) 70%, transparent);
  }
  .perm-btn.primary {
    border-color: transparent;
    background: var(--color-pri);
    color: var(--color-surface);
  }
  .perm-btn.primary:hover {
    background: color-mix(in oklch, var(--color-violet) 88%, #fff 6%);
  }

  /* Read-only system entries: compact one-line rows, no actions. */
  .ro-row {
    flex-shrink: 0;
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    padding: 7px 10px;
    margin-bottom: 6px;
    border-radius: 10px;
    border: 1px solid color-mix(in oklch, var(--color-amber, #c8852c) 26%, transparent);
    background: color-mix(in oklch, var(--color-amber, #c8852c) 5%, var(--color-surface));
  }
  .ro-tag {
    flex: none;
    padding: 2px 7px;
    border-radius: 6px;
    font-size: 9px;
    letter-spacing: 0.1em;
    color: var(--color-amber, #c8852c);
    background: color-mix(in oklch, var(--color-amber, #c8852c) 13%, transparent);
  }
  .ro-name {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 11.5px;
    color: var(--color-muted);
  }
  .ro-foot {
    margin: 4px 2px 2px;
    font-size: 10.5px;
    line-height: 1.5;
    color: var(--color-faint);
  }
</style>
