<script lang="ts">
  import { MediaQuery } from 'svelte/reactivity';
  import { Timer } from 'lucide-svelte';
  import { store } from '../store.svelte';
  import { t } from '../i18n.svelte';
  import { formatSize } from '../format';

  const reduced = new MediaQuery('(prefers-reduced-motion: reduce)');
  const stopping = $derived(store.scanPhase === 'cancelling');
  const running = $derived(store.scanPhase === 'scanning');
  const completed = $derived(store.scanPhase === 'completed' && !store.analysisStale);
  const percent = $derived(completed ? 100 : Math.min(99, Math.max(0, Math.round(store.progress.percent))));
  const volume = $derived(store.scanVolume);
  const label = $derived(stopping ? t('home.scan.cancelling') : running ? t('home.stopScan')
    : !store.scopePath && !volume ? t('env.refresh') : store.scanPhase === 'idle' && volume ? t('quick.full') : t('home.scan.rescan'));

  let now = $state(0);
  $effect(() => {
    if (!running) return;
    now = performance.now();
    const timer = setInterval(() => now = performance.now(), 200);
    return () => clearInterval(timer);
  });
  const elapsed = $derived.by(() => {
    const seconds = Math.max(0, Math.floor(((store.scanEndedAt ?? now) - store.scanStartedAt) / 1000));
    const parts = [Math.floor(seconds / 60) % 60, seconds % 60];
    if (seconds >= 3600) parts.unshift(Math.floor(seconds / 3600));
    return parts.map(n => String(n).padStart(2, '0')).join(':');
  });

  // Keep both animation clocks across phase changes. Only speed ramps need
  // frame callbacks; the outer arc coasts clockwise between scans.
  let rotor: SVGSVGElement;
  let ticks: SVGSVGElement;
  let rebound = $state(false);
  const scanSpeed = 185;
  const idleRate = 12 / scanSpeed;
  function spin(layer: SVGSVGElement, degreesPerSecond: number) {
    const animation = layer.animate(
      { transform: ['rotate(0deg)', `rotate(${Math.sign(degreesPerSecond) * 360}deg)`] },
      { duration: 360000 / Math.abs(degreesPerSecond), iterations: Infinity }
    );
    animation.playbackRate = 0;
    animation.pause();
    return animation;
  }
  $effect(() => {
    const outer = spin(rotor, scanSpeed);
    const inner = spin(ticks, -scanSpeed * .22);
    $effect(() => {
      if (reduced.current) {
        rebound = false;
        outer.pause();
        inner.pause();
        outer.playbackRate = inner.playbackRate = 0;
        return;
      }
      const active = running;
      const from = outer.playbackRate, innerFrom = inner.playbackRate;
      if (!active && !from) {
        outer.playbackRate = idleRate;
        outer.play();
        return;
      }
      const target = active ? 1 : idleRate;
      const duration = active ? 680 : 760;
      const start = performance.now();
      outer.play();
      if (active) inner.play();
      function ramp(time: number) {
        // Changing a pending play's rate can defer its start on every frame.
        // Let both clocks start before adjusting either one.
        if (outer.pending || inner.pending) {
          frame = requestAnimationFrame(ramp);
          return;
        }
        const u = Math.min(1, Math.max(0, (time - start) / duration));
        const eased = u * u * (3 - 2 * u);
        outer.playbackRate = from + (target - from) * eased;
        inner.playbackRate = innerFrom + ((active ? 1 : 0) - innerFrom) * eased;
        if (u < 1) frame = requestAnimationFrame(ramp);
        else if (!active) inner.pause();
      }
      let frame = requestAnimationFrame(ramp);
      return () => cancelAnimationFrame(frame);
    });
    return () => { outer.cancel(); inner.cancel(); };
  });

  let button: HTMLButtonElement;
  let restoreFocus = $state(false);
  $effect(() => {
    // Native disabled buttons lose focus. Only restore a keyboard user's
    // focus if they have not moved on while waiting for cancellation.
    if (restoreFocus && !stopping) {
      restoreFocus = false;
      if (document.activeElement === document.body) button.focus();
    }
  });
  function toggle(event: MouseEvent) {
    restoreFocus = running && event.detail === 0;
    rebound = !reduced.current;
    if (running) void store.cancelCurrentScan();
    else if (store.scopePath) void store.rescan();
    else if (volume) void store.selectDisk(volume.id);
    else void store.refreshVolumes();
  }
</script>

<button type="button" bind:this={button} class="orbit hub-cta" class:running class:rebound
  disabled={stopping || store.cleaning || (!running && store.switching)}
  aria-label={label} title={label} aria-pressed={store.scanning}
  aria-describedby="scan-info scan-state"
  onpointerdown={() => rebound = false}
  onkeydown={event => {
    if (event.key === ' ' || event.key === 'Enter') {
      if (event.repeat) event.preventDefault();
      else rebound = false;
    }
  }}
  onclick={toggle}>
  <span class="motion-ring" aria-hidden="true">
    <svg bind:this={ticks} class="ticks" viewBox="0 0 200 200" fill="none">
      <circle cx="100" cy="100" r="80" stroke="var(--color-stroke)"
        stroke-dasharray="2 7" stroke-width=".9" opacity=".62" />
    </svg>
    {#if store.scanning}
      <svg viewBox="0 0 200 200" fill="none">
        <circle class="progress" cx="100" cy="100" r="80" transform="rotate(-90 100 100)"
          pathLength="100" stroke-dasharray={percent + ' 100'} stroke="var(--color-pri)" />
      </svg>
    {/if}
    <svg bind:this={rotor} class="rotor" viewBox="0 0 200 200" fill="none">
      <defs>
        <linearGradient id="rim" x1="0" y1=".9" x2=".7" y2=".1">
          <stop stop-color="var(--color-fade)" />
          <stop offset=".45" stop-color="var(--color-violet)" />
          <stop offset="1" stop-color="var(--color-sky)" />
        </linearGradient>
      </defs>
      <g transform="rotate(12 100 100)">
        <circle cx="100" cy="100" r="92" stroke="url(#rim)" stroke-linecap="round"
          pathLength="100" stroke-dasharray="75 25" stroke-width="2.4" transform="rotate(-90 100 100)" />
        <circle class="cap" cx="100" cy="8" r="2.4" fill="var(--color-sky)" />
      </g>
    </svg>
  </span>
  <span class="disc" id="scan-info">
    {#if store.scanning || completed}
      <span class="hub-total">{percent}<em>%</em></span>
    {:else}
      <svg class="power" viewBox="0 0 88 88" aria-hidden="true">
        <defs>
          <linearGradient id="powerInk" x1=".18" y1="0" x2=".84" y2=".88">
            <stop stop-color="var(--color-sky)" /><stop offset="1" stop-color="var(--color-violet)" />
          </linearGradient>
        </defs>
        <path d="M44 9v31 M26 19a32 32 0 1 0 36 0" stroke="url(#powerInk)" stroke-width="6.5"
          stroke-linecap="round" fill="none" />
      </svg>
    {/if}
    <span class="capacity">{volume && volume.totalBytes > 0 ? formatSize(volume.totalBytes).replace('.0 ', ' ') : '—'}</span>
    <span class="elapsed" role="timer" aria-live="off" aria-label={t('disk.elapsed')}>
      <Timer size={15} strokeWidth={1.7} /><time>{elapsed}</time>
    </span>
  </span>
</button>

<style>
  .orbit {
    position: relative;
    width: min(55vh, 53vw, 525px, 100cqh);
    aspect-ratio: 1;
    container-type: inline-size;
    border-radius: 50%;
    touch-action: manipulation;
    -webkit-tap-highlight-color: transparent;
  }
  .orbit:disabled { opacity: 1; cursor: wait; }
  .orbit::before {
    content: '';
    position: absolute;
    inset: 8%;
    border-radius: 50%;
    box-shadow: 0 15px 30px -16px #5964873d;
    border: 1px solid #bdc5d65c;
    background: linear-gradient(155deg, #d3d9e5aa, #ffffffaa);
  }
  .motion-ring { overflow: clip; transition: scale .26s; }
  .motion-ring, .motion-ring svg {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
  }
  .cap { opacity: 0; transition: opacity .76s; }
  .running .cap { opacity: 1; }
  .disc {
    position: absolute;
    inset: 12.9%;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    font-family: var(--font-mono);
    font-variant-numeric: tabular-nums;
    color: var(--color-muted);
    background: radial-gradient(ellipse at 42% 19%, #fff 2%, #fafbff 46%, #f0f1f8 96%);
    border: 1px solid #ffffffed;
    box-shadow: 0 1.8cqw 3.4cqw -1cqw #43477924, 0 .3cqw .7cqw #39447820,
      inset 0 -.8cqw 1.6cqw #c5cadd40, inset 0 .6cqw 1cqw #fff;
    transition: transform .26s, box-shadow .26s;
  }
  @media (prefers-color-scheme: dark) {
    .orbit::before { background: linear-gradient(140deg, #0a0c12, #292c36); border-color: #353746; }
    .disc {
      background: radial-gradient(ellipse at 42% 12%, #303441, #21242e 60%, #1b1e25);
      border-color: #373b49;
      box-shadow: 0 1.8cqw 3.4cqw -1cqw #050616b3, 0 .3cqw .7cqw #050611ab,
        inset 0 -.8cqw 1.6cqw #0002, inset 0 .4cqw 1cqw #ffffff0b;
    }
  }
  .power { width: 23cqw; height: 23cqw; }
  .capacity { margin-top: 4cqw; font-size: clamp(14px, 4cqw, 21px); font-weight: 540; }
  .elapsed { display: flex; align-items: center; gap: 5px; margin-top: 1cqw; font-size: clamp(12px, 3.05cqw, 15px); }
  .hub-total { font-size: 16cqw; font-weight: 640; line-height: 1; letter-spacing: -.085em; color: var(--color-fg); }
  em { font-size: .5em; font-style: normal; color: var(--color-muted); margin-left: .12em; }
  @media (prefers-reduced-motion: no-preference) {
    .orbit:enabled:hover .disc { transform: translateY(-.45cqw); }
    .orbit:enabled:active .disc {
      transform: scale(.963) translateY(.75cqw);
      box-shadow: inset 0 1cqw 2cqw #4944671c, 0 1px 3px #49526829;
      transition-duration: 80ms;
    }
    .orbit:enabled:active .motion-ring { scale: .986; transition-duration: 80ms; }
    .rebound .disc { animation: bounce .45s; }
    .rebound .motion-ring { animation: outerBounce .45s; }
  }
  @keyframes bounce {
    0% { transform: translateY(.75cqw) scale(.963); }
    40% { transform: translateY(-.5cqw) scale(1.012); }
    72% { transform: scale(.996); }
    100% { transform: none; }
  }
  @keyframes outerBounce { 0% { scale: .986; } 42% { scale: 1.008; } 100% { scale: 1; } }
</style>
