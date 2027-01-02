<script lang="ts">
  import { tick } from 'svelte';
  import Icon from './Icon.svelte';
  import { store } from '../store.svelte';
  import { fly } from 'svelte/transition';

  const toneIcon = { success: 'check', error: 'alert', info: 'info' } as const;
  const toneColor = {
    success: 'var(--color-ok)',
    error: 'var(--color-danger)',
    info: 'var(--color-warn)'
  } as const;

  let region: HTMLDivElement;
  $effect(() => {
    // Keep the newest notification in view if a burst makes the stack taller
    // than the viewport space reserved for it.
    store.toasts.length;
    void tick().then(() => {
      if (region) region.scrollTop = region.scrollHeight;
    });
  });
</script>

<div
  bind:this={region}
  class="toast-region pointer-events-none fixed z-50 flex flex-col items-end gap-2"
  class:toast-region-sub={store.view === 'sub'}
  data-toast-region
>
  {#each store.toasts as toast (toast.id)}
    <div
      class="pointer-events-auto flex items-center gap-2.5 rounded-xl border px-4 py-2.5 text-[13px]"
      data-toast
      role="status"
      aria-live={toast.tone === 'error' ? 'assertive' : 'polite'}
      style="
        background: var(--color-surface-2);
        border-color: var(--color-border-strong);
        box-shadow: 0 16px 40px -16px var(--color-shadow);
        animation: toast-in 0.22s cubic-bezier(0.2, 0.9, 0.3, 1.1);
        contain: layout paint;
      "
      in:fly={{ duration: 200, x: 40 }}
      out:fly={{ duration: 220, x: 60 }}
    >
      <span style="color: {toneColor[toast.tone]}">
        <Icon name={toneIcon[toast.tone]} size={15} />
      </span>
      <span class="toast-message">{toast.message}</span>
    </div>
  {/each}
</div>

<style>
  .toast-region {
    box-sizing: border-box;
    right: clamp(12px, 2vw, 24px);
    bottom: calc(24px + env(safe-area-inset-bottom, 0px));
    width: min(420px, calc(100vw - 32px));
    max-height: calc(100vh - 48px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
    overflow-x: hidden;
    overflow-y: auto;
    overscroll-behavior: contain;
    scrollbar-width: none;
  }
  .toast-region::-webkit-scrollbar { display: none; }
  .toast-region-sub {
    /* The subpage footer reserves the bottom row for its review action. */
    bottom: calc(84px + env(safe-area-inset-bottom, 0px));
    max-height: calc(100vh - 108px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
  }
  .toast-region > [data-toast] {
    box-sizing: border-box;
    max-width: 100%;
  }
  .toast-message {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  @supports (height: 100dvh) {
    .toast-region {
      max-height: calc(100dvh - 48px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
    }
    .toast-region-sub {
      max-height: calc(100dvh - 108px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
    }
  }
  @media (max-width: 600px) {
    .toast-region {
      left: 16px;
      right: 16px;
      width: auto;
      align-items: stretch;
    }
  }
  @keyframes toast-in {
    from {
      opacity: 0;
    }
  }
</style>
