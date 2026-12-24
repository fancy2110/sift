// pnpm build && NODE_PATH=... node scripts/scan-trace.cjs [trace] [dist] [out] [--record]
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium, webkit } = require('playwright-core');
const useWebKit = process.argv.includes('--webkit');
const { installBridge } = require('./scan-feedback.cjs');
const [trace = 'target/scan-trace.json', dist = 'dist', out = 'target/replay'] = process.argv.slice(2).filter(arg => !arg.startsWith('--'));
const record = process.argv.includes('--record');
const data = JSON.parse(fs.readFileSync(trace));
const batches = data.events.filter(e => e[1] === 'scan://batch');
const payloads = batches.map(e => JSON.parse(e[2]));
const sum = a => a.reduce((a,b) => a+b, 0);
const max = a => Math.max(0, ...a);
const bytes = rows => sum(rows.map(row => Buffer.byteLength(row[2])));
const gaps = rows => rows.slice(1).map((row,i) => row[0]-rows[i][0]);
const done = JSON.parse(data.events.at(-1)[2]);
assert.equal(done.progress.files, 130003);
assert.equal(done.progress.dirs, 30002);
assert(!done.cancelled && !done.failed);
assert.equal(done.progress.bytes,862076928);
assert.equal(data.analysis.findings.length,63);
const sizes = new Map();
for (const p of payloads) {
  for (const node of [...p.discovered,...p.sized]) {
    if (node.path && node.path !== data.root && node.size != null) sizes.set(node.path,node.size);
  }
}
const largest = max([...sizes.values()]);
const firstProgress = batches.find((_,i) => payloads[i].progress)[0]/1000;
console.log({batches:batches.length, bytes:bytes(batches), maxBytes:max(batches.map(e=>e[2].length)),
  intervalMinUs:Math.min(...gaps(batches)), preempt64:gaps(batches).filter(t=>t<64000).length,
  discovered:sum(payloads.map(p=>p.discovered.length)), sized:sum(payloads.map(p=>p.sized.length)),
  permissions:sum(payloads.map(p=>p.permissions.length)), progress:payloads.filter(p=>p.progress).length,
  pages:data.pages.length, pageBytes:bytes(data.pages), findings:data.analysis.findings.length,
  dispatch:data.dispatch, returned:data.returned, polls:data.polls, doneUs:data.events.at(-1)[0]});

function replay({root, view}) {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const now = () => performance.now();
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  const d = test.d = {frames:[], tasks:[], loaf:[], batches:[], mutations:0, pages:0, pageMs:0};
  const elapsed = () => now() - d.start;
  function begin() {
    d.start = now();
    const frame = () => {
      d.frames.push(elapsed());
      if (!d.end) requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
    const changes = new MutationObserver(records => d.mutations += records.length);
    changes.observe(document.body,{subtree:true,childList:true,attributes:true,characterData:true});
    d.supported = PerformanceObserver.supportedEntryTypes;
    for (const [type,key] of [['longtask','tasks'],['long-animation-frame','loaf']]) {
      if (!PerformanceObserver.supportedEntryTypes.includes(type)) continue;
      new PerformanceObserver(list => {
        for (const e of list.getEntries()) d[key].push([e.startTime-d.start,e.duration,e.toJSON()]);
      }).observe({type});
    }
  }
  window.addEventListener('click', e => {
    if (!d.start && e.target.closest('.orbit')) begin();
  }, true);
  window.addEventListener('click', () => {
    if (d.start && d.clickMs == null) d.clickMs = elapsed();
  });
  test.load = async () => {
    const raw = await (await fetch('/trace.json')).json();
    const pages = {list_dir_files:[],scan_children:[]};
    for (const [name,us,json] of raw.pages) pages[name].push([us,json]);
    test.trace = {...raw, pages};
  };
  function deliver(time,name,json) {
    const start = now();
    // Tauri emit_js_script injects a JS literal. The server parses and
    // re-serializes each payload as JSON before it reaches this fixture.
    const payload = Function('return (' + json + ')')();
    const parsed = now();
    if (name === 'scan://done') {
      d.done = elapsed();
      const rows = document.querySelectorAll(view === 'folders' ? '.folder' : '.fx-file');
      d.hidden = document.querySelectorAll(view === 'folders' ? '.fx-file' : '.folder').length;
      d.top = rows[0]?.title;
      d.rows = rows.length;
      d.icon = rows[0]?.querySelector('svg')?.getBBox().width;
      test.finish(payload);
    } else {
      if (payload.progress) d.progress ??= elapsed();
      test.emit(name,payload);
    }
    const end = now();
    queueMicrotask(() => d.batches.push({at:start-d.start, lag:start-d.start-time/1000,
      parse:parsed-start, handler:end-parsed, flush:now()-end}));
  }
  window.__TAURI_INTERNALS__.invoke = async (cmd,args) => {
    if (cmd === 'list_volumes') return [{id:'local',name:'Local',mountPoint:root,
      totalBytes:2e12, availableBytes:8e11}];
    const t = test.trace;
    if (cmd === 'list_dir_entries') {
      const [us,json] = t.listings[d.done ? 1 : 0];
      await wait(us/1000);
      return JSON.parse(json);
    }
    if (cmd === 'scan_subscription' && d.done) {
      d.polled = true;
      return JSON.parse(t.polls.at(-1)[3]);
    }
    if (cmd === 'start_scan') {
      d.invoke = elapsed();
      const epoch = await invoke(cmd,args);
      for (const e of t.events) setTimeout(()=>deliver(...e), e[0]/1000 - elapsed());
      if (view === 'folders' || view === 'explorer') setTimeout(() => {
        d.open = elapsed();
        document.querySelectorAll('.hub-card')[view === 'folders' ? 0 : 2].click();
        const probe = () => {
          if (document.querySelector(view === 'folders' ? '.folder' : '.fx-file')) d.openMs = elapsed()-d.open;
          else if (!d.done) requestAnimationFrame(probe);
        };
        requestAnimationFrame(probe);
      }, 200);
      await wait(t.returned/1000);
      d.returned = elapsed();
      return epoch;
    }
    if (cmd === 'list_dir_files' || cmd === 'scan_children') {
      const [us,json] = t.pages[cmd][(args.cursor?.offset ?? 0)/300];
      if (us >= 1000) await wait(us/1000);
      else await new Promise(resolve => {
        const c = new MessageChannel();
        c.port1.onmessage = () => {c.port1.close();c.port2.close();resolve();};
        c.port2.postMessage(null);
      });
      const start = now();
      const page = JSON.parse(json);
      d.pages++;
      d.pageMs += now()-start;
      return page;
    }
    if (cmd === 'analyze_current') {
      await wait(t.analysisUs/1000);
      d.analysis = elapsed();
      return t.analysis;
    }
    if (cmd === 'routine_suggestions' && d.analysis) d.ready = elapsed();
    return invoke(cmd,args);
  };
}

(async()=>{
  fs.mkdirSync(out,{recursive:true});
  for (const e of data.events) e[2] = JSON.stringify(JSON.parse(e[2]));
  const body = JSON.stringify(data);
  const browser = useWebKit ? await webkit.launch({headless:true}) : await chromium.launch({channel:'chrome',headless:true});
  console.log(browser.version());
  try {
    for (const view of ['home','folders','explorer','stop']) {
      const page = await browser.newPage({viewport:{width:1280,height:832}});
      const errors = [];
      page.on('pageerror',e=>errors.push(e.message));
      await page.route('**/*', route => {
        const url = new URL(route.request().url());
        if (url.host !== 'sift.invalid') return route.abort();
        if (url.pathname === '/trace.json') return route.fulfill({body,contentType:'application/json'});
        if (!/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
        return route.fulfill({path:path.join(dist,url.pathname==='/'?'index.html':url.pathname)});
      });
      await page.addInitScript(installBridge);
      await page.addInitScript(replay,{root:data.root,view});
      await page.goto('https://sift.invalid/');
      await page.locator('.hub-scope[title]').waitFor();
      await page.evaluate(()=>test.load());
      const cdp = useWebKit ? null : await page.context().newCDPSession(page);
      await cdp?.send('Performance.enable');
      const metrics = async () => !cdp ? {} : Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map(m=>[m.name,m.value]));
      await page.waitForTimeout(300);
      const start = await metrics();
      await page.locator('.orbit').click();
      if (view === 'stop') {
        await page.locator('.orbit').focus();
        await page.waitForFunction(()=>test.d.progress);
        const t0 = performance.now();
        await page.keyboard.press('Space');
        await page.waitForFunction(()=>test.cancels[0] === 1, null, {timeout:2000});
        const latency = Math.round(performance.now()-t0);
        console.log('Space to cancel IPC incl. Playwright round trip (ms)',latency);
        assert.equal(await page.evaluate(()=>test.d.done),undefined);
        assert.deepEqual(errors,[]);
        if (!record) assert(latency<150);
        await page.close();
        continue;
      }
      await page.waitForFunction(()=>test.d.ready);
      await page.waitForFunction(()=>test.d.polled);
      await page.waitForTimeout(350);
      const end = await metrics();
      const d = await page.evaluate(()=>{test.d.end=performance.now()-test.d.start;return test.d;});
      const frames = d.frames.slice(1).map((t,i)=>t-d.frames[i]).sort((a,b)=>a-b);
      const ms = key=>Math.round((end[key]-start[key])*1000);
      const time = key=>Math.round(sum(d.batches.map(b=>b[key])));
      const peak = key=>Math.round(max(d.batches.map(b=>b[key])));
      const summary = {busy:ms('TaskDuration'),script:ms('ScriptDuration'),style:ms('RecalcStyleDuration'),
        layout:ms('LayoutDuration'),tasks:d.supported.includes('longtask') ? d.tasks.length : null,
        longest:d.supported.includes('longtask') ? max(d.tasks.map(t=>t[1])) : null,
        loaf:d.supported.includes('long-animation-frame') ? d.loaf.length : null,
        gap95:Math.round(frames[Math.floor(.95*frames.length)]),gapMax:Math.round(max(frames)),
        mutations:d.mutations,hidden:d.hidden,parse:time('parse'),handler:time('handler'),flush:time('flush'),
        maxHandler:peak('handler'),lag:peak('lag'),pages:d.pages,pageMs:Math.round(d.pageMs),
        click:Math.round(d.clickMs),invoke:Math.round(d.invoke),firstFrame:Math.round(d.frames[0]),returned:Math.round(d.returned),progress:Math.round(d.progress),
        done:Math.round(d.done),ready:Math.round(d.ready),open:Math.round(d.openMs||0)};
      console.log(view,JSON.stringify(summary),errors);
      fs.writeFileSync(path.join(out,view+'.json'),JSON.stringify({summary,d}));
      assert.deepEqual(errors,[]);
      assert.equal(d.batches.length,data.events.length);
      if (view==='home') {
        assert.equal(await page.locator('.hub-total').textContent(),'100%');
        if (done.progress.awaiting) {
          await page.locator('.drawer-tab').click();
          await page.locator('dialog.drawer[open]').getByText('private',{exact:false}).first().waitFor();
          await page.keyboard.press('Escape');
        }
      }
      if (view !== 'home') {
        assert.equal(d.rows,300);
        assert(d.icon>0, 'missing icon');
        assert.match(d.top,/project-\d+$/);
        assert.equal(sizes.get(d.top), largest, 'largest first');
      }
      await page.close();
      if (record) continue;
      assert.equal(d.hidden,0,view+' hidden stream');
      assert.equal(d.pages,0,view+' unrequested full directory reads');
      assert(!summary.tasks && summary.gap95<=34 && summary.gapMax<=75,view+' frame budget');
      assert(summary.click<=16 && summary.invoke<=16 && summary.progress<=firstProgress + 75,view+' startup budget');
      assert(summary.firstFrame<=50 && summary.lag<=75 && summary.maxHandler<=25,view+' input budget');
      if (cdp) assert(summary.busy<550,view+' busy');
    }
  } finally {await browser.close();}
})();
