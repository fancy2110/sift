// Run after `pnpm build` with playwright-core in NODE_PATH. Synthetic IPC only:
// reproduces the restarted dev window (last-known listing, unverified, scan idle).
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function idleFixture() {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  const idFor = path => 'id-' + path.replace(/[^a-zA-Z0-9]+/g, '_');
  window.test.marked = [];
  window.test.listed = [];
  window.test.watched = [];
  window.test.pendingRemaining = 0;
  window.test.pendingForever = false;
  // Last-known snapshot from the persisted FolderIndex: ordinary folders and
  // files, one partial folder total, and one rejected directory.
  const entries = [
    { name: 'Folder', path: root + '/Folder', isDir: true, size: 8361411072, known: true,
      quality: 'partial', sizeVerified: false, inode: '1' },
    { name: 'Other', path: root + '/Other', isDir: true, size: 4096, known: true,
      quality: 'exact', sizeVerified: true, inode: '2' },
    { name: 'KeepDir', path: root + '/KeepDir', isDir: true, size: 4096, known: true,
      quality: 'exact', sizeVerified: true, inode: '3' },
    { name: 'a', path: root + '/a', isDir: false, size: 4096, known: true,
      quality: 'exact', sizeVerified: true, inode: '4' },
    { name: 'denied', path: root + '/denied', isDir: true, size: 0, known: false,
      quality: 'rejected', sizeVerified: false, inode: '5' }
  ];
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'get_language') return 'zh';
    if (name === 'watch_fs') {
      window.test.watched.push({ ...args });
      return;
    }
    if (name === 'list_dir_entries') {
      window.test.listed.push({ ...args });
      const path = args.path || root;
      const pending = window.test.pendingForever || window.test.pendingRemaining > 0;
      if (window.test.pendingRemaining > 0) window.test.pendingRemaining -= 1;
      return { path, pending, entries: path === root ? entries : [] };
    }
    if (name === 'mark_path') {
      window.test.marked.push({ ...args });
      const path = String(args.path ?? '');
      const name = path.split('/').pop();
      const isDir = /^(Folder|Other|KeepDir)$/.test(name);
      return { id: idFor(path), name, path, displayPath: path,
        size: typeof args.bytes === 'number' ? args.bytes : 4096,
        fingerprint: 'fp-' + name, isDir, safety: 'review', confidence: 1,
        reason: 'reason.userMarked', reasonKind: 'key', reasonParams: [],
        source: 'user', kind: 'userMarked', knownCleanable: false,
        approvedForAuto: false, cleanupCommand: null, cleanupMethod: 'trashItem',
        impact: 'cleanup.impact.markedInTrash', impactKind: 'key', impactParams: [] };
    }
    return invoke(name, args);
  };
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 832 }, reducedMotion: 'reduce' });
    page.setDefaultTimeout(4000);
    page.on('pageerror', e => errors.push(e.message));
    await page.route('**/*', route => {
      const u = new URL(route.request().url());
      if (u.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(u.pathname)) return route.abort();
      return route.fulfill({ path: 'dist' + (u.pathname === '/' ? '/index.html' : u.pathname) });
    });
    await page.addInitScript('(' + installBridge + ')();(' + idleFixture + ')();');
    await page.goto('https://sift.invalid/');
    const click = selector => page.locator(selector).first().click();
    const act = fn => page.evaluate(fn);
    const row = name => page.locator(`.fx-file[title="/Synthetic/Small/${name}"]`);
    const addBtn = name => row(name).locator('.fx-act');
    const meta = () => page.locator('.fx-folder-meta');
    const confirm = page.locator('.sp-confirm');

    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    await click('.browse-entry');
    await row('Folder').waitFor();

    // Restarted dev state: scan never ran, listing is last-known/unverified.
    await meta().filter({ hasText: '待核实' }).waitFor();
    assert.match(await meta().innerText(), /待核实.*5 项/);
    assert.match(await page.locator('.sp-status').innerText(), /尚未扫描/);
    assert.equal(await confirm.innerText(), '没有已选项目');
    assert(await confirm.isDisabled());

    // All normal rows can be queued; a rejected (no-permission) row cannot.
    for (const name of ['Folder', 'Other', 'KeepDir', 'a']) {
      assert.equal(await addBtn(name).isDisabled(), false, name + ' should be queueable');
    }
    assert.equal(await addBtn('denied').isDisabled(), true);

    // Add a folder and a file to the delete queue while idle/unverified.
    await addBtn('Folder').click();
    await row('Folder').locator('.fx-act-on').waitFor();
    assert.equal(await act(() => test.marked.length), 1);
    assert.deepEqual(await act(() => ({ path: test.marked[0].path, bytes: test.marked[0].bytes })),
      { path: '/Synthetic/Small/Folder', bytes: 8361411072 });
    assert.match(await confirm.innerText(), /复核 1 项/);
    // A manual-only queue can be reviewed without a finished scan.
    assert.equal(await confirm.isDisabled(), false);
    assert.equal(await confirm.getAttribute('title'), null);

    await addBtn('a').click();
    await row('a').locator('.fx-act-on').waitFor();
    assert.match(await confirm.innerText(), /复核 2 项/);
    assert.equal(await confirm.isDisabled(), false);

    // Removing a queued path works in the same idle state, and re-adding is idempotent.
    await addBtn('a').click();
    await row('a').locator('.fx-act-on').waitFor({ state: 'detached' });
    assert.match(await confirm.innerText(), /复核 1 项/);
    await addBtn('a').click();
    await row('a').locator('.fx-act-on').waitFor();
    assert.equal(await act(() => test.marked.length), 2);
    await addBtn('a').click();
    await row('a').locator('.fx-act-on').waitFor({ state: 'detached' });
    assert.match(await confirm.innerText(), /复核 1 项/);

    // Manual review opens without a scan; this script only inspects the plan.
    await confirm.click();
    const dialog = page.locator('dialog[open]');
    await dialog.waitFor();
    assert.match(await dialog.innerText(), /Folder/);
    assert.equal(await dialog.locator('.execute').isDisabled(), false);
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });
    assert.deepEqual(await act(() => test.forbidden), []);

    // Refresh triggers a forced listing read and a cold verification ticket,
    // but a bounded cold pass that cannot finish leaves the state unverified.
    const before = await act(() => ({ listed: test.listed.length, watched: test.watched.length }));
    await meta().getByRole('button', { name: '刷新' }).click();
    await page.waitForFunction(n => test.listed.length > n, before.listed);
    await page.waitForFunction(n => test.watched.length > n, before.watched);
    const after = await act(() => ({
      forced: test.listed.some(args => args.force === true),
      ticket: test.watched.at(-1).verify
    }));
    assert.equal(after.forced, true);
    assert.equal(typeof after.ticket, 'number');
    await meta().filter({ hasText: '待核实' }).waitFor();
    assert.match(await page.locator('.sp-status').innerText(), /尚未扫描/);
    await row('Folder').locator('.fx-act-on').waitFor();
    assert.match(await confirm.innerText(), /复核 1 项/);

    await act(ticket => test.emit('fs://revision', {
      epoch: 0, revision: 1, storeRevision: 1, sizes: [], listingChanged: [],
      rejected: [], stale: false, analysisStale: false,
      verification: { path: '/Synthetic/Small', ticket, complete: false }
    }), after.ticket);
    await meta().filter({ hasText: '待核实' }).waitFor();

    // Even after a bounded failed verification refresh, queued state, adding
    // and manual review keep working.
    assert.equal(await addBtn('Other').isDisabled(), false);
    await addBtn('Other').click();
    await row('Other').locator('.fx-act-on').waitFor();
    assert.match(await confirm.innerText(), /复核 2 项/);
    assert.equal(await confirm.isDisabled(), false);
    await confirm.click();
    await dialog.waitFor();
    assert.match(await dialog.innerText(), /Other/);
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });

    // A stale listing stays read-only until refreshes report ready, while
    // bounded backoff eventually re-enables its row actions.
    const beforePending = await act(() => test.listed.length);
    await act(() => { test.pendingRemaining = 2; });
    await meta().getByRole('button', { name: '刷新' }).click();
    await page.waitForFunction(n => test.listed.length > n, beforePending);
    assert.equal(await addBtn('Other').isDisabled(), true);
    await page.waitForFunction(() =>
      !document.querySelector('.fx-file[title="/Synthetic/Small/Other"] .fx-act')?.disabled,
      null, { timeout: 6000 });
    assert.equal(await act(() => test.pendingRemaining), 0);

    // A permanently pending listing never becomes queueable. Moving to a
    // fresh path cancels its scheduled retry rather than polling the old one.
    const beforeUnresolved = await act(() => test.listed.length);
    await act(() => { test.pendingForever = true; });
    await meta().getByRole('button', { name: '刷新' }).click();
    await page.waitForFunction(n => test.listed.length > n, beforeUnresolved);
    assert.equal(await addBtn('Other').isDisabled(), true);
    const rootRequests = await act(() =>
      test.listed.filter(row => (row.path || '/Synthetic/Small') === '/Synthetic/Small').length);
    await act(() => { test.pendingForever = false; });
    await row('Other').locator('.fx-open').click();
    await page.locator('.fx-seg-on').filter({ hasText: 'Other' }).waitFor();
    await page.waitForTimeout(700);
    assert.equal(await act(() =>
      test.listed.filter(row => (row.path || '/Synthetic/Small') === '/Synthetic/Small').length), rootRequests);

    assert.deepEqual(errors, []);
    console.log('idle/unverified queue add, remove, count, manual review and refresh OK');
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
