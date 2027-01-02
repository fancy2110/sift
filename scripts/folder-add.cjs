// Run after `pnpm build` with playwright-core in NODE_PATH. Synthetic IPC only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function fixture() {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  const idFor = path => 'id-' + path.replace(/[^a-zA-Z0-9]+/g, '_');
  window.test.marked = [];
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'get_language') return 'zh';
    if (name === 'analyze_current') return { findings: [
      { ...window.test.finding, name: 'cache', id: idFor(root + '/Folder/cache'),
        path: root + '/Folder/cache', isDir: true, safety: 'safe', kind: 'cacheDirectory' },
      { ...window.test.finding, name: 'KeepDir', id: idFor(root + '/KeepDir'),
        path: root + '/KeepDir', isDir: true, safety: 'keep', kind: 'modelKeep' }
    ]};
    if (name === 'list_dir_entries') {
      return { path: args.path || root, pending: false, entries: [
        { name: 'Folder', path: root + '/Folder', isDir: true, size: 0, known: false,
          quality: 'partial', sizeVerified: false, inode: '1' },
        { name: 'Other', path: root + '/Other', isDir: true, size: 4096, known: true,
          quality: 'exact', sizeVerified: true, inode: '2' },
        { name: 'KeepDir', path: root + '/KeepDir', isDir: true, size: 4096, known: true,
          quality: 'exact', sizeVerified: true, inode: '3' },
        { name: 'a', path: root + '/a', isDir: false, size: 4096, known: true,
          quality: 'exact', sizeVerified: true, inode: '4' }
      ]};
    }
    if (name === 'mark_path') {
      window.test.marked.push(args);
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
    await page.addInitScript('(' + installBridge + ')();(' + fixture + ')();');
    await page.goto('https://sift.invalid/');
    const click = selector => page.locator(selector).first().click();
    const act = fn => page.evaluate(fn);
    const row = name => page.locator(`.fx-file[title="/Synthetic/Small/${name}"]`);
    const addBtn = name => row(name).locator('.fx-act');
    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    await act(() => test.mode = 'fast');
    await click('.orbit');
    await page.locator('.browse-entry').waitFor();
    await click('.browse-entry');
    await row('Folder').waitFor();

    // Initial suggestion inside Folder is selected; queue count 1.
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 1 项/);
    await addBtn('Folder').click();
    await row('Folder').locator('.fx-act-on').waitFor();
    assert.equal(await addBtn('Other').isDisabled(), false);
    await click('.sp-confirm');
    const dialog = page.locator('dialog[open]');
    await dialog.waitFor();
    const text = await dialog.innerText();
    assert.match(text, /手动加入/);
    assert.match(text, /包含全部子项/);
    assert.match(text, /已合并 1 项/);
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });

    // Stable plain folder: add, remove, re-add is idempotent.
    await addBtn('Other').click();
    await row('Other').locator('.fx-act-on').waitFor();
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 2 项/);
    await addBtn('Other').click();
    await row('Other').locator('.fx-act-on').waitFor({ state: 'detached' });
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 1 项/);
    await addBtn('Other').click();
    await row('Other').locator('.fx-act-on').waitFor();

    // A folder whose subtree changed can still be queued manually, but the
    // review stays read-only until a rescan.
    await addBtn('Folder').click();
    await row('Folder').locator('.fx-act-on').waitFor({ state: 'detached' });
    await act(() => test.change('/Synthetic/Small/Folder/sub'));
    await page.waitForTimeout(200);
    assert.equal(await addBtn('Folder').isDisabled(), false);
    await addBtn('Folder').click();
    await row('Folder').locator('.fx-act-on').waitFor();
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 2 项/);
    assert.equal(await page.locator('.sp-confirm').isDisabled(), true);
    assert.equal(await dialog.count(), 0);

    // A path carrying an automatic `keep` verdict is overridden by a manual add.
    const before = await act(() => test.marked.length);
    await addBtn('KeepDir').click();
    await row('KeepDir').locator('.fx-act-on').waitFor();
    assert.equal(await act(() => test.marked.length), before + 1);
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 3 项/);
    assert.equal(await page.locator('.sp-confirm').isDisabled(), true);

    // Removing the changed folder leaves the earlier eligible child suggestion
    // plus KeepDir in an eligible review.
    await addBtn('Folder').click();
    await row('Folder').locator('.fx-act-on').waitFor({ state: 'detached' });
    await addBtn('Other').click();
    await row('Other').locator('.fx-act-on').waitFor({ state: 'detached' });
    assert.match(await page.locator('.sp-confirm').innerText(), /复核 2 项/);
    await click('.sp-confirm');
    await dialog.waitFor();
    const final = await dialog.innerText();
    assert.match(final, /KeepDir/);
    assert.match(final, /Folder\/cache/);
    assert.doesNotMatch(final, /仅供查看/);
    assert.equal(await dialog.locator('.execute').isDisabled(), false);
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });
    assert.deepEqual(errors, []);
    console.log('folder add, nested merge, changed queueing, keep override OK');
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
