// pnpm build && NODE_PATH=<playwright-core>/node_modules node scripts/quick-view.cjs [screens]
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');
const fs = require('node:fs');
const path = require('node:path');

function installQuick(language) {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const base = '/Synthetic/Small/home/';
  const roots = ['Downloads', 'Desktop', 'Library/Caches'].map(name => base + name);
  Object.assign(test, { calls: [], closes: [], choices: [], next: 2 ** 52, roots });
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    switch (name) {
      case 'get_language': return language;
      case 'plugin:dialog|open':
        if (!args.options.directory || args.options.multiple) throw Error('expected single folder');
        return test.choices.shift() ?? null;
      case 'quick_locations': return roots;
      case 'begin_quick_view': return ++test.next;
      case 'close_quick_view': test.closes.push(args.epoch); return;
      case 'measure_folder': {
        test.calls.push(args);
        const {root} = args;
        if (root.endsWith('hold')) await new Promise(resolve => test.resume = resolve);
        if (root.endsWith('failure')) throw 'failed';
        if (root.endsWith('private')) throw 'denied';
        const missing = root.endsWith('Desktop');
        return { ...args, purpose: 'preview', measuredAt: Date.now(), files: 7, matches: 1,
          revision: root.endsWith('wrong') ? 900 : args.revision,
          bytes: root.endsWith('empty') ? 0 : root.endsWith('Downloads') ? 2097152 : 4194304,
          denied: missing ? 1 : 0, awaiting: root.endsWith('Caches') ? 1 : 0,
          skipped: root.endsWith('partial') ? 1 : 0 };
      }
      default: return invoke(name,args);
    }
  };
}

(async () => {
  const out = process.argv[2];
  if (out) fs.mkdirSync(out, { recursive: true });
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  async function setup(locale) {
    const p = await browser.newPage({viewport:{width:980,height:640}, reducedMotion:'reduce'});
    p.setDefaultTimeout(4500);
    p.on('pageerror', e => errors.push(e.message));
    await p.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
      return route.fulfill({ path: (process.env.SIFT_DIST || 'dist') + (url.pathname === '/' ? '/index.html' : url.pathname) });
    });
    await p.addInitScript(installBridge);
    await p.addInitScript(installQuick, locale);
    await p.goto('https://sift.invalid/');
    await p.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    return p;
  }
  const shot = async (page, label) => {
    if (out) await page.screenshot({path:path.join(out,label+'.png')});
  };
  const layout = async (page, tag) => {
    const issues = await page.evaluate(() => {
      const selectors = '.quick-actions button, .quick-view, .quick-view button, .entry, .entry > *, .notice, .toolbar, .hub-cards';
      const bad = [...document.querySelectorAll(selectors)].filter(el => {
        const r = el.getBoundingClientRect();
        return el.scrollWidth > el.clientWidth + 1 || r.right > innerWidth + 1 || r.left < -1 ||
          (!el.closest('.locations') && (r.bottom > innerHeight+1 || r.top < -1));
      }).map(el => [el.className,el.textContent.slice(0,45)]);
      if (/\b(quick|routines|home|explorer|common)\.[a-zA-Z]/.test(document.body.innerText)) bad.push('translation');
      return bad;
    });
    assert.deepEqual(issues, [],tag);
    await shot(page,tag);
  };
  try {
    const p = await setup('zh');
    const q = p.locator('.quick-view');
    const btn = name => q.locator('.'+name);
    const pick = async name => {
      await p.evaluate(name => test.choices.push('/Synthetic/Large/'+name), name);
      await btn('add').click();
      await q.locator('label').filter({hasText:'/Synthetic/Large/'+name}).locator('input:checked').waitFor();
    };
    await p.locator('.orbit').click();
    await p.evaluate(() => {test.mode='findings';test.finish();});
    await p.locator('.suggestions').waitFor();
    const before = await p.locator('.hub-stats').innerText();
    await p.locator('.quick-open').press('Enter');
    await q.locator('input').first().waitFor();
    assert.equal(await q.locator('input:checked').count(),0);
    assert(await btn('measure').isDisabled());
    assert(await p.evaluate(() => document.activeElement.closest('dialog')?.classList.contains('quick-view')));
    await q.locator('input').first().press('Space');
    await btn('measure').press('Enter');
    await btn('edit').waitFor();
    assert.deepEqual(await q.locator('.size').allTextContents(),['2.0 MB','—','—']);
    assert.equal(await q.locator('[data-status=unknown]').count(),2);
    assert.match(await q.innerText(),/只读，不能清理或加入复核/);
    assert.match(await q.innerText(),/其他位置未扫描/);
    assert.equal(await q.locator('.gauge,svg circle[pathLength],.suggestions,.clean,.review').count(),0);
    assert.equal(await q.getByRole('button',{name:/清理|删除/}).count(),0);
    await btn('edit').click();
    await p.waitForFunction(() => document.activeElement.matches('.quick-view input'));
    await pick('hold');
    await btn('measure').click();
    await p.waitForFunction(() => test.resume && document.activeElement.matches('.stop'));
    const old = await p.evaluate(() => test.next);
    await btn('stop').press('Enter');
    await q.locator('[data-status=stopped]').waitFor();
    await p.waitForFunction(old=>test.closes.includes(old), old);
    await btn('edit').click();
    await q.locator('input').first().uncheck();
    await btn('measure').click();
    await btn('edit').waitFor();
    await p.evaluate(() => test.resume());
    await p.waitForFunction(() => document.activeElement.matches('.edit'));
    assert.deepEqual(await q.locator('.size').allTextContents(),['—','2.0 MB','—','—']);
    assert.deepEqual(await p.evaluate(() => test.calls.map(r=>r.root.split('/').at(-1))),['Downloads','hold','Downloads']);
    await p.keyboard.press('Escape');
    await q.waitFor({state:'detached'});
    assert.equal(await p.locator('.hub-stats').innerText(),before);
    assert(await p.locator('.quick-open').evaluate(el=>el===document.activeElement));
    await p.locator('.quick-pick').click(); // cancel native panel
    await p.waitForFunction(() => test.next >= 2**52+3 && !document.querySelector('.quick-view'));
    // Leave during a live read, then release the obsolete response only
    // after reopening on a different root.
    await p.evaluate(()=>{ test.resume = null; test.choices.push('/Synthetic/Large/hold'); });
    await p.locator('.quick-pick').click();
    await btn('measure').click();
    await p.waitForFunction(()=>!!test.resume);
    const abandoned = await p.evaluate(()=>test.next);
    await p.keyboard.press('Escape');
    await p.waitForFunction(epoch=>test.closes.includes(epoch), abandoned);
    await p.evaluate(()=>test.choices.push('/Synthetic/Large/empty'));
    await p.locator('.quick-pick').click();
    await q.locator('input:checked').waitFor();
    await p.evaluate(()=>test.resume());
    assert.doesNotMatch(await q.innerText(),/Large\/hold/);
    for (const name of ['failure','wrong','private','partial']) await pick(name);
    await btn('measure').click();
    await btn('edit').waitFor();
    assert.equal(await q.locator('[data-status=failed]').count(),2);
    assert.equal(await q.locator('[data-status=denied]').count(),1);
    assert.equal(await q.locator('[data-status=partial]').count(),1);
    assert.equal(await q.locator('[data-status=measured] .size').innerText(),'0 B');
    await shot(p,'edge-cases');
    assert.equal(await btn('full').getAttribute('title'),'/Synthetic/Large');
    assert.deepEqual(await p.evaluate(()=>[test.starts.length,test.analyses,test.forbidden,test.cancels]),[1,1,[],[]]);
    await btn('full').click();
    await p.locator('dialog[open] #scan-question').waitFor();
    await p.locator('dialog[open] .btn-primary').click();
    await p.waitForFunction(()=>test.starts.length===2);
    assert.deepEqual(await p.evaluate(()=>test.starts[1]),{root:'/Synthetic/Large',focus:'/Synthetic/Large'});
    await p.close();

    const tray = await setup('en');
    await tray.evaluate(() => test.choices.push('/Synthetic/Large/hold'));
    await tray.locator('.quick-pick').click();
    await tray.locator('.quick-view .measure').click();
    await tray.waitForFunction(() => !!test.resume);
    await tray.evaluate(async () => {
      // Simulate an externally installed formal scan (e.g. a tray click).
      const root = '/Synthetic/Small';
      const epoch = await window.__TAURI_INTERNALS__.invoke('start_scan', {root,focus:root});
      test.emit('scan://started',epoch);
    });
    await tray.locator('.quick-view').waitFor({state:'detached'});
    await tray.waitForFunction(() => test.closes.length===1);
    await tray.evaluate(() => {test.resume();test.finish();});
    await tray.waitForFunction(() => test.analyses===1);
    assert.deepEqual(await tray.evaluate(()=>[test.cancels,test.forbidden,test.starts.length]),[[],[],1]);
    await tray.close();
    console.log('external scan handoff and discarded late preview OK');
    console.log('read only, native picker, failures, stop, stale reply, formal restoration and full scan OK');

    for (const locale of ['zh','zh-TW','en','hi','id','ja','ko','ru']) {
      const page = await setup(locale);
      const panel = page.locator('.quick-view');
      for (const [width,height] of [[980,640],[1280,832]]) for (const colorScheme of ['light','dark']) {
        await page.setViewportSize({width,height});
        await page.emulateMedia({colorScheme});
        const tag = locale+'-'+width+'-'+colorScheme;
        if (locale==='zh') await shot(page,tag+'-home');
        await page.locator('.quick-open').click();
        await panel.locator('input').first().waitFor();
        for (const input of await panel.locator('input').all()) await input.check();
        await page.evaluate(()=>test.choices.push('/Synthetic/Large/'+ 'very-long-name-'.repeat(8)));
        await panel.locator('.add').click();
        await page.waitForFunction(()=>document.querySelectorAll('.entry input:checked').length===4);
        await layout(page,tag+'-selection');
        await panel.locator('.measure').click();
        await panel.locator('.edit').waitFor();
        assert.equal(await panel.locator('[data-status=waiting]').count(),1);
        assert.equal(await panel.locator('[data-status=denied]').count(),1);
        assert.deepEqual(await panel.locator('.size').allTextContents(),['4.0 MB','2.0 MB','—','—']);
        assert.equal(await panel.locator('.full').count(),2);
        assert.doesNotMatch(await panel.innerText(),/6\.0 MB|%/);
        await layout(page,tag+'-results');
        await panel.locator('.cancel').click();
        await panel.waitFor({state:'detached'});
        console.log(tag,'OK');
      }
      assert.deepEqual(await page.evaluate(()=>[test.starts,test.analyses,test.forbidden]),[[],0,[]]);
      await page.close();
    }
    assert.deepEqual(errors,[]);
  } finally {await browser.close();}
})().catch(e=>{console.error(e); process.exitCode=1;});
