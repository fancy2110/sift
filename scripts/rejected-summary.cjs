// pnpm build && NODE_PATH=<isolated playwright-core install>/node_modules node scripts/rejected-summary.cjs
// Regression for the bounded rejected summary fields consumed by the store:
// truncated scopes keep permission cards and block cleanup conservatively,
// digest changes invalidate analysis, and legacy scopes without the new
// fields keep the old fallback behavior. Uses the production bundle and the
// synthetic IPC bridge; no filesystem, cleanup, or native app is touched.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

(async () => {
  const out = process.argv[2];
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    const open = async () => {
      const page = await browser.newPage({ viewport: { width: 1280, height: 832 } });
      page.on('pageerror', e => errors.push(e.message));
      page.setDefaultTimeout(5000);
      await page.route('**/*', route => {
        const url = new URL(route.request().url());
        if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
        return route.fulfill({
          path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname)
        });
      });
      await page.addInitScript('(' + installBridge + ')();');
      await page.goto('https://sift.invalid/');
      await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
      await page.evaluate(() => { test.mode = 'fast'; });
      await page.locator('.orbit').click();
      await page.locator('.hub-eyebrow').filter({ hasText: '暂无整理建议' }).waitFor();
      return page;
    };
    const root = '/Synthetic/Small';
    let rev = 0;
    const emitScope = async (page, scope) => {
      rev += 1;
      await page.evaluate(([revision, scope]) => {
        test.emit('fs://revision', {
          epoch: 1, revision, storeRevision: revision, analysisStale: false,
          stale: false, sizes: [], rejected: [], listingChanged: [], scope
        });
      }, [rev, scope]);
    };
    const openDrawer = async page => {
      await page.locator('.drawer-tab').click();
      await page.locator('.drawer').waitFor();
    };
    const closeDrawer = async page => {
      await page.keyboard.press('Escape');
      await page.locator('.drawer').waitFor({ state: 'detached' });
    };

    // 1. Truncated scope: cards are preserved, onlySkippedUnread is false,
    // digest changes stale analysis, and cleanup stays disabled.
    const page = await open();
    const full = {
      epoch: 1, root, bytes: 4096, exact: false,
      rejected: [root + '/locked'], rejectedCount: 1,
      rejectedTruncated: false, rejectedDigest: 'aaaaaaaaaaaaaaaa'
    };
    await emitScope(page, full);
    await page.evaluate(([root]) => test.batch({
      permissions: [{ id: 'p1', name: 'locked', path: root + '/locked', tcc: true }]
    }), [root]);
    await openDrawer(page);
    await page.locator('.drawer .perm-card').filter({ hasText: 'locked' }).waitFor();
    assert.equal(await page.locator('.drawer .perm-card').count(), 1);

    // A truncated sample that omits /locked must not drop its card.
    const truncated = {
      epoch: 1, root, bytes: 4096, exact: false,
      rejected: [root + '/other'], rejectedCount: 5000,
      rejectedTruncated: true, rejectedDigest: 'aaaaaaaaaaaaaaaa'
    };
    await emitScope(page, truncated);
    assert.equal(
      await page.locator('.drawer .perm-card').count(), 1,
      'truncated scope must conservatively retain permission cards'
    );
    // A later batch with a path outside the sample is allowed while truncated.
    await page.evaluate(([root]) => test.batch({
      permissions: [{ id: 'p2', name: 'second', path: root + '/second', tcc: true }]
    }), [root]);
    await page.locator('.drawer .perm-card').filter({ hasText: 'second' }).waitFor();
    assert.equal(await page.locator('.drawer .perm-card').count(), 2);

    // Skip both cards: skippedUnread keeps the paths, but with a truncated
    // scope onlySkippedUnread must stay false and the drawer shows the
    // system-protection footer instead of claiming all unread are skipped.
    for (const name of ['locked', 'second']) {
      await page.locator('.drawer .perm-card')
        .filter({ hasText: name }).getByRole('button', { name: '保持跳过' }).click();
    }
    await page.locator('.drawer .perm-card').waitFor({ state: 'detached' });
    await page.locator('.drawer .ro-foot')
      .filter({ hasText: '这些目录受 macOS 系统保护' }).waitFor();

    // Digest change with an empty sample (but count > 0) marks analysis stale
    // and keeps the scope restricted / cleanup disabled.
    const changed = {
      epoch: 1, root, bytes: 4096, exact: false,
      rejected: [], rejectedCount: 5001,
      rejectedTruncated: true, rejectedDigest: 'bbbbbbbbbbbbbbbb'
    };
    await emitScope(page, changed);
    assert.match(await page.locator('.drawer-tab .tab-badge').innerText(), /5001/);
    await closeDrawer(page);
    await page.locator('.hub-card:nth-child(2)').click();
    await page.locator('.smart-scroll .scan-state')
      .getByRole('status').filter({ hasText: '文件已变化，结果已过期' }).waitFor();
    assert(await page.locator('.sp-confirm').isDisabled(),
      'truncated scope with rejectedCount > 0 must keep cleanup disabled');
    await page.close();

    // 2. Legacy scope (no rejectedCount/rejectedTruncated/rejectedDigest):
    // old fallback detection and rejected[] semantics still work.
    const legacy = await open();
    const old1 = {
      epoch: 1, root, bytes: 4096, exact: false, rejected: [root + '/locked']
    };
    await emitScope(legacy, old1);
    await legacy.evaluate(([root]) => test.batch({
      permissions: [{ id: 'p1', name: 'locked', path: root + '/locked', tcc: true }]
    }), [root]);
    await openDrawer(legacy);
    await legacy.locator('.drawer .perm-card').filter({ hasText: 'locked' }).waitFor();
    assert.match(await legacy.locator('.drawer-tab .tab-badge').innerText(), /1/);
    await closeDrawer(legacy);
    const old2 = {
      epoch: 1, root, bytes: 4096, exact: false, rejected: [root + '/other']
    };
    await emitScope(legacy, old2);
    await legacy.locator('.hub-card:nth-child(2)').click();
    await legacy.locator('.smart-scroll .scan-state')
      .getByRole('status').filter({ hasText: '文件已变化，结果已过期' }).waitFor();
    assert(await legacy.locator('.sp-confirm').isDisabled());
    await legacy.close();

    assert.deepEqual(errors, [], 'page errors: ' + errors.join('; '));
    if (out) console.log('screenshots are not produced by this regression', out);
    console.log('rejected summary truncation, digest, legacy mock and cleanup gating OK');
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exit(1);
});
