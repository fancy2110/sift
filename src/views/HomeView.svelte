<script lang="ts">
  import { store } from '../lib/store.svelte';
  import { formatSize, formatSizeParts } from '../lib/format';
  import Icon from '../lib/components/Icon.svelte';
  import { onMount } from 'svelte';
  import { fade, fly, scale } from 'svelte/transition';
  import type { Component } from 'svelte';
  import { cubicOut } from 'svelte/easing';
  import { t } from '../lib/i18n.svelte';
  import { firstBoot } from '../lib/startup';

  // Cold-start perceived speed: the staggered intro (last card animates in at
  // 620 ms + 520 ms) delays the fully visible home screen by over a second.
  // On the first mount of the process every intro plays instantly; later
  // navigations into Home keep the designed motion.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const intro = (params: any): any =>
    firstBoot.value ? { duration: 0, delay: 0 } : params;

  // The settings sheet is a secondary surface. Load its component only when
  // first opened so it stays out of the startup chunk.
  let SettingsDialog = $state<Component | null>(null);
  $effect(() => {
    if (store.settingsOpen && !SettingsDialog) {
      import('../lib/components/SettingsDialog.svelte').then((module) => {
        SettingsDialog = module.default;
      });
    }
  });

  // Measure the whole text stack so the dashed ring wraps everything (eyebrow,
  // number, state, button) with generous padding — adapting to the real content.
  let stackEl = $state<HTMLElement>();
  let centerEl = $state<HTMLElement>();
  let stackW = $state(280);
  let stackH = $state(260);
  let centerW = $state(900);
  let centerH = $state(560);
  $effect(() => {
    const stack = stackEl;
    const center = centerEl;
    if (!stack || !center) return;
    const measure = () => {
      stackW = stack.offsetWidth;
      stackH = stack.offsetHeight;
      centerW = center.clientWidth;
      centerH = center.clientHeight;
    };
    const ro = new ResizeObserver(measure);
    ro.observe(stack);
    ro.observe(center);
    measure();
    return () => ro.disconnect();
  });

  // Ring fills the largest square the stage allows (width AND height bounded),
  // so it is never clipped. The text stack is then scaled to fit inside the
  // dashed ring's inner diameter (r=80 → 80% of stage) with breathing padding,
  // which structurally guarantees the label never covers the ring.
  // The ring stage is built at the "natural" size: stack's largest dimension
  // plus equal padding on every side. Rings and stack live in the SAME box and
  // scale together as one composition, so the ring always wraps the text.
  // Only when the natural box exceeds the available stage do we shrink the
  // whole thing (no floor) — the wrap relationship is preserved exactly.
  // The ring stage is sized so the stack's largest dimension fills at most 74%
  // of the box — the dashed ring sits at 80%, so the text always lands inside
  // it with a proportional margin at any content size. Rings and stack live in
  // the SAME box and scale together as one composition; when the natural box
  // exceeds the available stage, the whole thing shrinks (no floor), preserving
  // the wrap relationship exactly.
  let desiredW = $derived(Math.max(stackW, stackH) / 0.66);
  let fitScale = $derived(
    Math.min(1, (Math.min(centerW, centerH) - 8) / desiredW)
  );

  let scope: HTMLDialogElement;
  const primary = $derived(
    store.volumes.find((volume) => !volume.isRemovable) ?? store.volumes[0] ?? null
  );
  const idle = $derived(store.scanPhase === 'idle');
  const status = $derived(t('home.scan.' + store.scanStatus));
  const ready = $derived(store.analysisPhase === 'ready' && !store.analysisStale);
  const target = $derived(store.scopePath ?? primary?.mountPoint);
  const measured = $derived(idle || store.scanning || store.hasProgress);
  const previous = $derived(store.scanPhase === 'completed' ? null : store.previousScan);

  const suggestions = $derived(ready && store.hasFindings);
  const browseFirst = $derived(!store.analysisStale && !store.partialScan && store.scanPhase === 'completed' &&
    (store.analysisPhase === 'analyzing' || (ready && !store.hasFindings)));

  async function handleCta() {
    if (store.scanning) await store.cancelCurrentScan();
    else if (!target) await store.refreshVolumes();
    else if (suggestions) store.goSub('smart');
    else if (store.restricted && store.scanPhase === 'completed') store.showPermissions();
    else if (browseFirst) browse();
    else if (store.scopePath) await store.rescan();
    else if (primary) await store.selectDisk(primary.id);
  }

  function browse() {
    if (target) void store.openExplorer(target);
    store.goSub('explorer');
  }

  // r = 92 → circumference of the progress ring.
  const RING_C = 2 * Math.PI * 92;
  // While scanning, clamp to 99 so the ring and number can never read 100%
  // before the backend's Finished event.
  const shownPercent = $derived(
    store.scanning ? Math.min(99, Math.max(0, store.progress.percent)) : 100
  );
  let arcLen = $derived((RING_C * shownPercent) / 100);

  // Elapsed-time counter inside the ring: starts with the scan and ticks until
  // it ends (including while parked on a permission request).
  let scanNow = $state(0);
  $effect(() => {
    if (!store.scanning) return;
    scanNow = performance.now();
    const timer = setInterval(() => (scanNow = performance.now()), 250);
    return () => clearInterval(timer);
  });
  let elapsedLabel = $derived.by(() => {
    const secs = Math.max(0, Math.floor((scanNow - store.scanStartedAt) / 1000));
    const mins = Math.floor(secs / 60);
    const rest = (secs % 60).toString().padStart(2, '0');
    return `${mins}:${rest}`;
  });

  const freeRatio = $derived(
    primary && primary.totalBytes > 0 ? primary.availableBytes / primary.totalBytes : 0
  );
  const rootUsed = $derived(
    primary ? primary.totalBytes - primary.availableBytes : 0
  );
  const live = $derived(store.scanPhase === 'completed' ? store.liveScope : null);
  const heroBytes = $derived(idle && primary
    ? (store.dirSize(primary.mountPoint) ?? rootUsed)
    : live?.bytes ?? store.progress.bytes);
  const health = $derived(
    freeRatio >= 0.2 ? 'good' : freeRatio >= 0.08 ? 'warn' : 'critical'
  );

  onMount(() => {
    firstBoot.value = false;
    // Storage resources change while the app is open; refresh at launch and
    // once a minute so the ratio is never a stale snapshot.
    void store.refreshVolumes();
    const timer = setInterval(() => void store.refreshVolumes(), 60_000);
    return () => clearInterval(timer);
  });
</script>

<div class="hub">
  <!-- corner meta -->
  <div
    class="hub-meta hub-meta-l"
    data-tauri-drag-region
    in:fly={intro({ y: -8, duration: 420, delay: 60 })}
  >
    <span class="hub-mark"><Icon name="spark" size={13} /></span>
    {t('home.siftAi')}
  </div>
  <div
    class="hub-meta hub-meta-r"
    data-tauri-drag-region
    in:fly={intro({ y: -8, duration: 420, delay: 60 })}
  >
    {#if store.scanning}<span class="engine-dot"></span>{t('home.scan.scanning')}{/if}
    <button
      type="button"
      class="hub-settings-btn"
      aria-label={t('home.settings')}
      title={t('home.settings')}
      onclick={() => store.openSettings()}
    >
      <Icon name="settings" size={14} />
    </button>
  </div>

  <button class="hub-scope" title={target} onclick={() => scope.showModal()}>{t('home.scan.scope', [target ?? '—'])}</button>
  <dialog bind:this={scope} class="m-auto max-w-md rounded-2xl p-6" style="background:var(--color-surface);color:var(--color-fg);overflow-wrap:anywhere">
    <p>{t('home.scan.scope', [target ?? '—'])}</p>
    <button class="btn btn-quiet" onclick={() => scope.close()}>{t('common.close')}</button>
  </dialog>
  <!-- center stage -->
  <div class="hub-center" bind:this={centerEl}>
   <div
     class="hub-comp"
     style:width={`${desiredW}px`}
     style:height={`${desiredW}px`}
     style:transform={`scale(${fitScale})`}
   >
    <div
      class="ring-stage"
      class:scanning={store.scanning}
      in:fade={intro({ duration: 640, delay: 120 })}
      aria-hidden="true"
    >
      {#if store.scanning}
        <svg
          class="prog-ring"
          viewBox="0 0 200 200"
        >
          <circle class="prog-track" cx="100" cy="100" r="92" />
          <circle
            class="prog-arc"
            cx="100"
            cy="100"
            r="92"
            stroke-dasharray={`${arcLen} ${RING_C}`}
            transform="rotate(-90 100 100)"
          />
        </svg>
      {:else}
        <svg class="ring-svg ring-track" viewBox="0 0 200 200">
          <circle cx="100" cy="100" r="92" />
        </svg>
        <svg class="ring-svg ring-arc" viewBox="0 0 200 200">
          <defs>
            <linearGradient id="ringGrad" x1="0" y1="0" x2="1" y2="1">
              <stop offset="0%" stop-color="var(--color-violet)" stop-opacity="0.15" />
              <stop offset="45%" stop-color="var(--color-violet)" stop-opacity="0.9" />
              <stop offset="100%" stop-color="var(--color-accent-hi)" stop-opacity="0.55" />
            </linearGradient>
          </defs>
          <circle
            cx="100"
            cy="100"
            r="92"
            fill="none"
            stroke="url(#ringGrad)"
            stroke-width="2.4"
            stroke-linecap="round"
            stroke-dasharray="432 146"
            transform="rotate(-90 100 100)"
          />
        </svg>
        <svg class="ring-svg ring-dash" viewBox="0 0 200 200">
          <circle
            cx="100"
            cy="100"
            r="80"
            fill="none"
            stroke="var(--color-faint)"
            stroke-width="1"
            stroke-dasharray="2 7"
          />
        </svg>
      {/if}
      <span class="ring-glow"></span>
    </div>

    <div
      class="hub-stack"
      bind:this={stackEl}
    >
      <p class="hub-eyebrow" role="status"
        class:problem={store.scanPhase === 'failed' || store.scanStatus === 'error'}
        class:warning={store.scanStatus === 'partial' || store.scanPhase === 'stopped'}>
        {status}
      </p>
      {#if store.scanning}
        <h1 class="hub-total num">{Math.round(shownPercent)}<span class="hub-pct">%</span></h1>
      {:else if measured && target}
        {@const main = formatSizeParts(heroBytes)}
        <h1 class="hub-total num">{#if (live?.bytes != null && !live.exact) || store.restricted}<span class="hub-unit">≥ </span>{/if}{main.value}<span class="hub-unit">{main.unit}</span></h1>
        <p class="hub-detail">{idle ? t('batch.volumeUsed') : live?.bytes != null ? t('home.scan.currentSpace') : store.analysisStale ? t('home.scan.previous') : t('home.scan.space')}</p>
      {/if}
      <div class="hub-actions">
        <button class="hub-cta" class:hub-cta-stop={store.scanning}
          type="button" onclick={handleCta}
          disabled={store.scanPhase === 'cancelling'}
          in:scale={intro({ duration: 480, delay: 380, easing: cubicOut })}>
          {#if store.scanning}
            <Icon name="x" size={15} stroke={2.4} />
            {store.scanPhase === 'cancelling' ? status : t('home.stopScan')}
          {:else}
            {!target ? t('env.refresh') : idle ? t('home.ctaScan') : suggestions ? t('batch.view', [store.smartItems.length])
              : store.restricted && store.scanPhase === 'completed' ? t('permission.drawerTab')
              : browseFirst ? t('home.browse') : t('home.scan.rescan')}
          {/if}
        </button>
        {#if suggestions || (browseFirst && ready)}
          <button class="hub-cta secondary" type="button" onclick={() => store.rescan()}>{t('home.scan.rescan')}</button>
        {:else if !idle && !store.scanning && !browseFirst}
          <button class="hub-cta secondary" type="button" onclick={browse}>{t('home.browse')}</button>
        {/if}
      </div>
    </div>
   </div>
  </div>

  {#if !idle && measured}
    <div class="hub-stats">
      {#if live || store.analysisStale}<span>{t('home.scan.previous')}</span>{/if}
      <span>{t('home.scan.files', [store.progress.files.toLocaleString()])}</span>
      <span>{t('home.scan.dirs', [store.progress.dirs.toLocaleString()])}</span>
    </div>
  {/if}
  {#if store.scanning}
    <p class="hub-detail">{t('home.scan.space')} {formatSize(store.progress.bytes)} · {elapsedLabel}</p>
  {/if}
  {#if store.scanError}<p class="hub-previous" title={store.scanError}>{store.scanError}</p>{/if}
  {#if store.partialScan && store.scanPhase === 'completed'}
    <p class="hub-detail">
      {store.stale ? t('explorer.unverified') : t('batch.unread', [store.unread])} · {t('home.scan.' + store.analysisStatus)} · {t('batch.readonly')}
      {#if store.restricted}
        <button type="button" class="hub-permissions" aria-haspopup="dialog"
          onclick={() => store.showPermissions()}>{t('permission.drawerTab')}</button>
      {/if}
    </p>
  {/if}
  {#if previous}
    <p class="hub-previous" title={previous.root}>
      {t('home.scan.previous')} · {t('home.scan.files', [previous.files.toLocaleString()])}
      · {formatSize(previous.bytes)}
      {#if previous.partial} · {t('home.scan.partial')}{/if}
      · {previous.root}
    </p>
  {/if}
  <!-- entry cards -->
  <div class="hub-cards">
    <button class="hub-card" onclick={() => store.go('dashboard')} in:fly={intro({ y: 26, duration: 520, delay: 420, easing: cubicOut })}>
      <span class="card-glyph glyph-blue"><Icon name="gauge" size={19} /></span>
      <span class="card-title">
        {t('home.card.dashboard')}{#if primary} · {primary.name}{/if}
      </span>
      {#if primary}
        <span class="card-big num">{Math.round(freeRatio * 100)}%</span>
        <span class="card-sub">
          {t('home.healthFree', [formatSize(primary.availableBytes)])} ·
          {t('home.healthUsed', [formatSize(primary.totalBytes - primary.availableBytes)])}
        </span>
        <span class="card-bar" aria-hidden="true">
          <span
            class="card-bar-fill"
            class:card-bar-warn={health === 'warn'}
            class:card-bar-critical={health === 'critical'}
            style:width={`${(1 - freeRatio) * 100}%`}
          ></span>
        </span>
      {:else}
        <span class="card-big num">{store.analysisStale ? t('env.status.stale') : formatSize(store.totalReclaimable)}</span>
        <span class="card-sub">{t('home.card.dashboardSub')}</span>
      {/if}
    </button>

    <button class="hub-card" onclick={() => store.goSub('smart')} in:fly={intro({ y: 26, duration: 520, delay: 480, easing: cubicOut })}>
      <span class="card-glyph glyph-violet"><Icon name="brain" size={19} /></span>
      <span class="card-title">{t('home.card.smart')}</span>
      <span class="card-big num">{ready && (!store.partialScan || store.hasFindings) ? formatSize(store.totalReclaimable) : '—'}</span>
      <span class="card-sub">{ready && store.hasFindings
        ? (store.partialScan ? t('home.scan.partial') + ' · ' : '') + t('home.scan.count', [store.smartItems.length])
        : store.scanStatus === 'partial' && !ready
          ? t('home.scan.' + (store.analysisStale ? 'outdated' : store.analysisPhase))
          : status}</span>
    </button>

    <button class="hub-card" onclick={browse} in:fly={intro({ y: 26, duration: 520, delay: 540, easing: cubicOut })}>
      <span class="card-glyph glyph-blue"><Icon name="layers" size={19} /></span>
      <span class="card-title">{t('home.card.explorer')}</span>
      <span class="card-big">{t('home.browse')}</span>
      <span class="card-sub">{t('home.card.explorerSub')}</span>
    </button>

    <button class="hub-card" onclick={() => store.goSub('history')} in:fly={intro({ y: 26, duration: 520, delay: 620, easing: cubicOut })}>
      <span class="card-glyph glyph-emerald"><Icon name="clock" size={19} /></span>
      <span class="card-title">{t('home.card.history')}</span>
      <span class="card-big num">{formatSize(store.allTimeReclaimed)}</span>
      <span class="card-sub">{t('home.card.historySub')}</span>
    </button>
  </div>

  {#if SettingsDialog}
    {@const SettingsSheet = SettingsDialog}
    <SettingsSheet />
  {/if}
</div>

<style>
  .card-bar {
    display: block;
    width: 100%;
    height: 4px;
    margin-top: 6px;
    border-radius: 999px;
    background: color-mix(in oklch, var(--color-surface-3) 80%, transparent);
    overflow: hidden;
  }
  .card-bar-fill {
    display: block;
    height: 100%;
    border-radius: inherit;
    background: var(--color-ok);
    transition: width 0.4s ease;
  }
  .card-bar-warn {
    background: var(--color-warn);
  }
  .card-bar-critical {
    background: var(--color-danger);
  }
  .hub {
    position: relative;
    height: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 60px 56px 26px;
    overflow: hidden;
  }

  .hub-meta {
    position: absolute;
    top: calc(22px + var(--titlebar-inset-y, 0px));
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font-size: 11.5px;
    font-weight: 600;
    letter-spacing: 0.14em;
    color: var(--color-faint);
    font-family: var(--font-mono);
  }
  .hub-meta-l {
    left: 44px;
    letter-spacing: 0.06em;
  }
  .hub-meta-r {
    right: 44px;
  }
  .hub-mark {
    display: inline-flex;
    color: var(--color-violet);
  }
  .engine-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--color-ok);
    box-shadow: 0 0 8px var(--color-ok);
  }
  .hub-settings-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 26px;
    margin-left: 2px;
    padding: 0;
    border: none;
    border-radius: 8px;
    background: transparent;
    color: var(--color-faint);
    cursor: default;
    transition: background 0.15s ease, color 0.15s ease;
  }
  .hub-settings-btn:hover {
    background: color-mix(in oklch, var(--color-surface-3, var(--color-surface-2)) 70%, transparent);
    color: var(--color-fg);
  }
  .hub-settings-btn:focus-visible {
    outline: 2px solid color-mix(in oklch, var(--color-accent) 70%, transparent);
    outline-offset: 2px;
  }

  .hub-center {
    position: relative;
    /* Permission requests render in a floating drawer (PermissionDrawer),
       so the stage always owns the full center column. */
    flex: 1 1 0;
    min-height: 0;
    width: 100%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
  }

  .hub-comp {
    position: relative;
    flex-shrink: 0;
    transform-origin: 50% 50%;
    transition: transform 0.24s cubic-bezier(0.22, 1, 0.36, 1);
  }
  .ring-stage {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }
  .ring-svg {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    overflow: visible;
  }
  .ring-track circle {
    fill: none;
    stroke: none;
    stroke-width: 0;
  }
  .ring-arc {
    transform-origin: 50% 50%;
    animation: ring-spin 120s linear infinite;
  }
  .ring-dash {
    transform-origin: 50% 50%;
    animation: ring-spin-rev 64s linear infinite;
    opacity: 0.55;
  }
  .ring-glow {
    position: absolute;
    inset: 16%;
    border-radius: 50%;
    background: radial-gradient(
      circle,
      color-mix(in oklch, var(--color-violet) 9%, transparent),
      transparent 70%
    );
    filter: blur(10px);
  }

  .prog-ring {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    overflow: visible;
  }
  .prog-track {
    fill: none;
    stroke: color-mix(in oklch, var(--color-border-strong) 34%, transparent);
    stroke-width: 3;
  }
  .prog-arc {
    fill: none;
    stroke: var(--color-violet);
    stroke-width: 3;
    stroke-linecap: round;
    filter: drop-shadow(0 0 7px color-mix(in oklch, var(--color-violet) 70%, transparent));
  }
  .ring-stage.scanning .ring-glow {
    inset: 8%;
    background: radial-gradient(
      circle,
      color-mix(in oklch, var(--color-violet) 18%, transparent),
      transparent 70%
    );
  }
  .hub-pct {
    font-size: 0.42em;
    font-weight: 600;
    margin-left: 4px;
    color: var(--color-faint);
  }
  .hub-unit {
    font-size: 0.5em;
    font-weight: 600;
    color: var(--color-faint);
  }
  @keyframes ring-spin {
    to {
      transform: rotate(360deg);
    }
  }
  @keyframes ring-spin-rev {
    to {
      transform: rotate(-360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .ring-arc,
    .ring-dash {
      animation: none;
    }
  }
  .hub-center > :not(.ring-stage) {
    position: relative;
    z-index: 1;
  }
  .hub-stack {
    position: absolute;
    top: 50%;
    left: 50%;
    display: flex;
    flex-direction: column;
    align-items: center;
    transform: translate(-50%, -50%);
    transform-origin: 50% 50%;
    width: 320px;
    text-align: center;
  }
  .hub-scope, .hub-previous {
    margin: 0;
    max-width: 85%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--color-muted);
    font-size: 14px;
  }
  .hub-previous {
    margin-top: 8px;
    max-width: 96%;
    font-size: 13px;
  }
  .hub-eyebrow {
    margin: 6px 0 10px;
    max-width: 94%;
    font-size: 21px;
    line-height: 1.25;
    font-weight: 600;
    color: var(--color-fg);
  }
  .problem { color: var(--color-danger); }
  .hub > .hub-detail, .hub > .hub-stats { font-size: 12px; text-align: center; }
  .hub-permissions {
    padding: 3px 6px;
    color: var(--color-fg);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .hub-stack .warning { color: var(--color-warn); }
  .hub-stats, .hub-detail {
    margin: 6px 0 0;
    color: var(--color-muted);
    font-size: 15px;
    font-variant-numeric: tabular-nums;
    line-height: 1.35;
  }
  .hub-stats, .hub-actions {
    display: flex;
    gap: 14px;
    justify-content: center;
    flex-wrap: wrap;
  }
  .hub-actions { margin-top: 18px; gap: 10px; max-width: 84%; }
  .hub-cta.secondary {
    padding: 0 20px;
    color: var(--color-fg);
    background: var(--color-surface-2);
    border: 1px solid var(--color-border-strong);
  }
  .hub-total {
    margin: 0;
    font-size: 78px;
    font-weight: 650;
    line-height: 1;
    letter-spacing: -0.04em;
    white-space: nowrap;
    background: linear-gradient(
      180deg,
      var(--color-fg) 20%,
      color-mix(in oklch, var(--color-fg) 62%, var(--color-bg))
    );
    -webkit-background-clip: text;
    background-clip: text;
    color: transparent;
  }
  .hub-cta {
    display: inline-flex;
    align-items: center;
    gap: 9px;
    height: 46px;
    padding: 0 30px;
    border: none;
    border-radius: 14px;
    background: var(--color-cta-bg);
    color: var(--color-cta-fg);
    font-size: 14px;
    font-weight: 600;
    cursor: default;
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 60%, transparent) inset,
      0 18px 40px -16px var(--color-shadow);
    transition: transform 0.16s cubic-bezier(0.22, 1, 0.36, 1), box-shadow 0.16s ease;
  }
  .hub-cta:hover {
    transform: translateY(-2px);
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 60%, transparent) inset,
      0 26px 52px -18px var(--color-shadow);
  }
  .hub-cta:active {
    transform: translateY(0);
  }
  .hub-cta:disabled {
    opacity: 0.72;
    cursor: default;
  }
  .hub-cta:focus-visible {
    outline: 2px solid color-mix(in oklch, var(--color-accent) 70%, transparent);
    outline-offset: 3px;
  }
  /* Stop role: same button while a scan runs. */
  .hub-cta-stop {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    background: color-mix(in oklch, var(--color-danger) 16%, var(--color-surface-2));
    color: var(--color-danger);
    box-shadow: 0 18px 40px -18px color-mix(in oklch, var(--color-danger) 60%, transparent);
  }
  .hub-cta-stop:hover {
    box-shadow: 0 26px 52px -20px color-mix(in oklch, var(--color-danger) 70%, transparent);
  }

  .hub-cards {
    margin-top: 12px;
    flex-shrink: 0;
    width: 100%;
    display: grid;
    grid-template-columns: repeat(4, 1fr);
    gap: 16px;
  }
  .hub-card {
    position: relative;
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    padding: 22px 24px 23px;
    border-radius: 18px;
    border: 1px solid color-mix(in oklch, var(--color-border-strong) 45%, transparent);
    background: linear-gradient(
      180deg,
      color-mix(in oklch, var(--color-surface) 88%, var(--color-sheen) 1.2%),
      color-mix(in oklch, var(--color-surface) 94%, var(--color-shadow) 8%)
    );
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 4%, transparent) inset,
      0 22px 46px -26px var(--color-shadow);
    cursor: default;
    text-align: left;
    animation: card-glow 11s ease-in-out infinite;
    transition: transform 0.28s cubic-bezier(0.22, 1, 0.36, 1),
      border-color 0.2s ease, box-shadow 0.28s ease;
  }
  .hub-card:nth-child(2) {
    animation-duration: 13s;
    animation-delay: -3s;
  }
  .hub-card:nth-child(3) {
    animation-duration: 9.5s;
    animation-delay: -6s;
  }
  .hub-card:nth-child(4) {
    animation-duration: 12s;
    animation-delay: -1.5;
  }
  /* static cards with a very subtle brightness breathing */
  @keyframes card-glow {
    0%,
    100% {
      filter: brightness(1);
    }
    50% {
      filter: brightness(1.022);
    }
  }
  .hub-card:hover {
    border-color: color-mix(in oklch, var(--color-border-strong) 75%, transparent);
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 6%, transparent) inset,
      0 30px 58px -26px var(--color-shadow);
    transform: translateY(-2px);
  }
  .hub-card:active {
    transform: translateY(0);
  }
  @media (prefers-reduced-motion: reduce) {
    .hub-card {
      animation: none;
    }
  }
  .hub-card:focus-visible {
    outline: 2px solid color-mix(in oklch, var(--color-accent) 70%, transparent);
    outline-offset: 3px;
  }

  .card-glyph {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 38px;
    height: 38px;
    border-radius: 11px;
    margin-bottom: 9px;
    transition: background 0.28s ease;
  }
  @media (prefers-reduced-motion: reduce) {
    .card-glyph {
      transition: none;
    }
  }
  .glyph-violet {
    color: var(--color-violet);
    background: color-mix(in oklch, var(--color-violet) 15%, transparent);
  }
  .glyph-blue {
    color: var(--color-accent-hi);
    background: color-mix(in oklch, var(--color-accent) 15%, transparent);
  }
  .glyph-emerald {
    color: var(--color-ok);
    background: color-mix(in oklch, var(--color-ok) 14%, transparent);
  }

  .card-title {
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.18em;
    color: var(--color-faint);
  }
  .card-big {
    font-size: 24px;
    font-weight: 620;
    letter-spacing: -0.02em;
    color: var(--color-fg);
    line-height: 1.15;
  }
  .card-sub {
    font-size: 12px;
    color: var(--color-muted);
  }

</style>
