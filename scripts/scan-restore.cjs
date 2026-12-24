// Production bundle, no server or disk commands. The Rust watcher tests cover
// actual on-disk changes. Here we control event order and browser layout.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function restoreFixture(kind) {
  const root = '/Synthetic/Small';
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const entry = (base, name, size, isDir = false) => ({
    path: base + '/' + name, name, size: size * 1024, isDir,
    known: true, inode: name, quality: 'exact', sizeVerified: true
  });
  let rev = 0, granted = 0, total = kind === 'K' ? 28 : kind === 'O' ? 60 : 24, scope;
  const paths = ['restricted', 'second'].slice(0, kind === 'single' ? 1 : 2);
  const names = ['终点.txt', 'mixed-中文.txt', '长'.repeat(74) + '.txt'];
  const layer = i => '第' + String(i).padStart(2, '0') + '层' + (i === 18 ? '-终点'.repeat(12) : '');
  test.tickets = [];
  test.checked = (size, ticket = test.tickets.at(-1), complete = true, path = root) => {
    if (ticket === test.tickets.at(-1) && path === root) total = size;
    test.emit('fs://revision', { epoch: 0, revision: ++rev, storeRevision: rev, sizes: [],
      listingChanged: [path], rejected: [], stale: false, analysisStale: false,
      verification: { path, ticket, complete } });
  };
  test.deny = () => {
    test.batch({permissions: paths.map(name => ({id:name, name, path:root+'/'+name, tcc:false}))});
    test.finish({progress: {...test.progress, files:1, dirs:paths.length+1, bytes:4096, awaiting:paths.length}});
  };
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'watch_fs' && args.verify) test.tickets.push(args.verify);
    if (name === 'dir_sizes_tree') test.forbidden.push(name);
    if (name === 'scan_subscription' && scope) return {
      ...await invoke(name,args), scope, revision:rev, storeRevision:rev, analysisStale:true
    };
    if (name === 'file_preview') {
      return {kind:'text', name:args.path.split('/').at(-1), path:args.path, size:4096, text:'Sift 终点'};
    }
    if (name !== 'list_dir_entries') return invoke(name,args);
    const p = args.path;
    const depth = p.slice(root.length).split('/').length - 1;
    if (kind === 'cold' || kind === 'K') {
      const fixed = kind === 'K' ? 24 : 20;
      return {path:p, entries:[entry(p,'一级', total-fixed,true),entry(p,'固定',fixed)]};
    }
    if (kind === 'O') {
      const sizes = total===60 ? [0,4,8,16,0] : [8,16,0,0,16];
      return {path:p, entries:[entry(p,'base',32), ...['add','grow','delete','from','to']
        .map((n,i)=>entry(p,n,sizes[i],true))]};
    }
    if (kind === 'deep') return {path:p, entries:depth < 18
      ? [entry(p,layer(depth+1),12,true)] : names.map(n=>entry(p,n,4))};
    if (!depth) return {path:p, entries:[entry(p,'base',4), ...paths.map((n,i) => i < granted
      ? entry(p,n,8+i*4,true) : {...entry(p,n,0,true),quality:'rejected'})]};
    const i = paths.indexOf(p.split('/').at(-1));
    if (args.force && i === granted) {
      granted++;
      const bytes = granted === 1 ? 12288 : 24576;
      const rejected = paths.slice(granted).map(n => root+'/'+n);
      scope = {epoch:1, root, bytes, exact:!rejected.length, rejected};
      const event = {epoch:1, revision:++rev, storeRevision:rev, analysisStale:true, stale:false,
        scope, sizes:[{path:root, size:bytes, quality:scope.exact?'exact':'partial', exact:scope.exact}],
        rejected:[], listingChanged:[p]};
      test.emit('fs://revision',event);
      // Even a late batch with the current epoch may predate this refresh.
      test.batch({permissions:paths.map(name=>({id:name,name,path:root+'/'+name,tcc:false}))});
      test.emit('fs://revision',{...event,epoch:0,scope:{...scope,bytes:123}});
      test.emit('fs://revision',{...event,revision:rev-1,scope:{...scope,bytes:456}});
      test.emit('fs://revision',{...event,revision:++rev,scope:{...scope,root:root+'Else',bytes:789}});
    }
    return {path:p, rejected:i>=granted, entries:i>=granted?[]:[entry(p,'file.txt',8+i*4)]};
  };
}

(async () => {
  const out = process.argv[2];
  if (out) fs.mkdirSync(out,{recursive:true});
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    for (const kind of ['cold','K','O','single','two','deep']) {
      const page = await browser.newPage({viewport:{width:1280,height:832}});
      const errors = [];
      page.on('pageerror',e=>errors.push(e.message));
      page.setDefaultTimeout(5000);
      await page.route('**/*', route => {
        const url = new URL(route.request().url());
        if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
        return route.fulfill({path:'dist'+(url.pathname==='/'?'/index.html':url.pathname)});
      });
      // Install in one script so the bridge is always ready before the fixture.
      await page.addInitScript('('+installBridge+')();('+restoreFixture+')('+JSON.stringify(kind)+');');
      await page.goto('https://sift.invalid/');
      const click = selector => page.locator(selector).first().click();
      const meta = pattern => page.locator('.fx-folder-meta').filter({hasText:pattern}).waitFor();
      async function shot(label) {
        await page.waitForFunction(() => document.getAnimations().every(a =>
          a.effect?.getTiming().iterations === Infinity || a.playState !== 'running'));
        if (out) await page.screenshot({path:path.join(out,label+'.png')});
        console.log(label, 'OK');
      }
      await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
      assert.deepEqual(await page.evaluate(()=>test.tickets),[]);
      if (!['single','two'].includes(kind)) await click('.hub-card:nth-child(3)');
      if (kind==='cold') {
        await meta(/待核实.*24/);
        await shot('cold-before');
        await page.evaluate(()=>test.checked(36));
        await meta(/^(?!.*待核实).*36/);
        assert.match(await page.locator('.fx-file[title$="/一级"]').innerText(),/16/);
        await shot('cold-verified');
        await click('.fx-bar [aria-haspopup=menu]');
        await page.getByRole('menuitemradio',{name:/Small/}).click();
        await meta(/待核实/);
        await page.evaluate(()=>{
          test.checked(123,test.tickets[0]);
          test.checked(123,test.tickets.at(-1),true,'/Synthetic/Large');
        });
        await meta(/待核实.*36/);
        await page.evaluate(()=>test.checked(36,undefined,false));
        await meta(/待核实.*36/);
        await page.evaluate(()=>window.dispatchEvent(new Event('focus')));
        await page.evaluate(()=>test.checked(36));
        await meta(/^(?!.*待核实).*36/);
        await shot('cold-focused');
      } else if (kind==='K') {
        await meta(/待核实.*28/);
        await shot('K-before');
        await page.evaluate(()=>test.checked(40));
        await meta(/^(?!.*待核实).*40/);
        await shot('K-verified');
        await page.evaluate(()=>window.dispatchEvent(new Event('focus')));
        await meta(/待核实.*40/);
        await page.evaluate(()=>test.checked(40));
        await meta(/^(?!.*待核实).*40/);
        assert.match(await page.locator('.fx-file[title$="/一级"]').innerText(),/16/);
        await shot('K-focused');
      } else if (kind==='O') {
        await meta(/待核实.*60/);
        await shot('O-before');
        await page.evaluate(()=>test.checked(72));
        await meta(/^(?!.*待核实).*72/);
        for (const [branch,size] of Object.entries({add:'8.0 KB',grow:'16.0 KB',delete:'0 B',from:'0 B',to:'16.0 KB'})) {
          const text = await page.locator('.fx-file[title$="/'+branch+'"]').innerText();
          assert(text.includes(size),text);
        }
        await shot('O-verified');
      } else if (kind==='deep') {
        const trail = page.locator('.fx-path');
        async function lastVisible(label) {
          await page.waitForFunction(() => {
            const b=document.querySelector('.fx-path')?.getBoundingClientRect();
            const c=document.querySelector('.fx-seg-on')?.getBoundingClientRect();
            return b && c && b.width>=200 && c.left>=b.left && c.right<=b.right;
          });
          console.log(label,await trail.evaluate(e=>[e.clientWidth,e.scrollWidth,e.scrollLeft]));
        }
        const descend = async start => {
          for(let i=start;i<=18;i++) await click('.fx-file[title*="第'+String(i).padStart(2,'0')+'层"]:last-child');
        };
        await descend(1);
        await page.locator('.fx-file[title$=".txt"]').first().waitFor();
        await lastVisible('18');
        for (const width of [1280,980]) {
          await page.setViewportSize({width,height:width===980?640:832});
          await lastVisible('resize');
          for (const i of width===980?[0,1,2]:[0]) {
            await page.locator('.fx-file').nth(i).click();
            await page.locator('.fx-preview-text').filter({hasText:'Sift 终点'}).waitFor();
            await lastVisible('selected');
            await shot('deep-'+width+'-'+i);
            await click('.fx-preview-close');
            await lastVisible('closed');
          }
        }
        await shot('deep-closed');
        assert.equal(await page.locator('.fx-selected-name').evaluate(el=>new TextEncoder().encode(el.textContent).length),226);
        await trail.evaluate(e=>e.scrollLeft=0);
        // Deliberate dwell across an actual subscription poll.
        const polls=await page.evaluate(()=>test.subscriptions);
        await page.waitForFunction(n=>test.subscriptions>=n+2,polls);
        assert.equal(await trail.evaluate(e=>e.scrollLeft),0);
        await shot('deep-manual');
        await page.locator('.fx-seg').nth(2).click();
        await page.locator('.fx-seg-on').filter({hasText:'第02层'}).waitFor();
        await meta(/12/);
        await descend(3);
        await page.locator('.fx-file[title$=".txt"]').first().waitFor();
        await page.setViewportSize({width:1280,height:832});
        await lastVisible('return');
        await shot('deep-return');
      } else {
        await click('.hub-cta');
        await page.evaluate(()=>test.deny());
        const count=kind==='single'?1:2;
        await page.locator('.tab-badge').filter({hasText:String(count)}).waitFor();
        await shot(kind+'-denied');
        for(let i=0;i<count;i++){
          await click('.hub-card:nth-child(3)');
          await click('.fx-file[title$="/'+(i?'second':'restricted')+'"]');
          await page.getByText(/无权读取此目录/).waitFor();
          await click('.fx-ai');
          await meta(i?/12/:/8/);
          await click('.fx-seg-first');
          await meta(i?/24/:/12/);
          await click('.sp-back');
          await page.locator('.live-size').filter({hasText:i?/24/:/12/}).waitFor();
          await page.locator('.hub-stats').filter({hasText:'上次扫描'}).waitFor();
          await page.locator('.hub-eyebrow').filter({hasText:'已过期'}).waitFor();
          if (i+1<count) {
            await page.locator('.tab-badge').filter({hasText:'1'}).waitFor();
            await click('.drawer-tab');
            await page.locator('.drawer').filter({hasText:'second'}).waitFor();
            assert.doesNotMatch(await page.locator('.drawer').innerText(),/restricted/);
            await shot('partial-drawer');
            await click('.drawer .head-icon');
          } else {
            assert.equal(await page.locator('.drawer-tab').count(),0);
            assert.doesNotMatch(await page.locator('.hub').innerText(),/部分目录未授权/);
          }
          await shot(kind+'-recovered-'+(i+1));
          await click('.hub-card:nth-child(2)');
          await page.locator('.smart-scroll .scan-state').filter({hasText:'文件已变化'}).waitFor();
          // The page fade may still be at opacity zero before its first animation frame.
          await page.waitForFunction(() => {
            for (let el = document.querySelector('.scan-state'); el; el = el.parentElement) {
              if (+getComputedStyle(el).opacity !== 1) return false;
            }
            return true;
          });
          assert.equal(await page.locator('.sheet [aria-haspopup=dialog]').count(), i+1<count ? 1 : 0);
          assert.equal(await page.getByRole('button',{name:'重新扫描',exact:true}).count(),1);
          assert.match(await page.locator('.sheet').innerText(),/只读/);
          assert(await page.locator('.sp-confirm').isDisabled());
          await shot(kind+'-stale-'+(i+1));
          await click('.sp-back');
        }
      }
      const n=['single','two'].includes(kind)?1:0;
      assert.deepEqual(await page.evaluate(()=>[test.starts.length,test.analyses,test.forbidden]),[n,n,[]]);
      assert.deepEqual(errors,[]);
      await page.close();
    }
  } finally { await browser.close(); }
})().catch(e=>{console.error(e);process.exitCode=1});
