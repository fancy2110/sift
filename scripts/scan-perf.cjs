// pnpm build && NODE_PATH=<playwright-core>/node_modules node scripts/scan-perf.cjs
// Pass [dist directory] [output directory] --record to profile older builds.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');
const [dist = 'dist', out = 'target/scan-perf'] = process.argv.slice(2);
const record = process.argv.includes('--record');
fs.mkdirSync(out, { recursive: true });

function fixture() {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  window.__TAURI_INTERNALS__.invoke = async (cmd, args) =>
    cmd === 'list_dir_entries' ? { path: args.path || root, pending: true, entries: [] } : invoke(cmd, args);
  test.seed = () => {
    const discovered = Array.from({ length: 12009 }, (_, i) => ({
      id: 'i' + i, parentId: i ? 'i0' : null, path: i ? root + '/' + i : root,
      isDir: true, size: 0, pending: true, status: 'ok'
    }));
    for (let i = 0; i < discovered.length; i += 2000) {
      test.batch({ discovered: discovered.slice(i, i + 2000) });
    }
  };
  // Keep updates arriving during the Playwright input and navigation probes.
  test.live = () => {
    let size = 0;
    test.timer = setInterval(() => test.batch({
      progress: { ...test.progress, files: 120000, percent: 80 },
      sized: [{ path: root + '/1', size: ++size, pending: false, status: 'ok', quality: 'exact' }]
    }), 64);
  };
  test.observe = () => {
    const data = test.data = { frames: [], tasks: [], batches: [], rotations: 0, mutations: 0 };
    const observer = new PerformanceObserver(list => {
      for (const e of list.getEntries()) data.tasks.push([e.startTime, e.duration]);
    });
    observer.observe({ type: 'longtask' });
    const dom = new MutationObserver(records => {
      data.mutations += records.length;
      for (const r of records) if (r.attributeName === 'transform') data.rotations++;
    });
    dom.observe(document.body, { subtree: true, attributes: true, childList: true, characterData: true });
    let frame;
    function sample(t) {
      data.frames.push(t);
      frame = requestAnimationFrame(sample);
    }
    frame = requestAnimationFrame(sample);
    test.end = () => {
      cancelAnimationFrame(frame);
      observer.disconnect();
      dom.disconnect();
      return data;
    };
  };
  test.stream = mode => new Promise(resolve => {
    const data = test.data;
    data.start = performance.now();
    let n = 0;
    const timer = setInterval(() => {
      n++;
      const progress = { ...test.progress, percent: n * 2, files: n * 3000 };
      const sized = mode === 'sizes' ? [{ path: root + '/' + n, size: n * 1024,
        pending: false, status: 'ok', quality: 'exact' }] : [];
      const start = performance.now();
      if (mode !== 'spin') test.batch({ progress, sized });
      data.batches.push([start, performance.now() - start]);
      if (n === 40) {
        clearInterval(timer);
        data.elapsed = performance.now() - data.start;
        resolve();
      }
    }, 64);
  });
}

const max = a => Math.max(0, ...a);
async function measure(page, cdp, name, mode) {
  const metrics = async () => Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics
    .map(m => [m.name, m.value]));
  const before = await metrics();
  await page.evaluate(() => test.observe());
  await page.evaluate(m => test.stream(m), mode);
  await page.waitForTimeout(100);
  const data = await page.evaluate(() => test.end());
  const after = await metrics();
  const gaps = data.frames.slice(1).map((t, i) => t - data.frames[i]).sort((a,b) => a-b);
  const ms = k => Math.round(1000 * (after[k] - before[k]));
  const summary = {
    elapsed: Math.round(data.elapsed), busy: ms('TaskDuration'), script: ms('ScriptDuration'),
    layout: ms('LayoutDuration'), style: ms('RecalcStyleDuration'),
    tasks: data.tasks.length, longest: max(data.tasks.map(t => t[1])),
    gap95: Math.round(gaps[Math.floor(.95 * gaps.length)]), gapMax: Math.round(max(gaps)),
    over33: gaps.filter(g => g > 33.4).length, rotations: data.rotations, mutations: data.mutations,
    callbackMax: Math.ceil(max(data.batches.map(b => b[1])))
  };
  console.log(name, JSON.stringify(summary));
  fs.writeFileSync(path.join(out, name + '.json'), JSON.stringify({summary, before, after, data}));
  return summary;
}

(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  console.log(browser.version());
  const errors = [], results = {}, interactions = {};
  try {
    for (const view of ['home', 'explorer', 'folders']) {
      const page = await browser.newPage({viewport:{width:1280,height:832}, reducedMotion:'no-preference'});
      page.setDefaultTimeout(10000);
      page.on('pageerror', e => errors.push(e.message));
      await page.route('**/*', route => {
        const url = new URL(route.request().url());
        if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
        return route.fulfill({path:path.join(dist, url.pathname === '/' ? 'index.html' : url.pathname)});
      });
      await page.addInitScript('(' + installBridge + ')();(' + fixture + ')()');
      await page.goto('https://sift.invalid/');
      await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
      if (view === 'folders' && record && !await page.locator('.orbit').count()) break;
      const cdp = await page.context().newCDPSession(page);
      await cdp.send('Performance.enable');
      if (view === 'home') results['home-idle'] = await measure(page, cdp, 'home-idle', 'spin');
      await page.locator('.hub-cta').first().click();
      await page.waitForFunction(() => test.starts.length === 1);
      const times = interactions[view] = {};
      async function time(key, action) {
        const start = performance.now();
        await action();
        await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        times[key] = Math.round(performance.now() - start);
      }
      await time('seed', () => page.evaluate(() => test.seed()));
      if (view !== 'home') {
        await page.evaluate(() => test.live());
        await time('open', async () => {
          await page.locator('.hub-card').nth(view === 'folders' ? 0 : 2).click();
          await page.locator(view === 'folders' ? '.folder' : '.fx-file').first().waitFor();
        });
        await page.evaluate(() => clearInterval(test.timer));
      }
      await page.waitForTimeout(1100);
      for (const mode of view === 'home' ? ['spin','progress'] : ['progress','sizes']) {
        const name = view + '-' + mode;
        results[name] = await measure(page, cdp, name, mode);
      }
      if (view !== 'home') {
        const rows = page.locator(view === 'folders' ? '.folder' : '.fx-file');
        assert.equal(await rows.first().getAttribute('title'), '/Synthetic/Small/40');
        if (!record) assert.equal(await rows.count(), 300);
        await page.evaluate(() => test.live());
        const selector = view === 'folders' ? '.smart-scroll' : '.fx-files';
        await page.mouse.move(550, 560);
        await time('scroll', async () => {
          await page.mouse.wheel(0, 400);
          await page.waitForFunction(s => document.querySelector(s).scrollTop > 0, selector);
        });
        if (!record && view === 'folders') {
          // Return to a trigger below the initial streamed viewport.
          const trigger = rows.nth(180);
          const path = await trigger.getAttribute('title');
          await trigger.click();
          await page.locator('.return-source').click();
          await page.waitForFunction(p => document.activeElement.title === p, path, {timeout:2000});
          await page.locator('.sheet > .btn').click();
          assert.equal(await rows.count(), 600);
        }
        await time('back', () => page.locator('.sp-back').click());
      }
      assert.equal(await page.locator('.hub-total').textContent(), '80%');
      if (view === 'explorer') {
        await page.locator('.hub-cta').first().focus();
        await time('stop', async () => {
          await page.keyboard.press('Space');
          await page.waitForFunction(() => test.cancels.length === 1);
        });
        await page.evaluate(() => {
          clearInterval(test.timer);
          test.finish({cancelled:true});
        });
      } else {
        await page.evaluate(() => {
          clearInterval(test.timer);
          test.finish();
        });
        await page.waitForFunction(() => test.analyses === 1);
        assert.match(await page.locator('.hub-stats').innerText(), /120,080/);
        if (!record) assert.equal(await page.locator('.hub-total').textContent(), '100%');
      }
      console.log(view, times);
      fs.writeFileSync(path.join(out, view + '.json'), JSON.stringify(times));
      await page.close();
    }
    assert.deepEqual(errors, []);
    if (record) return;
    for (const [name, r] of Object.entries(results)) {
      assert.equal(r.rotations, 0, name + ' per-frame SVG writes');
      assert(r.tasks <= 1 && r.longest < 100, name + ' long tasks');
      assert(r.gap95 <= 34 && r.gapMax <= 100, name + ' frame budget');
      assert(r.elapsed <= 2800, name + ' delivery budget');
      assert(r.busy <= (name.endsWith('sizes') ? 800 : 250), name + ' main thread');
      if (!name.endsWith('sizes')) assert(r.mutations < 200, name + ' invalidated rows');
    }
    for (const [view, times] of Object.entries(interactions)) {
      for (const [key, ms] of Object.entries(times)) {
        assert(ms < (key === 'open' ? 500 : 200), view + ' ' + key + ' latency');
      }
    }
  } finally {
    await browser.close();
  }
})();
