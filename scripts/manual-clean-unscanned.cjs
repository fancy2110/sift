// Run after `pnpm build` with playwright-core in NODE_PATH. Synthetic IPC only:
// manual Browse picks must be reviewable and executable while no scan ran,
// while auto suggestions, rejected/protected/bundle paths and live changes
// keep their existing read-only/policy gates.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

const GB = 1024 ** 3;

function manualFixture() {
  const GB = 1024 ** 3;
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  const idFor = path => 'id-' + path.replace(/[^a-zA-Z0-9]+/g, '_');
  const bytesByName = { Big: 4.9 * GB, Cache: 2.4 * GB, Project: 1.5 * GB, src: 0.5 * GB };
  const entries = [
    { name: 'Big', path: root + '/Big', isDir: true, size: 4.9 * GB, known: true,
      quality: 'partial', sizeVerified: false, inode: '1' },
    { name: 'Cache', path: root + '/Cache', isDir: true, size: 2.4 * GB, known: true,
      quality: 'exact', sizeVerified: true, inode: '2' },
    { name: 'Project', path: root + '/Project', isDir: true, size: 1.5 * GB, known: true,
      quality: 'exact', sizeVerified: true, inode: '3' },
    { name: 'Protected', path: root + '/Protected', isDir: true, size: 4096, known: true,
      quality: 'exact', sizeVerified: true, inode: '4' },
    { name: 'Demo.app', path: root + '/Demo.app', isDir: true, size: 4096, known: true,
      quality: 'exact', sizeVerified: true, inode: '5' },
    { name: 'denied', path: root + '/denied', isDir: true, size: 0, known: false,
      quality: 'rejected', sizeVerified: false, inode: '6' }
  ];
  window.test.marked = [];
  window.test.cleanCalls = [];
  window.test.cancelCalls = 0;
  window.test.cleanMode = 'ok';
  window.test.forbidden = [];
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'get_language') return 'zh';
    if (name === 'monitor_status') return {
      running: false, enabled: false, autoMode: 'notify', cleanableItems: 0,
      autoEligibleItems: 0, autoEligibleBytes: 0, lastLevel: 'ok',
      lastAvailableBytes: 0, lastTotalBytes: 0, scheduledCleanupEnabled: false,
      scheduledHour: 4, scheduledAutoExecute: false,
      protectedPaths: [root + '/Protected'], cleanupMethod: 'trash'
    };
    if (name === 'watch_fs') return;
    if (name === 'list_dir_entries') {
      const path = args.path || root;
      return {
        path, pending: false,
        entries: path === root ? entries : path === root + '/Project'
          ? [{ name: 'src', path: root + '/Project/src', isDir: true, size: 0.5 * GB,
            known: true, quality: 'exact', sizeVerified: true, inode: '7' }]
          : []
      };
    }
    if (name === 'mark_path') {
      const path = String(args.path ?? '');
      const name = path.split('/').pop();
      if (name.endsWith('.app')) throw 'delete.refused.bundle';
      window.test.marked.push({ ...args });
      const isDir = !/\.txt$/.test(name);
      return { id: idFor(path), name, path, displayPath: path,
        size: typeof args.bytes === 'number' ? args.bytes : (bytesByName[name] ?? 4096),
        fingerprint: 'fp-' + name, isDir, safety: 'review', confidence: 1,
        reason: 'reason.userMarked', reasonKind: 'key', reasonParams: [],
        source: 'user', kind: 'userMarked', knownCleanable: false,
        approvedForAuto: false, cleanupCommand: null, cleanupMethod: 'trashItem',
        impact: 'cleanup.impact.markedInTrash', impactKind: 'key', impactParams: [] };
    }
    if (name === 'clean_paths') {
      const batch = args.batch;
      window.test.cleanCalls.push(batch);
      const method = batch.permanent ? 'delete' : 'trash';
      if (window.test.cleanMode === 'hold' || window.test.cleanMode === 'cancel') {
        return new Promise(resolve => { window.test.resolveClean = resolve; });
      }
      if (window.test.cleanMode === 'fail') {
        return { method, results: batch.items.map(item => ({
          path: item.path, ok: false, error: 'fixture denied', cancelled: false
        })) };
      }
      return { method, results: batch.items.map(item => ({
        path: item.path, ok: true, error: null, cancelled: false
      })) };
    }
    if (name === 'cancel_cleanup') {
      window.test.cancelCalls += 1;
      return true;
    }
    return invoke(name, args);
  };
}

async function openPage(browser, errors) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 832 }, reducedMotion: 'reduce' });
  page.setDefaultTimeout(4000);
  page.on('pageerror', e => errors.push(e.message));
  await page.route('**/*', route => {
    const u = new URL(route.request().url());
    if (u.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(u.pathname)) return route.abort();
    return route.fulfill({ path: 'dist' + (u.pathname === '/' ? '/index.html' : u.pathname) });
  });
  await page.addInitScript('(' + installBridge + ')();(' + manualFixture + ')();');
  await page.goto('https://sift.invalid/');
  const act = (fn, arg) => page.evaluate(fn, arg);
  const click = selector => page.locator(selector).first().click();
  const row = name => page.locator(`.fx-file[title="/Synthetic/Small/${name}"]`);
  const addBtn = name => row(name).locator('.fx-act');
  const confirm = page.locator('.sp-confirm');
  const dialog = page.locator('dialog[open]');
  await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
  await click('.browse-entry');
  await row('Big').waitFor();
  return { page, act, click, row, addBtn, confirm, dialog };
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    // 1. Unscanned/unverified idle browse: three manual folders (one with a
    // nested child queued too) -> review dialog -> clean_paths receives only
    // the merged top-level manual paths with mark-time fingerprints.
    {
      const { page, act, click, row, addBtn, confirm, dialog } = await openPage(browser, errors);
      assert.match(await page.locator('.fx-folder-meta').innerText(), /待核实/);
      assert.match(await page.locator('.sp-status').innerText(), /尚未扫描/);
      assert.equal(await confirm.innerText(), '没有已选项目');
      assert(await confirm.isDisabled());

      for (const name of ['Big', 'Cache', 'Project']) {
        assert.equal(await addBtn(name).isDisabled(), false, name);
        await addBtn(name).click();
        await row(name).locator('.fx-act-on').waitFor();
      }
      // Adding a nested child of the already queued Project merges into it.
      await row('Project').locator('.fx-open').click();
      const child = page.locator('.fx-file[title="/Synthetic/Small/Project/src"]');
      await child.waitFor();
      await child.locator('.fx-act').click();
      await child.locator('.fx-act-on').waitFor();
      await click('.fx-seg[title="/Synthetic/Small"]');
      await row('Big').waitFor();

      assert.match(await confirm.innerText(), /复核 3 项/);
      assert.match(await confirm.innerText(), /≈ 8\.8 GB/);
      assert.equal(await confirm.isDisabled(), false);
      assert.equal(await confirm.getAttribute('title'), null);

      await confirm.click();
      await dialog.waitFor();
      const reviewText = await dialog.innerText();
      assert.match(reviewText, /复核 3 项/);
      assert.match(reviewText, /手动加入/);
      assert.match(reviewText, /包含全部子项/);
      assert.match(reviewText, /已合并 1 项/);
      assert.match(reviewText, /Big/);
      assert.match(reviewText, /Cache/);
      assert.match(reviewText, /Project/);
      assert.doesNotMatch(reviewText, /Project\/src/);
      assert.equal(await dialog.locator('.execute').isDisabled(), false);

      // Epoch-zero watcher revisions may advance for unrelated sibling
      // activity. They must not invalidate a manual review or block execution;
      // a transient stale pass may disable it only until the pass settles.
      for (const revision of [1, 2]) {
        await act(rev => test.emit('fs://revision', {
          epoch: 0, revision: rev, storeRevision: rev, sizes: [], listingChanged: [],
          rejected: [], stale: false, analysisStale: false,
          changedDirs: ['/Synthetic/Small'], verification: null
        }), revision);
      }
      assert.equal(await dialog.locator('.execute').isDisabled(), false);
      assert.doesNotMatch(await dialog.innerText(), /清单已变化/);
      await act(() => test.emit('fs://stale', 0));
      await dialog.locator('.execute:disabled').waitFor();
      await act(() => test.emit('fs://revision', {
        epoch: 0, revision: 3, storeRevision: 3, sizes: [], listingChanged: [],
        rejected: [], stale: false, analysisStale: false,
        // A cold baseline for the previous focus still ends the busy
        // period, without certifying this view or reporting a live edit.
        changedDirs: ['/Synthetic/Small/Project'],
        verification: { path: '/Synthetic/Small/Project', ticket: 999, complete: true }
      }));
      await dialog.locator('.execute:enabled').waitFor();
      assert.doesNotMatch(await dialog.innerText(), /清单已变化/);

      await click('dialog[open] .execute');
      await page.waitForFunction(() => test.cleanCalls.length === 1);
      const batch = await act(() => test.cleanCalls[0]);
      assert.equal(batch.purpose, 'manual');
      assert.equal(batch.epoch, 0);
      assert.equal(batch.revision, 3);
      assert.equal(batch.root, '/Synthetic/Small');
      assert.equal(batch.setting, 'trash');
      assert.equal(batch.permanent, false);
      assert.deepEqual(batch.items.map(item => item.path),
        ['/Synthetic/Small/Big', '/Synthetic/Small/Cache', '/Synthetic/Small/Project']);
      assert.deepEqual(batch.items.map(item => item.fingerprint), ['fp-Big', 'fp-Cache', 'fp-Project']);
      assert.deepEqual(batch.items.map(item => item.size),
        [4.9 * GB, 2.4 * GB, 1.5 * GB]);
      assert(batch.items.every(item => item.isDir && item.safety === 'review'));

      await dialog.filter({ hasText: '成功 3 · 失败 0 · 未处理 0' }).waitFor();
      assert.match(await dialog.innerText(), /处理体积 8\.8 GB/);
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'detached' });
      assert.equal(await confirm.innerText(), '没有已选项目');
      assert(await confirm.isDisabled());
      await row('Big').locator('.fx-act-on').waitFor({ state: 'detached' });
      await row('Project').locator('.fx-act-on').waitFor({ state: 'detached' });
      assert.equal(await page.locator('.receipt-link').count(), 1);
      await page.close();
      console.log('idle manual folder review and execute OK');
    }

    // A changed descendant blocks the entire review, even if the next
    // revision only lists an unrelated change in the parent.
    {
      const { page, act, row, addBtn, confirm, dialog } = await openPage(browser, errors);
      for (const name of ['Big', 'Project']) {
        await addBtn(name).click();
        await row(name).locator('.fx-act-on').waitFor();
      }
      await confirm.click();
      await dialog.waitFor();
      // A subscription can deliver the new cursor first. Its changedDirs
      // also contains cold baselines. The following live event at the same
      // revision must still be applied to the selection.
      await act(() => test.emit('fs://stale', 0));
      await dialog.locator('.execute:disabled').waitFor();
      await act(() => test.change('/Synthetic/Small/Project/src', false));
      await dialog.locator('.execute:enabled').waitFor();
      for (const revision of [1, 2]) {
        await act(rev => test.emit('fs://revision', {
          epoch: 0, revision: rev, storeRevision: rev, sizes: [], listingChanged: [],
          rejected: [], stale: false, analysisStale: false, verification: null,
          changedDirs: [rev === 1 ? '/Synthetic/Small/Project/src' : '/Synthetic/Small']
        }), revision);
        await dialog.locator('.execute:disabled').waitFor();
      }
      assert.deepEqual(await act(() => test.cleanCalls), []);
      await page.close();
      console.log('manual review blocks live descendant changes OK');
    }

    // 2. Failure receipt and cancellation keep item state/counts coherent.
    {
      const { page, act, click, row, addBtn, confirm, dialog } = await openPage(browser, errors);
      await addBtn('Big').click();
      await row('Big').locator('.fx-act-on').waitFor();
      await addBtn('Cache').click();
      await row('Cache').locator('.fx-act-on').waitFor();
      await act(() => { test.cleanMode = 'fail'; });
      await confirm.click();
      await dialog.waitFor();
      await click('dialog[open] .execute');
      await dialog.filter({ hasText: '成功 0 · 失败 2 · 未处理 0' }).waitFor();
      assert.match(await dialog.innerText(), /fixture denied/);
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'detached' });
      // Failed items are no longer queued but remain visible and can be re-added.
      assert.equal(await confirm.innerText(), '没有已选项目');
      await row('Big').locator('.fx-act-on').waitFor({ state: 'detached' });
      assert.equal(await addBtn('Big').isDisabled(), false);
      await page.close();

      const cancelFlow = await openPage(browser, errors);
      await cancelFlow.addBtn('Big').click();
      await cancelFlow.row('Big').locator('.fx-act-on').waitFor();
      await cancelFlow.act(() => { test.cleanMode = 'cancel'; });
      await cancelFlow.confirm.click();
      await cancelFlow.dialog.waitFor();
      await cancelFlow.click('dialog[open] .execute');
      await cancelFlow.page.waitForFunction(() => test.cleanCalls.length === 1);
      await cancelFlow.dialog.filter({ hasText: '正在处理 1 项' }).waitFor();
      await cancelFlow.click('dialog[open] footer .btn-quiet');
      await cancelFlow.page.waitForFunction(() => test.cancelCalls === 1);
      await cancelFlow.act(() => {
        const batch = test.cleanCalls[0];
        test.resolveClean({ method: 'trash', results: batch.items.map(item => ({
          path: item.path, ok: false, error: 'err.cleanupCancelled', cancelled: true
        })) });
      });
      await cancelFlow.dialog.filter({ hasText: '成功 0 · 失败 0 · 未处理 1' }).waitFor();
      await cancelFlow.page.keyboard.press('Escape');
      await cancelFlow.dialog.waitFor({ state: 'detached' });
      assert.match(await cancelFlow.confirm.innerText(), /复核 1 项/);
      assert.equal(await cancelFlow.confirm.isDisabled(), false);
      await cancelFlow.row('Big').locator('.fx-act-on').waitFor();
      await cancelFlow.page.close();
      console.log('manual failure and cancel receipts OK');
    }

    // 3. Protected paths, rejected rows and bundles keep their restrictions.
    {
      const { page, act, click, row, addBtn, confirm } = await openPage(browser, errors);
      assert.equal(await addBtn('Protected').isDisabled(), true);
      assert.match(await addBtn('Protected').getAttribute('title'), /只读/);
      assert.equal(await addBtn('denied').isDisabled(), true);

      await addBtn('Demo.app').click();
      await page.locator('[role=status]').filter({ hasText: '无法加入' }).first().waitFor();
      assert.equal(await act(() => test.marked.length), 0);
      assert.equal(await confirm.innerText(), '没有已选项目');
      assert(await confirm.isDisabled());
      assert.deepEqual(await act(() => test.forbidden), []);
      assert.deepEqual(await act(() => test.cleanCalls), []);
      await page.close();
      console.log('protected, rejected and bundle restrictions OK');
    }

    assert.deepEqual(errors, []);
    console.log('manual unscanned cleanup OK');
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
