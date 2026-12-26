<script lang="ts">
  import { store } from '../store.svelte';
  import { onMount } from 'svelte';
  import { t } from '../i18n.svelte';
  import AppUninstallDialog from './AppUninstallDialog.svelte';
  import { runPmAction } from '../ipc';
  import type { AppFact, MaintenanceHint } from '../types';

  onMount(() => {
    void store.loadEnvironment();
  });

  let uninstallApp = $state<AppFact | null>(null);
  let runningHint = $state<string | null>(null);

  async function runHint(hint: MaintenanceHint) {
    const pmId = hint.subject.startsWith('pm:') ? hint.subject.slice(3) : '';
    if (!pmId) return;
    if (!confirm(t('env.runConfirm', [hint.action, pmId]))) return;
    runningHint = hint.id;
    try {
      const report = await runPmAction(pmId, hint.action);
      if (report.success) {
        store.toast(t('env.runOk', [hint.action]), 'success');
      } else {
        store.toast(
          t('env.runFail', [hint.action, report.stderr.trim() || String(report.exitCode ?? '')]),
          'error'
        );
      }
    } catch (cause) {
      store.toast(t('env.runFail', [hint.action, String(cause)]), 'error');
    } finally {
      runningHint = null;
    }
  }
</script>

<section class="panel">
  <div class="panel-head">
    <h2 class="section-title">{t('env.title')}</h2>
    {#if store.environment}
      <span class="chip">
        {t('env.counts', [
          store.environment.apps.length,
          store.environment.packageManagers.length,
          store.environment.projects.length
        ])}
      </span>
    {/if}
    <button
      class="btn btn-quiet btn-sm"
      onclick={() => store.loadEnvironment(true)}
      disabled={store.environmentLoading}
    >
      {store.environmentLoading ? t('env.loading') : t('env.refresh')}
    </button>
  </div>

  {#if store.environment}
    <div class="env-grid">
      <div class="env-col">
        <h3 class="env-head">{t('env.apps')}</h3>
        {#each store.environment.apps.slice(0, 6) as app (app.key)}
          <div class="env-row">
            <span class="env-name">{app.name}</span>
            <span class="num env-meta">{app.version ?? '—'}</span>
            <button
              class="btn btn-quiet env-action"
              type="button"
              onclick={() => (uninstallApp = app)}
            >
              {t('env.manage')}
            </button>
          </div>
        {:else}
          <p class="empty">{t('env.empty')}</p>
        {/each}
      </div>
      <div class="env-col">
        <h3 class="env-head">{t('env.packageManagers')}</h3>
        {#each store.environment.packageManagers as pm (pm.id)}
          <div class="env-row">
            <span class="env-name">{pm.id}</span>
            <span class="num env-meta">{pm.version ?? '—'}</span>
          </div>
        {:else}
          <p class="empty">{t('env.empty')}</p>
        {/each}
      </div>
      <div class="env-col">
        <h3 class="env-head">{t('env.hints')}</h3>
        {#each store.environment.hints.slice(0, 6) as hint (hint.id)}
          <div class="env-row">
            <span class="env-name">
              {hint.subject} · {hint.action}
              {#if hint.source === 'model'}<span class="chip env-ai">{t('env.modelHint')}</span>{/if}
            </span>
            <span class="chip">{t(`env.status.${hint.status}`)}</span>
            {#if hint.subject.startsWith('pm:')}
              <button
                class="btn btn-quiet env-action"
                type="button"
                disabled={runningHint === hint.id}
                onclick={() => runHint(hint)}
              >
                {t('env.run')}
              </button>
            {/if}
          </div>
        {:else}
          <p class="empty">{t('env.empty')}</p>
        {/each}
      </div>
    </div>
  {:else}
    <p class="empty">{store.environmentLoading ? t('env.loading') : t('env.empty')}</p>
  {/if}
</section>

{#if uninstallApp}
  <AppUninstallDialog
    appKey={uninstallApp.key}
    appName={uninstallApp.name}
    onClose={() => (uninstallApp = null)}
  />
{/if}

<style>
  .panel {
    padding: 19px 21px 21px;
    border-radius: var(--radius-card);
    border: 1px solid var(--color-border);
    background: linear-gradient(
      180deg,
      color-mix(in oklch, var(--color-surface) 100%, var(--color-sheen) 1%),
      var(--color-surface)
    );
    box-shadow: 0 18px 40px -28px var(--color-shadow);
  }
  .panel-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 16px;
  }
  .empty {
    margin: 8px 0;
    font-size: 12px;
    color: var(--color-faint);
  }
  .env-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 22px;
    margin-top: 14px;
  }
  .env-col {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  .env-row {
    min-height: 44px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    min-width: 0;
    padding: 6px 0;
    border-bottom: 1px solid color-mix(in oklch, var(--color-border) 55%, transparent);
    font-size: 12.5px;
  }
  .env-name,
  .env-meta {
    min-width: 0;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .env-name {
    flex: 1;
  }
  .env-meta {
    flex: none;
    color: var(--color-faint);
    max-width: 46%;
    text-align: right;
  }
  .env-head {
    margin: 0 0 8px;
    font-size: 11px;
    font-weight: 650;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--color-faint);
  }
  .env-action {
    flex: none;
    padding: 2px 8px;
    font-size: 11px;
  }
  .env-ai {
    margin-left: 6px;
    font-size: 10px;
    color: var(--color-accent);
  }

  @media (max-width: 980px) { .env-grid { grid-template-columns: 1fr; } }
</style>
