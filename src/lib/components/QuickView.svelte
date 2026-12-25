<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { store } from '../store.svelte';
  import { t } from '../i18n.svelte';
  import { formatSize } from '../format';
  import { pickDirectory } from '../dialog';
  import {
    beginQuickView, closeQuickView, measureFolder, quickLocations, type Measurement
  } from '../ipc';
  import Icon from './Icon.svelte';

  let { picker }: { picker: boolean } = $props();
  type Row = {
    root: string;
    selected: boolean;
    status: 'unknown' | 'reading' | 'measured' | 'denied' | 'failed' | 'partial' | 'waiting' | 'stopped';
    result?: Measurement;
  };
  let dialog: HTMLDialogElement;
  let rows = $state<Row[]>([]);
  let phase = $state<'edit' | 'running' | 'done'>('edit');
  let error = $state(false);
  let choosing = $state(false);
  let epoch = $state(0);
  let generation = 0;
  let revision = 0;
  const selected = $derived(rows.filter(row => row.selected));
  const processed = $derived(selected.filter(row => !['unknown', 'reading', 'stopped'].includes(row.status)).length);
  const volumes = $derived.by(() => {
    const key = (path: string) => (/^[a-z]:[\\/]/i.test(path) ? path.replaceAll('\\', '/').toLowerCase() : path)
      .replace(/\/+$/, '');
    const mounted = [...store.volumes].sort((a,b) => b.mountPoint.length - a.mountPoint.length);
    const targets = new Set(selected.map(({root}) => mounted.find(v =>
      key(root) === key(v.mountPoint) || key(root).startsWith(key(v.mountPoint) + '/'))));
    return mounted.filter(v => targets.has(v));
  });

  async function activate(ticket: number) {
    try {
      const token = await beginQuickView(store.formalEpoch);
      if (ticket !== generation) { await closeQuickView(token); return; }
      epoch = token;
    } catch {
      if (ticket === generation) error = true;
    }
  }

  onMount(() => {
    const opener = document.activeElement;
    window.addEventListener('pagehide', leave);
    dialog.showModal();
    const ticket = ++generation;
    void activate(ticket);
    void quickLocations().then(paths => {
      if (ticket !== generation) return;
      for (const root of paths) if (!rows.some(r => r.root === root)) {
        rows.push({ root, selected: false, status: 'unknown' });
      }
    }).catch(() => { if (ticket === generation) error = true; });
    if (picker) void pick(true);
    return () => {
      ++generation;
      window.removeEventListener('pagehide', leave);
      dialog.close();
      if (opener instanceof HTMLElement && document.activeElement === document.body) opener.focus();
      if (epoch) void closeQuickView(epoch).catch(() => store.toastError(t('home.scan.failed')));
      store.quickView = null;
    };
  });

  function leave() { dialog.close(); store.quickView = null; }

  async function pick(direct = false) {
    const ticket = generation;
    choosing = true;
    try {
      const root = await pickDirectory();
      if (ticket !== generation) return;
      if (!root) { if (direct) leave(); return; }
      const existing = rows.find(row => row.root === root);
      if (existing) existing.selected = true;
      else rows.unshift({ root, selected: true, status: 'unknown' });
      await tick();
      dialog.querySelector<HTMLInputElement>('input:checked')?.focus();
    } catch {
      if (ticket === generation) error = true;
    } finally { choosing = false; }
  }

  function edit() {
    ++generation;
    rows = rows.map(({root, selected}) => ({root, selected, status: 'unknown'}));
    phase = 'edit';
    error = false;
    if (!epoch) void activate(generation);
    void tick().then(() => dialog.querySelector('input')?.focus());
  }

  function stop() {
    const ticket = ++generation;
    const previous = epoch;
    epoch = 0;
    for (const row of selected) if (row.status === 'reading') row.status = 'stopped';
    phase = 'done';
    void closeQuickView(previous).catch(() => { if (ticket === generation) error = true; });
    void activate(ticket);
    focusEdit();
  }

  function focusEdit() {
    void tick().then(() => dialog.querySelector<HTMLButtonElement>('.edit')?.focus());
  }

  async function run() {
    if (!epoch || phase !== 'edit' || !selected.length || choosing) return;
    const ticket = generation;
    phase = 'running';
    error = false;
    void tick().then(() => dialog.querySelector<HTMLButtonElement>('.stop')?.focus());
    for (const row of selected) {
      const request = ++revision;
      row.status = 'reading';
      try {
        const result = await measureFolder(epoch, request, row.root);
        if (ticket !== generation) return;
        if (result.purpose !== 'preview' || result.epoch !== epoch || result.revision !== request || result.root !== row.root) throw 'failed';
        row.result = result;
        row.status = result.awaiting ? 'waiting' : result.denied ? 'denied'
          : result.skipped || result.bytes == null || result.files == null || result.matches == null
            ? 'partial' : 'measured';
      } catch (reason) {
        if (ticket !== generation) return;
        row.status = reason === 'denied' ? 'denied' : reason === 'stopped' ? 'stopped' : 'failed';
        if (reason === 'stopped') break;
      }
    }
    phase = 'done';
    focusEdit();
  }
</script>

<dialog bind:this={dialog} class="quick-view" aria-labelledby="quick-title" aria-describedby="quick-note"
  oncancel={leave}>
  <header>
    <h2 id="quick-title"><Icon name="bolt" size={21} />{t('quick.title')}</h2>
    <button class="btn btn-quiet close" onclick={leave} aria-label={t('common.close')}><Icon name="x" size={19} /></button>
  </header>
  <div class="notice" id="quick-note">
    <strong><Icon name="shield" />{t('quick.readonly')}</strong>
    <p>{t('quick.scope')}</p>
  </div>
  <div class="toolbar">
    <span role="status" aria-atomic="true">
      {error ? t('home.scan.failed') : phase === 'edit' ? t('quick.select') : t('quick.progress', [processed, selected.length])}
    </span>
    {#if phase === 'edit'}
      <button class="btn btn-ghost add" onclick={() => pick()} disabled={choosing}><Icon name="folder" />{t('quick.pick')}</button>
    {/if}
  </div>
  <!-- Results can overflow even without an interactive child. Keep the scroll region keyboard reachable. -->
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <section class="locations" aria-label={t('quick.title')} tabindex={phase === 'edit' ? -1 : 0}>
    {#each rows as row (row.root)}
      <div class="entry" data-status={row.status}>
        <label>
          {#if phase === 'edit'}
            <input type="checkbox" bind:checked={row.selected} disabled={choosing} />
          {:else}
            <Icon name="folder" />
          {/if}
          <bdi>{row.root}</bdi>
        </label>
        <span class="state" class:attention={['denied','waiting','failed','partial'].includes(row.status)}>
          {t('quick.' + row.status)}
        </span>
        <strong class="size">{row.status === 'measured' && row.result?.bytes != null ? formatSize(row.result.bytes) : '—'}</strong>
        {#if row.result && row.status === 'measured'}
          <small>
            {new Date(row.result.measuredAt).toLocaleTimeString(document.documentElement.lang)} · {t('home.scan.files', [row.result.files!.toLocaleString()])}
            · {t('quick.patterns', [row.result.matches!])}
          </small>
        {:else if row.status === 'denied' || row.status === 'waiting'}
          <small>{t('quick.retry')}</small>
        {/if}
      </div>
    {/each}
    <div class="entry other"><span>{t('quick.other')}</span><span>{t('quick.unknown')}</span><strong>—</strong></div>
  </section>
  <footer>
    <button class="btn btn-quiet cancel" onclick={leave}>{t('common.cancel')}</button>
    {#if phase === 'edit'}
      {#if error && !epoch}
        <button class="btn btn-primary edit" onclick={edit}>{t('quick.edit')}</button>
      {:else}
        <button class="btn btn-primary measure" disabled={!epoch || choosing || !selected.length} onclick={run}>
          {t('quick.start', [selected.length])}
        </button>
      {/if}
    {:else if phase === 'running'}
      <button class="btn btn-ghost stop" onclick={stop}>{t('home.stopScan')}</button>
    {:else}
      <button class="btn btn-ghost edit" onclick={edit}>{t('quick.edit')}</button>
      {#each volumes as volume (volume.id)}
        <button class="btn btn-primary full" title={volume.mountPoint}
          onclick={() => { leave(); void store.selectDisk(volume.id); }}>
          {t('quick.review', [volume.mountPoint])}
        </button>
      {/each}
    {/if}
  </footer>
</dialog>

<style>
  dialog {
    margin: auto;
    width: min(740px, 92vw);
    max-height: 88vh;
    border: 1px solid var(--color-border);
    border-radius: var(--radius-card);
    background: var(--color-surface);
    color: var(--color-fg);
    box-shadow: 0 22px 80px #0003;
    padding: 22px 26px;
    font-size: 14px;
  }
  dialog[open] { display: flex; flex-direction: column; }
  dialog::backdrop { background: #0d132861; backdrop-filter: blur(8px); }
  header, h2, .notice strong, .toolbar, label, footer { display: flex; align-items: center; gap: 9px; }
  header, .toolbar { justify-content: space-between; }
  h2 { font-size: 20px; font-weight: 650; }
  h2 :global(svg), .notice strong { color: var(--color-pri); }
  .notice { background: var(--color-tint); border-radius: 12px; padding: 13px 16px; margin-top: 14px; }
  .notice p { margin-top: 4px; }
  .toolbar { min-height: 58px; font-size: 13px; font-weight: 550; }
  .locations { overflow-y: auto; min-height: 80px; }
  .locations:focus-visible { outline: 2px solid var(--color-pri); outline-offset: 2px; }
  .entry { display: grid; grid-template-columns: minmax(0,1fr) minmax(95px,auto) 110px; gap: 4px 14px;
    padding: 12px 6px; border-top: 1px solid var(--color-border); font-variant-numeric: tabular-nums; }
  label, bdi, .full { min-width: 0; overflow-wrap: anywhere; }
  label :global(svg), input { flex: none; }
  input { accent-color: var(--color-pri); width: 16px; height: 16px; }
  input:focus-visible { outline: 2px solid var(--color-pri); outline-offset: 2px; }
  .entry strong { text-align: right; }
  small { grid-column: 1/-1; padding-left: 25px; }
  small, .other, .state { color: var(--color-muted); font-size: 13px; }
  .attention { color: var(--color-warn); }
  footer { padding-top: 16px; border-top: 1px solid var(--color-border); justify-content: flex-end; flex-wrap: wrap; }
  .cancel { margin-right: auto; }
  .full { white-space: normal; height: auto; min-height: 32px; padding-block: 6px; }
  button:disabled { opacity: .5; }
</style>
