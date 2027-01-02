// pnpm build && NODE_PATH=<isolated playwright-core install>/node_modules node scripts/toast-layout.cjs
// Exercise the production bundle with synthetic IPC responses only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function installMarkPathFixture() {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'mark_path') {
      const path = String(args.path);
      const itemName = path.slice(path.lastIndexOf('/') + 1);
      return {
        id: path,
        name: itemName,
        path,
        displayPath: itemName,
        size: typeof args.bytes === 'number' ? args.bytes : 4096,
        isDir: false,
        safety: 'review',
        confidence: 1,
        reason: 'reason.userMarked',
        reasonKind: 'key',
        reasonParams: [],
        source: 'user',
        kind: 'userMarked',
        knownCleanable: false,
        approvedForAuto: false,
        cleanupMethod: 'trashItem',
        impact: 'cleanup.impact.markedInTrash',
        impactKind: 'key',
        impactParams: []
      };
    }
    return invoke(name, args);
  };
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    const page = await browser.newPage({
      viewport: { width: 980, height: 640 },
      reducedMotion: 'reduce'
    });
    page.setDefaultTimeout(5000);
    page.on('pageerror', error => errors.push(error.message));
    await page.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) {
        return route.abort();
      }
      return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
    });
    await page.addInitScript('(' + installBridge.toString() + ')();(' + installMarkPathFixture.toString() + ')();');
    await page.goto('https://sift.invalid/');
    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();

    // Complete a synthetic scan so the Explorer actions are enabled, then add
    // three rows through the real UI to exercise the shared toast renderer.
    await page.locator('.orbit').click();
    await page.waitForFunction(() => test.starts.length === 1);
    await page.evaluate(() => test.finish());
    await page.waitForFunction(() => test.analyses === 1);
    await page.locator('.browse-entry').click();
    await page.locator('.sp-status[data-bottom-action-region]').waitFor();
    for (const name of ['a', 'b', 'c']) {
      const add = page.locator('.fx-file[title$="/' + name + '"] .fx-act');
      await add.waitFor();
      await add.waitFor({ state: 'visible' });
      await page.waitForFunction(selector => {
        const button = document.querySelector(selector);
        return button instanceof HTMLButtonElement && !button.disabled;
      }, '.fx-file[title$="/' + name + '"] .fx-act');
      await add.click();
    }
    await page.waitForFunction(() => document.querySelectorAll('[data-toast]').length === 3);
    await page.waitForTimeout(250);

    for (const viewport of [
      { width: 980, height: 640 },
      { width: 500, height: 360 },
      { width: 380, height: 300 }
    ]) {
      await page.setViewportSize(viewport);
      const layout = await page.evaluate(() => {
        const region = document.querySelector('[data-toast-region]');
        const footer = document.querySelector('[data-bottom-action-region]');
        const action = footer?.querySelector('.sp-confirm');
        if (!(region instanceof HTMLElement) || !(footer instanceof HTMLElement) || !(action instanceof HTMLElement)) {
          throw new Error('toast or bottom action region is missing');
        }
        const rect = (element) => {
          const { top, right, bottom, left } = element.getBoundingClientRect();
          return { top, right, bottom, left };
        };
        return {
          region: rect(region),
          footer: rect(footer),
          action: rect(action),
          toasts: [...region.querySelectorAll('[data-toast]')].map(rect),
          viewport: { width: innerWidth, height: innerHeight }
        };
      });
      assert.equal(layout.toasts.length, 3, 'three stacked toasts remain mounted');
      assert(layout.region.right <= layout.viewport.width + 1, 'toast stack stays within the right edge');
      assert(layout.region.left >= -1, 'toast stack stays within the left edge');
      assert(layout.region.bottom <= layout.footer.top + 1,
        `toast region overlaps bottom actions at ${viewport.width}x${viewport.height}`);
      assert(layout.action.top >= layout.footer.top && layout.action.bottom <= layout.footer.bottom,
        'bottom review action stays inside its footer');
      for (let i = 0; i < layout.toasts.length; i++) {
        const toast = layout.toasts[i];
        assert(toast.top >= -1 && toast.bottom <= layout.viewport.height + 1,
          `toast ${i + 1} stays visible in the viewport at ${viewport.width}x${viewport.height}`);
        assert(toast.bottom <= layout.footer.top + 1,
          `toast ${i + 1} does not overlap the bottom action region at ${viewport.width}x${viewport.height}`);
        if (i > 0) {
          assert(toast.top >= layout.toasts[i - 1].bottom - 1,
            `stacked toasts do not overlap at ${viewport.width}x${viewport.height}`);
        }
      }
      console.log(`${viewport.width}x${viewport.height}: ${layout.toasts.length} toasts clear of bottom actions`);
    }
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
