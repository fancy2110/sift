// Mount the viewport first. A single 300-row mount can occupy WebKit for
// several frames while it is also receiving the first discovery batches.
// Only the initial streamed page is staged; later pages and restored anchors
// keep their requested depth. No recurring frame callback.
export function streamPage(active: () => boolean) {
  const showing = $derived(active());
  let limit = $state(48);
  let mounted = false;
  $effect(() => {
    // A return trip may need to focus any previously mounted row on tick.
    if (!showing || mounted) return;
    const more = setTimeout(() => limit = 160, 32);
    const rest = setTimeout(() => {
      limit = 300;
      mounted = true;
    }, 64);
    return () => {
      clearTimeout(more);
      clearTimeout(rest);
    };
  });
  return (count: number) => count === 300 ? limit : count;
}
