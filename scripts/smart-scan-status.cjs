// pnpm build && NODE_PATH=<playwright-core install>/node_modules node scripts/smart-scan-status.cjs [screenshots]
// The same synthetic IPC bridge as scan-feedback. No real scan or permission changes.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

async function check(page, language, out) {
  const strings = require('../src/lib/locales/' + language + '.json');
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  page.setDefaultTimeout(5000);
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
    return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
  });
  await page.addInitScript('(' + installBridge + ')();' +
    'const invoke = window.__TAURI_INTERNALS__.invoke;' +
    'window.__TAURI_INTERNALS__.invoke = (n,a) => n === "get_language" ? ' + JSON.stringify(language) + ' : invoke(n,a);');
  await page.goto('https://sift.invalid/');
  const root = '/Synthetic/Small';
  await page.locator('.hub-scope[title="' + root + '"]').waitFor();
  assert.equal(await page.locator('.hub-card').count(), 3);
  assert.equal(await page.getByText(strings['home.card.dashboard'], { exact: false }).count(), 0);
  await page.locator('.orbit').click();
  await page.evaluate(() => {
    test.batch({ permissions: [{ id: 'p', name: 'locked', path: '/Synthetic/Small/locked', tcc: true }] });
    test.finish({ progress: { ...test.progress, awaiting: 1 } });
  });
  await page.waitForFunction(() => test.analyses === 1);
  await page.locator('.smart-entry').click();

  await page.locator('#tab-smart[aria-selected=true]').waitFor();
  assert.deepEqual(await page.getByRole('tab').evaluateAll(tabs => tabs.map(tab => tab.id)),
    ['tab-smart', 'tab-explorer', 'tab-history', 'tab-routines']);
  const sheet = page.locator('.smart-sheet');
  const state = sheet.getByRole('status');
  const retry = page.getByRole('button', { name: strings['home.scan.rescan'], exact: true });
  const permissions = sheet.locator('[aria-haspopup=dialog]');
  const shot = async label => {
    await page.waitForFunction(() => {
      for (let el = document.querySelector('.scan-state'); el; el = el.parentElement) {
        if (+getComputedStyle(el).opacity !== 1) return false;
      }
      return document.getAnimations().every(a =>
        a.effect?.getTiming().iterations === Infinity || a.playState !== 'running');
    });
    const overflow = await page.evaluate(() => {
      const selectors = '.smart-sheet, .segmented, .seg-tab, .scan-state, .scan-state *, .sp-status, .sp-confirm';
      return [...document.querySelectorAll(selectors)].filter(el => {
        if (!(el instanceof HTMLElement)) return false;
        const rect = el.getBoundingClientRect();
        return rect.left < 0 || rect.right > innerWidth || rect.bottom > innerHeight ||
          el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1;
      }).map(el => el.className);
    });
    assert.deepEqual(overflow, [], label + ' overflow ' + overflow);
    if (out) await page.screenshot({ path: path.join(out, label + '.png') });
  };
  await state.filter({ hasText: strings['sub.partialHint'] }).waitFor();
  assert.equal(await page.locator('.overview, .choices, .gauge, .folder').count(), 0);
  assert.equal(await retry.count(), 1);
  if (language === 'zh') await shot('partial-empty');
  // Reproduce concurrent stale scan data, invalidated suggestions and missing access.
  await page.evaluate(() => test.emit('fs://revision', {
    epoch: 1, revision: 1, storeRevision: 1, analysisStale: true, stale: true,
    sizes: [], rejected: [], listingChanged: []
  }));
  const title = strings['home.scan.outdated'];
  await state.filter({ hasText: title }).waitFor();
  assert.equal((await page.locator('.subpage').innerText()).split(title).length - 1, 1);
  assert((await state.innerText()).includes(strings['sub.refreshHint']));
  assert.equal(await page.locator('.change-notice, .smart-sheet .sched-banner, .smart-sheet .panel-empty').count(), 0);
  assert.equal(await retry.count(), 1);
  assert(await retry.evaluate(el => el.matches('.btn-primary:enabled')));
  assert(await page.locator('.sp-confirm').isDisabled());
  assert.equal((await permissions.innerText()).trim(), strings['sub.permissions'].replace('{0}', '1'));

  for (const width of ['zh', 'en'].includes(language) ? [1280, 980] : [980]) {
    await page.setViewportSize({ width, height: width === 980 ? 640 : 832 });
    for (const colorScheme of ['light', 'dark']) {
      await page.emulateMedia({ colorScheme });
      await shot(['after', language, colorScheme, width].join('-'));
    }
  }

  await retry.focus();
  await page.keyboard.press('Tab');
  assert(await permissions.evaluate(el => el === document.activeElement));
  await page.keyboard.press('Enter');
  await page.locator('dialog.drawer[open] .perm-card').filter({ hasText: 'locked' }).waitFor();
  if (out && language === 'zh') await page.screenshot({ path: path.join(out, 'drawer.png'), animations: 'disabled' });
  await page.keyboard.press('Escape');
  await page.locator('.drawer').waitFor({ state: 'detached' });
  assert(await permissions.evaluate(el => el === document.activeElement));
  await page.keyboard.press('Shift+Tab');
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => test.starts.length === 2);
  assert.deepEqual(await page.evaluate(() => test.starts), [{ root, focus: root }, { root, focus: root }]);
  assert.equal(await permissions.count(), 0);
  // Unlike a filesystem invalidation, a post-grant refresh retains old rows.
  await page.evaluate(() => { test.mode = 'findings'; test.finish(); });
  await page.locator('.check-box:enabled').waitFor();
  await page.evaluate(() => {
    test.batch({ permissions: [{ id: 'q', name: 'second', path: '/Synthetic/Small/second', tcc: true }] });
    test.emit('scan://refreshed', { epoch: 2 });
  });
  await state.filter({ hasText: title }).waitFor();
  assert.equal(await retry.count(), 1);
  assert.equal(await page.locator('.check-box:disabled[aria-checked=false]').count(), 1);
  assert(await page.locator('.sp-confirm').isDisabled());
  await shot('rows-' + language + '-dark-980');
  assert.deepEqual(await page.evaluate(() => test.forbidden), []);
  assert.deepEqual(errors, []);
  console.log(language, 'partial, stale, layout, permissions, focus and rescan OK');
}

(async () => {
  const out = process.argv[2];
  if (out) fs.mkdirSync(out, { recursive: true });
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const language of ['zh', 'en', 'zh-TW', 'ja', 'ko', 'hi', 'id', 'ru']) {
      const page = await browser.newPage({ viewport: { width: 980, height: 640 }, reducedMotion: 'reduce' });
      await check(page, language, out);
      await page.close();
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
