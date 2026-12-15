<script lang="ts">
  import { tick } from 'svelte';
  import { store } from '../store.svelte';
  import { t, tr } from '../i18n.svelte';
  import { formatSize } from '../format';
  import { recyclable, type Review } from '../review';

  let dialog: HTMLDialogElement;
  let heading = $state<HTMLElement>();
  let trigger: HTMLElement;
  let plan = $state.raw<Review | null>(null);
  let permanent = $state(false);
  let result = $state(false);
  let invalid = $state(false);
  const receipt = $derived(result ? store.receipt : null);
  const outcomes = $derived(new Map(receipt?.results.map(row => [row.path, row])));
  const success = $derived(receipt?.results.filter(r => r.ok).length ?? 0);
  const skipped = $derived(receipt?.results.filter(r => r.cancelled).length ?? 0);
  const valid = $derived(!!plan && !invalid && store.matches(plan));

  export async function open(from: HTMLElement, showResult = false) {
    trigger = from;
    result = showResult;
    plan = showResult ? store.receipt?.review ?? null : store.review();
    if (!plan) return;
    permanent = showResult && store.receipt?.method === 'delete';
    invalid = false;
    await tick();
    dialog.showModal();
    heading?.focus();
  }

  $effect(() => {
    if (plan && !result && store.receipt?.review !== plan && !store.cleaning && !valid) {
      permanent = false;
      invalid = true;
    }
  });

  function remove(id: string) {
    store.toggleSelected(id);
    permanent = false;
    plan = store.review();
    if (!plan) dialog.close();
    else heading?.focus();
  }

  async function submit() {
    if (!plan || !valid) return;
    heading?.focus();
    await store.clean(plan, permanent);
    result = store.receipt?.review === plan;
    await tick();
    heading?.focus();
  }
</script>

<dialog bind:this={dialog} aria-labelledby="review-heading"
  oncancel={event => { if (store.cleaning) event.preventDefault(); }}
  onclose={() => {
    plan = null;
    if (trigger.matches(':disabled')) document.querySelector<HTMLElement>('[role=tab][aria-selected=true]')?.focus();
    else trigger.focus();
  }}>
  {#if plan}
    {@const count = plan.items.length}
    {@const method = (receipt ? receipt.method === 'delete' : permanent) ? t('settings.cleanupMethodDelete') : t('batch.trash')}
    <section>
      <h2 bind:this={heading} tabindex="-1" id="review-heading">
        {receipt ? t('batch.result') : store.cleaning ? t('batch.running', [count]) : t('batch.review', [count])}
      </h2>
      <p>{t('home.scan.scope', [plan.root])}</p>
      {#if receipt?.unknown}
        <p role="alert">{t('batch.unknown')} · {receipt.unknown}</p>
      {:else if receipt}
        <strong role="status">{t('batch.counts', [success, receipt.results.length - success - skipped, skipped])}</strong>
        <p>{method} · {t('batch.processed', [formatSize(receipt.bytes)])}</p>
      {:else}
        <strong class:danger={permanent}>{method} · ≈ {formatSize(plan.items.reduce((sum, f) => sum + f.size, 0))}</strong>
        {#if plan.merged}<p>{t('batch.merged', [plan.merged])}</p>{/if}
        {#if !valid && !store.cleaning}<p role="alert">{t('batch.invalid')}</p>{/if}
      {/if}
      <ul>
        {#each plan.items as item (item.path)}
          {@const outcome = outcomes.get(item.path)}
          <li>
            <div>
              <b>{item.source === 'user' ? t('batch.manual') : item.safety === 'review' ? t('sub.reviewBadge') : t('dash.comp.safe')}</b>
              · {formatSize(item.size)} {item.isDir ? '· ' + t('batch.recursive') : ''}
              <p dir="auto">{item.path}</p>
              {#if outcome}
                <strong>{outcome.ok ? '✓ ' + method : tr(outcome.error || (outcome.cancelled ? 'err.cleanupCancelled' : 'err.deleteNotConfirmed'))}</strong>
              {/if}
            </div>
            {#if !receipt && !store.cleaning}
              <button class="btn btn-quiet" disabled={!valid} aria-label={t('sub.remove') + ' ' + item.path}
                onclick={() => remove(item.id)}>{t('sub.remove')}</button>
            {/if}
          </li>
        {/each}
      </ul>
      {#if !receipt && plan.setting === 'delete'}
        <label class="danger"><input type="checkbox" disabled={!valid} bind:checked={permanent} /> {t('batch.authorize')}</label>
      {/if}
      {#if !receipt && !permanent && plan.items.some(item => !recyclable(item))}
        <p role="alert">{t('batch.noTrash')}</p>
      {/if}
      <footer>
        {#if store.cleaning}
          {#if !permanent}
            <button class="btn btn-quiet" disabled={store.cleanupCancelled} onclick={() => store.cancelCurrentCleanup()}>
              {store.cleanupCancelled ? t('batch.stopping') : t('batch.stop')}
            </button>
          {/if}
        {:else}
          <button class="btn btn-quiet" onclick={() => dialog.close()}>{receipt ? t('common.close') : t('common.cancel')}</button>
          {#if !receipt}
            <button class="btn execute" class:btn-danger={permanent} class:btn-primary={!permanent}
              disabled={!valid || (!permanent && plan.items.some(item => !recyclable(item)))}
              onclick={submit}>{method} · {count}</button>
          {/if}
        {/if}
      </footer>
    </section>
  {/if}
</dialog>

<style>
  dialog {
    margin: auto; width: min(620px, 90vw); border-radius: 16px;
    background: var(--color-surface); color: var(--color-fg); border: 1px solid var(--color-border);
    box-shadow: 0 20px 65px -20px var(--color-shadow);
  }
  dialog::backdrop { background: rgb(10 12 20 / 42%); }
  section { display: flex; flex-direction: column; padding: 24px; max-height: 86vh; gap: 10px; font-size: 13px; }
  h2 { font-size: 19px; font-weight: 650; }
  p { overflow-wrap: anywhere; color: var(--color-muted); user-select: text; }
  ul { overflow: auto; min-height: 64px; }
  li, footer { display: flex; gap: 12px; align-items: center; justify-content: space-between; }
  li { padding: 12px 0; border-top: 1px solid var(--color-border); }
  li div { min-width: 0; }
  footer { justify-content: flex-end; }
  .danger { color: var(--color-danger); }
  [role=alert] { color: var(--color-warn); }
</style>
