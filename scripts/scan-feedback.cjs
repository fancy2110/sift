// pnpm build && NODE_PATH=<isolated playwright-core install>/node_modules node scripts/scan-feedback.cjs [screenshots]
// Exercise the production Svelte bundle and real event listeners. No server,
// native application, filesystem walk, cleanup, API or user profile required.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

function installBridge() {
  const root = '/Synthetic/Small';
  const events = {};
  const emit = (name, payload) => events[name]({ payload });
  const progress = { files: 120080, dirs: 40001, bytes: 20971520, percent: 100, awaiting: 0, denied: 0 };
  const row = (name, isDir = false, base = root) => ({
    name, isDir, path: base + '/' + name, size: 4096, quality: 'exact', sizeVerified: true
  });
  const finding = { id: 'sample', safety: 'safe', kind: 'tempFile', ...row('sample.tmp') };
  let snap = { epoch: 0, root: null, running: false, revision: 0, storeRevision: 0 };
  const test = window.test = {
    emit, progress, finding, analyses: 0, mode: '', cancels: [], forbidden: [],
    starts: [], subscriptions: 0,
    batch(data = {}, epoch = snap.epoch) {
      emit('scan://batch', { epoch, discovered: [], sized: [], permissions: [], ...data });
    },
    finish(data = {}, send = true) {
      snap = { ...snap, running: false, progress, cancelled: false, ...data };
      if (send) emit('scan://done', snap);
    },
    change(dir, send = true) {
      const revision = snap.revision + 1;
      snap = { ...snap, revision, storeRevision: revision, changedDirs: [...(snap.changedDirs || []), dir] };
      if (send) emit('fs://revision', { ...snap, changedDirs: [dir], listingChanged: [dir],
        stale: false, analysisStale: false, sizes: [{path: snap.root, size: 4096, exact: true}], rejected: [] });
    },
    invalidate() {
      snap = { ...snap, analysisStale: true, revision: 1, storeRevision: 1 };
      emit('fs://revision', { ...snap, sizes: [], rejected: [], listingChanged: [] });
    }
  };
  window.__TAURI_INTERNALS__ = {
    transformCallback: cb => cb,
    async invoke(name, args) {
      switch (name) {
        case 'plugin:event|listen': events[args.event] = args.handler; return 1;
        case 'get_language': return 'zh';
        case 'list_volumes': return [{ id: 'small', name: 'Small', mountPoint: root,
          totalBytes: 33554432, availableBytes: 12582912 },
          { id: 'large', name: 'Large', mountPoint: '/Synthetic/Large', totalBytes: 33554432, availableBytes: 12582912 }];
        case 'scan_subscription': test.subscriptions++; return { ...snap };
        case 'start_scan': {
          test.starts.push({ root: args.root, focus: args.focus });
          if (test.mode === 'startError') throw 'test start error';
          const epoch = snap.epoch + 1;
          snap = { epoch, root: args.root, running: true, revision: 0, storeRevision: 0 };
          if (test.mode === 'fast') {
            test.finish();
            emit('scan://done', { epoch: epoch - 1, cancelled: true });
          }
          if (test.mode === 'snapshotError') test.finish({ failed: true, cancelled: true }, false);
          if (test.mode === 'slowStart') await new Promise(resolve => test.started = resolve);
          return epoch;
        }
        case 'cancel_scan': test.cancels.push(args.epoch); return;
        case 'analyze_current':
          test.analyses++;
          if (test.mode === 'hold') return new Promise(resolve => test.resolve = resolve);
          if (test.mode === 'missing') throw 'err.noScanYet';
          if (test.mode === 'error') throw 'test analysis error';
          return { findings: test.mode === 'findings'
            ? [{ ...finding, path: snap.root + '/sample.tmp' }] : [] };
        case 'environment_summary': return { apps: [], packageManagers: [], projects: [], hints: [] };
        case 'list_dir_files': return [];
        case 'scan_children': return { children: [], pending: false };
        case 'file_preview':
          if (args.path.endsWith('1.txt')) throw 'err.previewRead';
          return { kind: 'text', name: '2.txt', path: args.path, size: 0, text: '' };
        case 'list_dir_entries': {
          const p = args.path || root;
          if (test.mode === 'large' && p === '/Synthetic/Large') {
            const entries = snap.running ? [] :
              Array.from({ length: 80 }, (_, i) => row('group-' + String(i).padStart(2, '0'), true, p));
            return { path: p, pending: snap.running, entries };
          }
          if (p.endsWith('/group-00')) {
            const offset = args.cursor?.offset ?? 0;
            const count = test.deleted ? 4 : 500;
            return { path: p, summary: { count, bytes: 4096 * count },
              entries: Array.from({ length: Math.min(300, count - offset) }, (_, i) =>
                row('dir-' + String(offset + i).padStart(3, '0'), true, p)),
              cursor: offset + 300 < count ? { offset: offset + 300 } : null };
          }
          if (p.endsWith('/dir-499')) {
            return { path: p, entries: ['1.txt', '2.txt'].map(n => ({ ...row(n, false, p), size: 0 })) };
          }
          if (p.endsWith('/restricted')) {
            if (args.force) test.granted = true;
            return { path: p, rejected: !test.granted, entries: test.granted ? [row('found', false, p)] : [] };
          }
          if (p.endsWith('/Wide601')) {
            const offset = args.cursor?.offset ?? 0;
            const n = Math.min(300, 601 - offset);
            return { path: p, entries: Array.from({ length: n }, (_, i) => row(String(i + offset), false, p)),
              summary: { count: 601, bytes: 601 * 4096 }, cursor: offset + n < 601 ? { offset: offset + n } : null };
          }
          return { path: p, entries: [row('Wide601', true), row('restricted', true),
            row('Folder', true), row('a'), row('b'), row('c')] };
        }
        case 'ai_explain_dir':
          if (test.allowExplain) {
            test.explained = args.path;
            return { summary: '测试目录解读', items: [] };
          }
          test.forbidden.push(name); return [];
        case 'clean_paths': case 'run_cleanup_rule': case 'run_routine':
        case 'set_auto_clean_mode': case 'set_scheduled_cleanup':
          test.forbidden.push(name); return [];
        default: return [];
      }
    }
  };
}

module.exports = { installBridge };
if (require.main === module) (async () => {
  const out = process.argv[2];
  if (out) fs.mkdirSync(out, { recursive: true });
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 832 }, reducedMotion: 'no-preference' });
    page.setDefaultTimeout(4000);
    page.on('pageerror', e => errors.push(e.message));
    await page.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
      return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
    });
    await page.addInitScript(installBridge);
    await page.goto('https://sift.invalid/');
    const act = fn => page.evaluate(fn);
    const click = selector => page.locator(selector).first().click();
    const shot = async (label, animations = 'disabled') => {
      if (out) await page.screenshot({ path: path.join(out, label + '.png'), animations });
      console.log(label, 'OK');
    };
    const status = async (text, label) => {
      await page.locator('.hub-eyebrow').filter({ hasText: text }).waitFor();
      if (label) await shot(label);
    };
    const start = async (mode = '') => {
      await page.evaluate(m => test.mode = m, mode);
      await click('.orbit');
    };
    async function waitForRescanButton() {
      // A locator can be visible during a Svelte fade even at opacity 0.
      // Wait for both the page and the smart panel, including all ancestors.
      await page.waitForFunction(() => {
        const button = document.querySelector('.smart-scroll .scan-state .btn-primary:enabled');
        if (!button || document.hidden || !document.hasFocus()) return false;
        for (let el = button; el; el = el.parentElement) {
          const style = getComputedStyle(el);
          if (+style.opacity !== 1 || style.visibility !== 'visible') return false;
          if (el.getAnimations().some(a => a.playState === 'running' &&
              a.effect.getTiming().iterations !== Infinity)) return false;
        }
        const { left, top, width, height } = button.getBoundingClientRect();
        return width > 0 && height > 0 &&
          button.contains(document.elementFromPoint(left + width / 2, top + height / 2));
      });
    }
    async function checkStaleRescan(root, label, mode) {
      await page.bringToFront();
      await click('.smart-entry');
      const confirm = page.locator('.sp-confirm');
      await page.locator('.sp-confirm:enabled').waitFor();
      const before = await act(() => {
        const { starts, analyses } = test;
        test.trustedRetry = false;
        test.invalidate();
        return { starts: starts.length, analyses };
      });

      const panel = page.locator('.smart-scroll .scan-state');
      const retry = panel.getByRole('button', { name: '重新扫描', exact: true });
      await panel.getByRole('status').filter({ hasText: '文件已变化，结果已过期' }).waitFor();
      assert.equal(await panel.locator('[aria-haspopup=dialog]').count(), 0);
      assert.equal(await page.getByRole('button', { name: '重新扫描', exact: true }).count(), 1);
      await waitForRescanButton();
      assert(await confirm.isDisabled());
      assert.doesNotMatch(await page.locator('.subpage').innerText(), /持续分析中|没有待处理/);
      // Click the disabled control by screen coordinates. Observe two
      // actual subscription polls and ensure no cleanup or automatic restart.
      const box = await confirm.boundingBox();
      await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
      const polls = await act(() => test.subscriptions);
      await page.waitForFunction(n => test.subscriptions >= n + 2, polls);
      assert(await confirm.isDisabled());
      assert.deepEqual(await act(() => [test.starts.length, test.analyses, test.forbidden]),
        [before.starts, before.analyses, []]);
      console.log(label, 'cleanup disabled; two polls without cleanup, scan or analysis');
      await shot(label, 'allow');
      await page.evaluate(m => test.mode = m, mode);
      await retry.evaluate(button => button.addEventListener('click', event => {
        window.test.trustedRetry = event.isTrusted;
      }, { once: true }));
      await retry.click();
      await page.locator('.sp-status .status-progress').filter({ hasText: '扫描中' }).waitFor();
      const result = await page.evaluate(n => ({
        trusted: test.trustedRetry, starts: test.starts.slice(n), forbidden: test.forbidden
      }), before.starts);
      assert.deepEqual(result, { trusted: true, starts: [{ root, focus: root }], forbidden: [] });
      console.log(label, 'manual rescan', JSON.stringify(result));
      await shot(label + '-rescan', 'allow');
    }

    async function checkFailure(title, label) {
      await page.locator('[aria-live=assertive]').last().waitFor({ state: 'hidden', timeout: 7000 });
      await click('.smart-entry');
      const sheet = page.locator('.smart-sheet');
      await sheet.getByRole('status').filter({ hasText: title }).waitFor();
      assert.equal((await sheet.innerText()).split(title).length - 1, 1);
      assert.equal(await sheet.getByRole('button', { name: '重新扫描' }).count(), 1);
      assert(await page.locator('.sp-confirm').isDisabled());
      await waitForRescanButton();
      await shot(label, 'allow');
      await click('.sp-back');
    }

    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    await status('点击启动', 'idle');
    await start('slowStart');
    await click('.hub-cta');
    await status('正在停止', 'cancelling');
    await act(() => test.started());
    await page.waitForFunction(() => test.cancels[0] === 1);
    await act(() => test.finish({ cancelled: true, progress: { ...test.progress, files: 12, dirs: 3, bytes: 49152 } }));
    await status('已停止', 'stopped');
    await checkFailure('扫描已停止', 'smart-stopped');
    assert.equal(await act(() => test.analyses), 0);
    await start('fast');
    await status('暂无整理建议', 'fast');
    assert.match(await page.locator('.hub-stats').innerText(), /120,080/);
    await start('hold');
    await act(() => {
      test.batch({ progress: { ...test.progress, files: 49688, dirs: 16617, percent: 41 } });
      test.batch({ progress: { ...test.progress, files: 666 } }, 2);
      test.emit('scan://done', { epoch: 2, failed: true });
    });
    await status('正在扫描', 'scanning');
    assert.match(await page.locator('.hub-stats').innerText(), /49,688/);
    await act(() => test.finish());
    await status('正在分析', 'analyzing');
    assert.match(await page.locator('.browse-entry .card-title').innerText(), /磁盘浏览/);
    const scanDuration = await page.locator('time').innerText();
    await page.waitForTimeout(1150);
    assert.equal(await page.locator('time').innerText(), scanDuration);
    await act(() => test.resolve({ findings: [] }));
    await status('暂无整理建议');
    await start('findings');
    await act(() => test.finish());
    await status('有整理建议', 'suggestions');
    await checkStaleRescan('/Synthetic/Small', 'stale', 'hold');
    await act(() => test.finish());
    await page.waitForFunction(() => test.analyses === 4);
    await act(() => { test.invalidate(); test.resolve({ findings: [test.finding] }); });
    await page.locator('.scan-state').filter({hasText:'文件已变化'}).waitFor();
    assert(await page.locator('.sp-confirm').isDisabled());
    await click('.sp-back');
    await status('文件已变化');
    await start('missing');
    await act(() => test.finish());
    await status('尚未分析', 'not-analyzed');
    await checkFailure('尚未分析', 'smart-pending');
    await start('error');
    await act(() => test.finish());
    await status('分析失败', 'analysis-error');
    await checkFailure('分析失败', 'smart-analysis-error');
    await start('snapshotError');
    await status('扫描失败', 'failure');
    await checkFailure('扫描失败', 'smart-failed');
    await start('startError');
    await status('扫描失败');
    await page.locator('[aria-live=assertive]').last().waitFor({ state: 'hidden', timeout: 7000 });
    await start();
    await act(() => test.finish({ progress: { ...test.progress, denied: 1 } }));
    await status('部分结果');
    await click('.drawer-tab');
    await page.locator('.drawer .ro-foot').first().waitFor();
    await page.keyboard.press('Escape');
    await click('.smart-entry');
    await click('.smart-scroll .scan-state .btn-primary');
    await click('.sp-back');
    await act(() => {
      test.batch({ permissions: [{ id: 'x', path: '/Synthetic/Small/restricted', name: 'restricted', tcc: false }] });
      test.finish({ progress: { ...test.progress, awaiting: 1 } });
    });
    await page.locator('.drawer-tab').waitFor();
    await status('部分结果', 'denied-home');
    await click('.browse-entry');
    const meta = page.locator('.fx-folder-meta');
    await meta.filter({ hasText: '6 项' }).waitFor();
    assert.equal(await page.locator('.fx > .notice, .fx-main-head, .fx-bar .scan-volume').count(), 0);
    assert.equal(await page.locator('.fx-bar > .fx-ai').innerText(), 'AI 解读');
    assert.equal(await page.locator('.fx-files + .fx-folder-meta').count(), 1);
    await shot('mixed');
    await act(() => test.allowExplain = true);
    await click('.fx-bar > .fx-ai');
    await page.locator('.fx-purpose').filter({ hasText: '测试目录解读' }).waitFor();
    assert.equal(await act(() => test.explained), '/Synthetic/Small');
    await act(() => test.allowExplain = false);
    await click('.fx-file[title$="/restricted"]');
    await page.getByText(/无权读取此目录/).waitFor();
    assert.doesNotMatch(await page.locator('.fx').innerText(), /0 项|AI 解读|没有可整理/);
    await shot('denied');
    assert.equal(await page.locator('.fx-unavailable button').count(), 2);
    await click('.fx-retry');
    await meta.filter({ hasText: '1 项' }).waitFor();
    await click('.fx-seg-first');
    await click('.fx-file[title$="/Wide601"]');
    await meta.filter({ hasText: '601 项' }).waitFor();
    await click('.fx-more');
    await click('.fx-more');
    assert.equal(await page.locator('.fx-file').count(), 601);
    assert.match(await meta.innerText(), /601 项/);
    const footerY = await meta.evaluate(el => el.getBoundingClientRect().top);
    await page.locator('.fx-files').evaluate(el => el.scrollTop = el.scrollHeight);
    assert.equal(await meta.evaluate(el => el.getBoundingClientRect().top), footerY);
    await shot('paged');
    await act(() => test.mode = 'large');
    await click('.fx-bar [aria-haspopup=menu]');
    const beforeSwitch = await act(() => test.starts.length);
    await page.getByRole('menuitemradio', { name: /Large/ }).click();
    await meta.filter({ hasText: '80 项' }).waitFor();
    assert.equal(await act(() => test.starts.length), beforeSwitch);
    await click('.fx-bar [aria-haspopup=menu]');
    await click('[role=menu] .scan-volume');
    await page.locator('#scan-question').filter({hasText:'/Synthetic/Large'}).waitFor();
    assert.equal(await act(() => test.starts.length), beforeSwitch);
    await click('dialog[open] .btn-primary');
    await page.waitForFunction(n => test.starts.length === n + 1, beforeSwitch);
    await act(() => test.batch({ progress: { ...test.progress, percent: 10.992739702103242 } }));
    await meta.filter({ hasText: '正在读取' }).waitFor();
    assert.doesNotMatch(await page.locator('.fx').innerText(), /0 项|没有可整理/);
    assert.match(await page.locator('.sp-status').innerText(), /11%/);
    await shot('reading');
    await act(() => {
      const root = '/Synthetic/Large';
      test.batch({ discovered: [
        { id: 'root', parentId: null, path: root, isDir: true, pending: true, size: 0 },
        { id: 'group', parentId: 'root', path: root + '/group-00', isDir: true, pending: true, size: 0 }
      ] });
    });
    const group = '.fx-file[title$="/group-00"]';
    await page.locator(group).waitFor();
    await shot('streamed');
    await act(() => test.finish());
    await meta.filter({ hasText: '80 项' }).waitFor();
    await click(group);
    await click('.fx-more');
    const list = page.locator('.fx-files');
    const bottom = await list.evaluate(el => { el.scrollTop = el.scrollHeight; return el.scrollTop; });
    assert(bottom > 10000);
    const leaf = '.fx-file[title$="/dir-499"]';
    const back = '.fx-seg[title$="/group-00"]';
    await click(leaf);
    await click('.fx-file[title$="/1.txt"]');
    await page.locator('.fx-preview').filter({ hasText: '无法读取' }).waitFor();
    await click('.fx-preview-close');
    await click('.fx-file[title$="/2.txt"]');
    await page.locator('.fx-preview').filter({ hasText: '空文件 · 0 B' }).waitFor();
    await shot('empty-file');
    await click('.fx-preview-close');
    await click(back);
    await page.locator(leaf).waitFor();
    assert.equal(await page.locator('.fx-file').count(), 500);
    assert(Math.abs(await list.evaluate(el => el.scrollTop) - bottom) < 2);
    await shot('restored');
    await click(leaf);
    await act(() => test.deleted = true);
    await click(back);
    await meta.filter({ hasText: '4 项' }).waitFor();
    assert.equal(await page.locator('.fx-file').count(), 4);
    assert.equal(await list.evaluate(el => el.scrollTop), 0);
    await shot('deleted');
    await click('.sp-back');
    await page.locator('.hub-scope[title="/Synthetic/Large"]').waitFor();
    await shot('actual-scope');
    await start();
    await act(() => test.batch({ progress: { ...test.progress, percent: 99.91 } }));
    assert.match(await page.locator('.hub-total').innerText(), /99/);
    await click('.hub-cta');
    await status('正在停止');
    await act(() => test.finish({ cancelled: true }));
    await status('已停止');
    await start('fast');
    await status('暂无整理建议');
    assert.equal(await act(() => test.cancels.length), 2);
    // Changing volumes makes a fallback to the default disk observable.
    await start('findings');
    await act(() => test.finish());
    await status('有整理建议');
    await checkStaleRescan('/Synthetic/Large', 'stale-large', '');
    await act(() => test.finish());
    await page.locator('.smart-scroll .panel-empty').filter({ hasText: '暂无整理建议' }).waitFor();
    // Edits from the walk may land while the analysis request is still in
    // flight. Neither a sibling edit nor a root size update retires a result.
    await click('.sp-back');
    await start('hold');
    await act(() => test.finish());
    await status('正在分析');
    await act(() => {
      test.change('/Synthetic/Large/unrelated');
      test.change('/Synthetic/Large/log', false);
      test.resolve({changedDirs:['/Synthetic/Large/log'], findings: ['log','logs','other'].map(name => ({
        ...test.finding, name, id:name, path:'/Synthetic/Large/'+name, isDir:true
      }))});
    });
    await status('有整理建议');
    await click('.smart-entry');
    await page.locator('.sp-confirm:enabled').waitFor();
    const checks = page.locator('.check-box');
    assert.equal(await checks.count(), 3);
    assert(await checks.nth(0).isDisabled());
    assert.equal(await checks.nth(1).getAttribute('aria-checked'), 'true');
    assert.equal(await checks.nth(2).getAttribute('aria-checked'), 'true');
    await act(() => test.change('/Synthetic/Large/logs/deep'));
    await page.locator('.sp-confirm:enabled').waitFor();
    assert(await checks.nth(1).isDisabled());
    assert.equal(await checks.nth(1).getAttribute('aria-checked'), 'false');
    assert(await page.locator('.sp-confirm').isEnabled());
    assert.equal(await page.locator('.change-notice').count(), 0);
    await shot('scoped-changes');
    // Recover a missed edit through the periodic subscription.
    await act(() => test.change('/Synthetic/Large/other/sub', false));
    await page.locator('.sp-confirm:disabled').waitFor();
    assert.equal(await page.locator('.check-box:disabled').count(), 3);
    await click('.sp-back');
    await start('findings');
    await act(() => test.finish());
    await status('有整理建议');
    await click('.smart-entry');
    await page.locator('.sp-confirm:enabled').waitFor();
    await act(() => test.change('/Synthetic/Large/background'));
    assert(await page.locator('.sp-confirm').isEnabled());
    assert.equal(await page.locator('.ai-badge.caution').count(), 0);
    assert.deepEqual(await act(() => test.forbidden), []);
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
    if (errors.length) console.error(errors);
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
