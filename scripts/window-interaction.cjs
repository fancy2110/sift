// pnpm build && NODE_PATH=<playwright-core install>/node_modules node scripts/window-interaction.cjs [shots]
// Requires the host Cargo dependencies (cargo check -p sift --locked) and Chrome.
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

const [win] = require('../src-tauri/tauri.conf.json').app.windows;
const capability = require('../src-tauri/capabilities/default.json');
const { width, height, minWidth, minHeight } = win;
assert.deepEqual([width, height, minWidth, minHeight], [1080, 680, 980, 640]);
assert.ok(win.center && win.preventOverflow);
assert.ok(!win.fullscreen && !win.maximized && !win.maxWidth && !win.maxHeight);
for (const flag of ['decorations', 'resizable', 'maximizable']) assert.notEqual(win[flag], false);
assert.ok(capability.windows.includes(win.label ?? 'main'));
assert.ok(capability.permissions.includes('core:window:allow-start-dragging'));
assert.ok(capability.permissions.includes('core:default')); // internal_toggle_maximize

// Use the pinned runtime's own composed-path handling and platform-specific
// double-click timing. Only the IPC boundary is mocked.
const host = execFileSync('rustc', ['--print', 'host-tuple'], { encoding: 'utf8' }).trim();
const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--locked', '--offline',
  '--format-version=1', '--filter-platform', host], { maxBuffer: 16 * 1024 * 1024 }));
const tauri = metadata.packages.find(p => p.name === 'tauri');
const drag = fs.readFileSync(path.join(path.dirname(tauri.manifest_path), 'src/window/scripts/drag.js'), 'utf8');
console.log('Window configuration and permissions OK, Tauri', tauri.version);

function recordCommands() {
  const bridge = window.__TAURI_INTERNALS__;
  const invoke = bridge.invoke;
  window.commands = [];
  bridge.invoke = async (name, args) => {
    if (name.startsWith('plugin:window|')) return commands.push(name.slice('plugin:window|'.length));
    if (name === 'environment_summary') return { apps: [], packageManagers: [], projects: [], hints: [] };
    return invoke(name, args);
  };
}

async function check(browser, os, viewport) {
  const page = await browser.newPage({
    viewport, reducedMotion: 'reduce', userAgent: os === 'macos' ? 'Macintosh' : os
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
    return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
  });
  await page.addInitScript('(' + installBridge + ')();(' + recordCommands + ')();' +
    drag.replace('__TEMPLATE_os_name__', JSON.stringify(os)));
  await page.goto('https://sift.invalid/');
  await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
  const expectCommands = async (...names) =>
    assert.deepEqual(await page.evaluate(() => commands.splice(0)), names);
  async function layout(view, selectors) {
    const header = page.locator(view);
    await header.waitFor();
    assert.notEqual(await header.getAttribute('data-tauri-drag-region'), null);
    await page.waitForFunction(() => document.getAnimations().every(a =>
      a.effect?.getTiming().iterations === Infinity || a.playState !== 'running'));
    const outside = await page.locator(selectors).evaluateAll((nodes, mac) => nodes.filter(node => {
      const r = node.getBoundingClientRect();
      // Reserve the top-left corner for the overlaid macOS traffic lights.
      return !r.width || !r.height || r.left < -1 || r.top < -1 ||
        r.right > innerWidth + 1 || r.bottom > innerHeight + 1 ||
        (mac && r.left < 80 && r.top < 24);
    }).map(node => node.className), os === 'macos');
    assert.deepEqual(outside, [], view);
    if (process.argv[2]) await page.screenshot({ animations: 'disabled', path:
      path.join(process.argv[2], os + '-' + viewport.width + '-' + view.split(' ')[0].slice(1) + '.png') });
    await header.dblclick({ position: { x: 180, y: 12 } });
    await expectCommands('start_dragging', 'internal_toggle_maximize');
  }
  await layout('.hub header', '.brand, .hub-scope, .hub-settings-btn, .orbit, .hub-card');
  await page.locator('.brand svg').click();
  await page.locator('.hub-scope span').click();
  await expectCommands('start_dragging', 'start_dragging');
  await page.locator('.hub-settings-btn svg').click();
  const input = page.locator('.protect-add input');
  await input.click();
  await input.pressSequentially('test');
  assert.equal(await input.inputValue(), 'test');
  await page.locator('.set-head button').click();
  await page.locator('.set-sheet').waitFor({ state: 'hidden' });
  await page.locator('.hub-card').first().click();
  await expectCommands();

  await layout('.sp-head', '.sp-back, .sp-total, .seg-tab, .sp-body');
  assert.equal(await page.locator('.sp-head dialog').evaluate(el =>
    el.closest('[data-tauri-drag-region="deep"]') === null), true);
  await page.locator('.sp-total').click();
  await expectCommands('start_dragging');
  await page.locator('#tab-history').click();
  assert.equal(await page.locator('#tab-history').getAttribute('aria-selected'), 'true');
  await page.locator('.sp-back svg').click();
  await page.locator('.browse-entry').click();
  await page.locator('#tab-explorer[aria-selected=true]').waitFor();
  await page.locator('.fx-bar').waitFor();
  assert.equal(await page.locator('.d-head').count(), 0);
  assert.equal(await page.getByRole('tab').count(), 4);
  const bounds = await page.locator('.fx-bar').evaluate(el => {
    const r = el.getBoundingClientRect();
    return r.left >= -1 && r.top >= -1 && r.right <= innerWidth + 1 && r.bottom <= innerHeight + 1;
  });
  assert.equal(bounds, true);
  await expectCommands();
  await layout('.sp-head', '.sp-back, .sp-total, .seg-tab, .sp-body');
  await page.locator('.sp-back').click();
  await page.locator('.hub').waitFor();
  await expectCommands();
  assert.deepEqual(errors, []);
  console.log(os, viewport, 'home, settings, tabs, explorer OK');
  await page.close();
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    await check(browser, 'macos', { width, height });
    for (const os of ['macos', 'windows', 'linux']) {
      await check(browser, os, { width: minWidth, height: minHeight });
    }
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
