<script lang="ts">
  import ChangeNotice from './lib/components/ChangeNotice.svelte';
  import Toasts from './lib/components/Toasts.svelte';
  import HomeView from './views/HomeView.svelte';
  import { store } from './lib/store.svelte';
  import { initI18n, t } from './lib/i18n.svelte';
  import { fade } from 'svelte/transition';
  import type { Component } from 'svelte';
  import { startupMark } from './lib/startup';

  // Startup path: the home screen is the only view in the initial chunk. The
  // dashboard and the heavy sub page (smart/explorer/history/routines) load on
  // demand, so first paint never pays for their parse/compile cost.
  const loaders = {
    dashboard: () => import('./views/DashboardView.svelte'),
    sub: () => import('./views/SubPageView.svelte')
  } as const;

  let viewComponents = $state<Record<string, Component>>({});
  $effect(() => {
    const name = store.view;
    if (name === 'home' || viewComponents[name]) return;
    loaders[name]().then((module) => {
      viewComponents = { ...viewComponents, [name]: module.default };
      startupMark(`view:${name}-loaded`);
    });
  });

  let confirmation: HTMLDialogElement;
  $effect(() => {
    if (store.scanPrompt) confirmation.showModal();
    else confirmation.close();
  });

  // A fast scan can finish before the first render with permission requests.
  let PermissionDrawer = $state<Component | null>(null);
  $effect(() => {
    if ((store.restricted || store.permissionsOpen) && !PermissionDrawer) {
      import('./lib/components/PermissionDrawer.svelte').then((module) => {
        PermissionDrawer = module.default;
      });
    }
  });

  startupMark('webview:app-script');

  // The title bar is overlaid on the content (macOS). Expose the platform so
  // the top row can leave room for the traffic lights and act as a drag area.
  if (typeof document !== 'undefined') {
    document.documentElement.dataset.platform = navigator.userAgent.includes('Mac')
      ? 'macos'
      : 'other';
  }
  // i18n and store bootstrap are independent: run them concurrently instead
  // of serializing two IPC round trips. The default dictionary is already zh,
  // so the first frame is correct without waiting for `get_language`.
  initI18n().then(() => startupMark('webview:i18n-ready'));
  store.init().then(() => startupMark('webview:init-done'));
</script>

<div class="app-shell flex h-full flex-col">
  <main class="relative min-h-0 flex-1">
    {#if store.view === 'home'}
      <div class="absolute inset-0">
        <HomeView />
      </div>
    {:else if store.view === 'dashboard'}
      <div class="absolute inset-0" in:fade={{ duration: 280 }}>
        {#if viewComponents.dashboard}
          {@const DashboardView = viewComponents.dashboard}
          <DashboardView />
        {/if}
      </div>
    {:else}
      <div class="absolute inset-0" in:fade={{ duration: 280 }}>
        {#if viewComponents.sub}
          {@const SubPageView = viewComponents.sub}
          <SubPageView />
        {/if}
      </div>
    {/if}
  </main>
</div>

<dialog bind:this={confirmation} oncancel={() => store.scanPrompt = null}
  aria-labelledby="scan-question" class="m-auto max-w-md rounded-2xl p-6"
  style="background:var(--color-surface);color:var(--color-fg);overflow-wrap:anywhere">
  {#if store.scanPrompt}
    {@const prompt = store.scanPrompt}
    <p id="scan-question">{prompt.stop ? t('batch.switch', [prompt.old ?? '', prompt.root]) : t(store.selectedIds.size ? 'batch.reset' : 'disk.confirm', [prompt.root])}</p>
    <div class="mt-5 flex justify-end gap-3">
      <button class="btn btn-quiet" onclick={() => store.scanPrompt = null}>{t('common.cancel')}</button>
      <button class="btn btn-primary" onclick={() => store.confirmScan()}>{prompt.stop ? t('batch.restart') : t(prompt.old !== prompt.root ? 'home.ctaScan' : 'home.scan.rescan')}</button>
    </div>
  {/if}
</dialog>
<Toasts />
{#if store.analysisStale && store.scanPhase === 'completed' && !store.awaitingVerification}
  <ChangeNotice />
{/if}
{#if PermissionDrawer}
  {@const Drawer = PermissionDrawer}
  <Drawer />
{/if}
{#if store.browserMode}
  <div
    class="pointer-events-none fixed bottom-6 left-6 z-50 flex items-center gap-2 rounded-full px-3 py-1.5 text-xs font-medium"
    role="status"
    style="border: 1px solid color-mix(in oklch, var(--color-amber, #c8852c) 26%, transparent); background: var(--color-surface); color: var(--color-amber, #c8852c);"
  >
    <span class="h-1.5 w-1.5 rounded-full" style="background: var(--color-amber, #c8852c);"></span>
    {t('banner.browserMode')}
  </div>
{/if}
