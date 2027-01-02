// pnpm build && NODE_PATH=<playwright-core install>/node_modules node scripts/scan-switch.cjs [screenshots]
// Real production Svelte components, isolated Chrome and synthetic Tauri events.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');
const path = require('node:path');

function fixture(language, known) {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  const GB = 1024 ** 3;
  const originalNow = performance.now.bind(performance);
  test.offset = 0;
  performance.now = () => originalNow() + test.offset;
  test.mode = 'findings';
  test.edit = 0;
  test.rotation = () => ({
    time: document.timeline.currentTime,
    angles: ['.rotor','.ticks'].map(s => {
      const matrix = new DOMMatrix(getComputedStyle(document.querySelector(s)).transform);
      return Math.atan2(matrix.b, matrix.a) * 180 / Math.PI;
    })
  });
  test.revise = () => {
    const revision = 1 + ++test.edit;
    test.emit('fs://revision', { epoch: 2, revision, storeRevision: revision, stale: false,
      analysisStale: true, listingChanged: [root], sizes: [], rejected: [] });
  };
  window.__TAURI_INTERNALS__.invoke = async (name,args) => {
    if (name === 'get_language') return language;
    if (name === 'list_volumes') return [{id:'small', name:'Macintosh HD', mountPoint:root,
      totalBytes: known ? 512 * GB : 0, availableBytes:143.4 * GB}];
    if (name === 'monitor_status') return {cleanupMethod: 'trash'};
    if (name === 'analyze_current' && test.holdAnalysis) {
      await new Promise(resolve => test.resumeAnalysis = resolve);
    }
    if (name === 'analyze_current') return {findings: [
      {...test.finding, source:'catalog', reason:'reason.tempFile', size:8 * GB, name:'cache.tmp',
        path:root+'/Users/cache.tmp', fingerprint:'1:1'},
      {...test.finding, id:'trash', kind:'trash', source:'catalog', reason:'reason.trash', name:'Trash', path:root+'/Trash'},
      {...test.finding, id:'archive', safety:'review', kind:'archive', source:'model', name:'Archive',
        reason:'reason.archive', reasonParams:['ZIP'], path:root+'/Archive'},
      {...test.finding, id:'keep', safety:'keep', name:'Keep', path:root+'/Keep'}
    ]};
    if (name === 'mark_path') return {...test.finding, id:'manual', source:'user', safety:'review',
      kind:'userMarked', name:'a', path:args.path, size:10 * GB};
    if (name === 'file_preview') return {kind:'text', path:args.path, name:'a', size:10, text:'version '+test.edit};
    if (name === 'list_dir_entries') {
      const listing = await invoke(name,args);
      listing.entries = ['Users','Applications','a','b'].filter(n => n !== 'a' || test.edit < 2)
        .map((n,i) => ({path:args.path+'/'+n, name:n, isDir:/^[A-Z]/.test(n), known:true, sizeVerified:true,
          quality:'exact', size:[214,68,1,1][i]*GB, modifiedMs:test.edit, inode:n}));
      if (args.path === root) {
        for (const [name, size, quality] of [
          ['Apps', 67, 'partial'], ['Media', 50, 'estimated'],
          ['Locked', 30, 'rejected'], ['Pending', 20, 'exact']
        ]) {
          listing.entries.push({path:root+'/'+name, name, isDir:true, known:true,
            sizeVerified:name !== 'Pending', quality, size:size*GB, inode:name});
        }
      }
      return listing;
    }
    return invoke(name,args);
  };
}

(async () => {
  const out = process.argv[2];
  const browser = await chromium.launch({channel:'chrome',headless:true});
  const errors = [];
  async function setup(language='zh',known=true,narrow=false) {
    const page = await browser.newPage({viewport:narrow?{width:980,height:640}:{width:1280,height:832},
      colorScheme:narrow?'dark':'light', reducedMotion:narrow?'reduce':'no-preference'});
    page.setDefaultTimeout(5500);
    page.on('pageerror', e=>errors.push(e.message));
    await page.route('**/*', route => {
      const u = new URL(route.request().url());
      if (u.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(u.pathname)) return route.abort();
      return route.fulfill({path:'dist'+(u.pathname==='/'?'/index.html':u.pathname)});
    });
    await page.addInitScript('('+installBridge+')();('+fixture+')(...'+JSON.stringify([language,known])+');');
    await page.goto('https://sift.invalid/');
    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    return page;
  }
  async function shot(page,label) {
    await page.waitForFunction(()=>document.getAnimations().every(a =>
      a.effect?.getTiming().iterations === Infinity || a.playState !== 'running'));
    const overflow = await page.evaluate(() => {
      const selectors = '.hub-card, .hub-card>*, .hub-scope, .orbit, .sp-status, .sp-confirm, .fx-bar';
      return [...document.querySelectorAll(selectors)].filter(el => {
        if (el.closest('[inert]')) return false;
        const r = el.getBoundingClientRect();
        return r.left < -1 || r.right > innerWidth+1 || r.bottom > innerHeight+1 ||
          el.scrollWidth > el.clientWidth+1 || el.scrollHeight > el.clientHeight+1;
      }).map(el=>el.className);
    });
    assert.deepEqual(overflow,[],label+' overflow '+overflow);
    if (out) await page.screenshot({path:path.join(out,label+'.png')});
    console.log(label,'OK');
  }
  async function checkFolderLayout(page, known) {
    const rows = page.locator('.fx-file');
    await rows.last().waitFor();
    assert.equal(await rows.count(), 8);
    assert.deepEqual(await page.locator('.fx-share').allTextContents(), known ? ['41.8%', '13.3%'] : []);
    assert.equal(await page.locator('.overview, .gauge, .folder').count(), 0);
    const layout = () => rows.evaluateAll(items => items.map(row => {
      const { top, height } = row.getBoundingClientRect();
      return [top, height];
    }));
    const before = await layout();
    for (const name of ['Users','Applications','Apps','Media','Locked','Pending']) {
      const row = page.locator('.fx-file[title$="/'+name+'"]');
      await row.hover();
      assert.deepEqual(await layout(), before);
      await row.locator('.fx-open').focus();
      assert.deepEqual(await layout(), before);
      if (!known || !['Users','Applications'].includes(name)) assert.equal(await row.locator('.fx-share').count(),0);
    }
    await shot(page, known ? 'browse-usage' : 'browse-no-total');
  }
  // Use the browser's animation clock, unaffected by IPC latency or the elapsed-time fixture.
  const rotation = page => page.evaluate(() => new Promise(resolve =>
    requestAnimationFrame(() => resolve(test.rotation()))));
  const delta = (a,b) => ((b-a+540)%360)-180;
  const speed = async page => {
    const a = await rotation(page);
    await page.waitForTimeout(500);
    const b = await rotation(page);
    return b.angles.map((x,i)=> Math.round(delta(a.angles[i],x)*1000/(b.time-a.time)));
  };
  async function checkCoast(page, label) {
    const [outer,inner] = await speed(page);
    console.log(label,'degrees/s',outer,inner);
    assert(Math.abs(outer-12)<2 && inner===0, label+' should coast clockwise with stationary ticks');
  }
  async function pauseMotion(page) {
    await page.emulateMedia({reducedMotion:'reduce'});
    await page.waitForFunction(()=>['.rotor','.ticks'].every(s =>
      document.querySelector(s).getAnimations()[0].playState==='paused'));
    assert.deepEqual(await speed(page),[0,0]);
    assert.equal(await page.locator('.orbit').evaluate(e=>e.classList.contains('rebound')),false);
  }
  // Sample from the click itself so pointer actionability waits don't count towards the ramp.
  const watchRamp = (page, duration) => page.evaluate(duration => {
    document.querySelector('.orbit').addEventListener('click', () => {
      const clocks = ['.rotor','.ticks'].map(s => document.querySelector(s).getAnimations()[0]);
      const start = test.rotation();
      // A quick restart can interrupt deceleration at any speed.
      const from = clocks.map((a,i) => a.playbackRate * [185,-40.7][i]);
      // The document timeline still points at the previous frame during input.
      start.time = performance.now();
      test.ramp = new Promise(resolve => {
        const samples = [start];
        function sample() {
          if (document.timeline.currentTime-start.time >= duration*samples.length/4) {
            samples.push({...test.rotation(), pending:clocks.some(a=>a.pending)});
          }
          if (samples.length === 5) resolve({from,samples});
          else requestAnimationFrame(sample);
        }
        requestAnimationFrame(sample);
      });
    }, {once:true, capture:true});
  }, duration);
  async function checkRamp(page, duration, to, restarting=false) {
    const {from,samples} = await page.evaluate(() => test.ramp);
    const start = samples[0];
    if (restarting) assert(from[1]<0 && from[1]>-40.7, 'restart interrupts deceleration');
    else if (to[1]!==0) assert(from[1]===0, 'ticks start from rest');
    assert(!samples[1].pending, 'both clocks should be running by the first quarter');
    // A pending clock can report an increasing rate while its rendered ticks stay frozen.
    // Check both matrices against the integrated smoothstep, plus actual interval speeds.
    const speeds = samples.slice(1).map((sample,i) => {
      const u = (sample.time-start.time)/duration;
      for (const [j,end] of to.entries()) {
        const expected = duration/1000 * (from[j]*u + (end-from[j])*(u**3 - .5*u**4));
        const moved = delta(start.angles[j],sample.angles[j]);
        assert(Math.abs(moved-expected)<(j ? 2 : 8),
          `${j ? 'inner' : 'outer'} quarter ${i+1}: moved ${moved}°, expected ${expected}°`);
      }
      const prev = samples[i];
      return delta(prev.angles[1],sample.angles[1])*1000/(sample.time-prev.time);
    });
    console.log('ramp',from,'to',to,'inner degrees/s by quarter',speeds.map(x=>+x.toFixed(2)));
    assert(speeds.every(v=>v<0 && v>-50), 'ticks move continuously counterclockwise');
    if (from[1]===0) assert(speeds.every((v,i)=>!i || v<speeds[i-1]), 'ticks accelerate from rest');
  }
  try {
    const page = await setup();
    const el = s=>page.locator(s);
    const click = s=>el(s).first().click();
    const read = s=>el(s).innerText();
    const act = fn=>page.evaluate(fn);
    const clock = ()=>read('time');
    assert.equal(await read('.hub-scope'),'Macintosh HD');
    assert.match(await el('.hub-scope').getAttribute('aria-label'),/Synthetic\/Small/);
    assert.equal(await el('.hub-scope').evaluate(e=>e.tabIndex),-1);
    await checkCoast(page,'idle');
    assert.equal(await clock(),'00:00');
    await shot(page,'switch-idle');
    await watchRamp(page,680);
    const rect = await el('.orbit').boundingBox();
    await page.mouse.move(rect.x+rect.width*.96,rect.y+rect.height/2);
    await page.mouse.down();
    await page.waitForTimeout(140);
    const scale = ()=>el('.disc').evaluate(e=>new DOMMatrix(getComputedStyle(e).transform).a);
    assert(Math.abs(await scale()-.963)<.002);
    await page.mouse.up();
    const peak = await el('.disc').evaluate(async e=>{
      let peak=0;
      const start=performance.now();
      while(performance.now()-start<490) {
        await new Promise(requestAnimationFrame);
        peak=Math.max(peak,new DOMMatrix(getComputedStyle(e).transform).a);
      }
      return peak;
    });
    assert(peak>1.009 && peak<1.014);
    await checkRamp(page,680,[185,-40.7]);
    await act(()=>test.batch({progress:{...test.progress,percent:64}}));
    await page.waitForTimeout(300);
    const fast = await speed(page);
    console.log('peak',peak,'degrees/s',fast);
    assert(Math.abs(fast[0]-185)<18 && Math.abs(fast[1]+41)<5);
    assert.equal(await el('.progress').getAttribute('stroke-dasharray'),'64 100');
    assert.match(await read('.disc'),/64%\s*512 GB\s*00:0[1-9]/);
    assert.doesNotMatch(await read('.disc'),/文件|扫描|目录/);
    await shot(page,'switch-active');
    await page.emulateMedia({colorScheme:'dark'});
    await shot(page,'switch-dark-active');
    await page.emulateMedia({colorScheme:'light'});
    await act(()=>test.batch({progress:test.progress}));
    assert.equal(await read('.hub-total'),'99%');
    await watchRamp(page,760);
    await click('.orbit');
    assert(await el('.orbit').isDisabled());
    assert.equal(await el('.orbit').getAttribute('aria-pressed'),'true');
    const frozen = await clock();
    await act(()=>test.batch({progress:{...test.progress,files:7,percent:1}}));
    await checkRamp(page,760,[12,0]);
    await page.waitForTimeout(80);
    assert.equal(await el('.cap').evaluate(e=>getComputedStyle(e).opacity),'0');
    assert.equal(await read('.hub-total'),'99%');
    assert.match(await read('.hub-stats'),/120,080/);
    assert.equal(await el('.power').count(),0);
    await checkCoast(page,'cancelling');
    await shot(page,'switch-stopping');
    await act(()=>test.finish({cancelled:true}));
    await el('.power').waitFor();
    await checkCoast(page,'stopped');
    assert.equal(await clock(),frozen);
    assert.deepEqual(await act(()=>[test.starts.length,test.cancels,test.forbidden]),[1,[1],[]]);
    await shot(page,'switch-stopped');
    const previous=await rotation(page);
    await watchRamp(page,680);
    await el('.orbit').press('Space');
    assert.equal(await clock(),'00:00');
    assert(Math.abs(delta(previous.angles[0],(await rotation(page)).angles[0]))<10);
    await checkRamp(page,680,[185,-40.7]);
    await act(()=>test.offset=3600000);
    await el('time').filter({hasText:'01:00:'}).waitFor();
    await act(()=>{test.holdAnalysis=true; test.finish(); test.offset=0;});
    await el('.hub-eyebrow').filter({hasText:'正在分析'}).waitFor();
    await page.waitForTimeout(840);
    await checkCoast(page,'analyzing');
    await act(()=>test.resumeAnalysis());
    await el('.suggestions').waitFor();
    assert.equal(await el('.hub-card').count(),3);
    assert.doesNotMatch(await read('.hub'),/仪表盘/);
    assert.equal(await read('.hub-total'),'100%');
    await checkCoast(page,'completed');
    await shot(page,'switch-ready');
    await click('.orbit');
    await el('#scan-question').waitFor();
    await page.keyboard.press('Escape');
    assert.equal(await act(()=>test.starts.length),2);
    await click('.browse-entry');
    await el('#tab-explorer[aria-selected=true]').waitFor();
    assert.equal(await page.getByRole('tab').count(),4);
    await checkFolderLayout(page, true);
    await click('.fx-file[title$="/Users"] .fx-open');
    await el('.fx-seg-on').filter({hasText:'Users'}).waitFor();
    await click('.fx-seg-first');
    await el('.fx-file[title$="/Users"]').waitFor();
    await click('#tab-smart');
    await el('.smart-name').first().waitFor();
    assert.equal(await el('.overview, .choices, .gauge').count(), 0);
    assert.equal(await el('.smart-card').count(), 3);
    assert.match(await el('.smart-reason').first().innerText(), /系统自动生成/);
    await shot(page, 'smart-suggestions');
    assert.equal(await el('.check-box[aria-checked=true]').count(),1);
    await click('.check-box');
    assert.equal(await el('.smart-meta').count(),0);
    assert(await el('.sp-confirm').isDisabled());
    await click('.check-box');
    await click('.smart-name');
    assert.match(await read('.smart-source'),/本地规则.*临时文件/);
    await shot(page,'smart-expanded');
    await click('.smart-meta');
    await el('.fx-seg-on').filter({hasText:'Users'}).waitFor();
    assert.equal(await read('.fx-seg-first'),'/');
    assert.equal(await el('.fx-seg-on').evaluate(e=>e.offsetHeight),26);
    await click('.return-source');
    await page.waitForFunction(()=>document.activeElement.matches('.smart-meta'));
    await click('#tab-explorer');
    await click('.fx-seg-first');
    await click('.fx-file[title$="/a"] .fx-act');
    await el('.fx-file[title$="/a"] .fx-act-on').waitFor();
    await click('#tab-smart');
    assert.equal(await el('.smart-card').count(), 3);
    assert.match(await read('.smart-sheet h2'), /3 条整理建议/);
    await click('.sp-confirm');
    await el('dialog[open]').filter({hasText:'手动加入'}).waitFor();
    await page.keyboard.press('Escape');
    await click('.sp-back');
    assert.match(await read('.suggestions'), /查看 3 条建议/);
    assert.match(await read('.smart-entry strong'), /^8(\.0)? GB$/);
    await act(()=>test.invalidate());
    const notice=el('.change-notice');
    await notice.hover();
    await page.waitForTimeout(4650);
    assert(await notice.isVisible());
    await notice.locator('button').first().focus();
    await page.mouse.move(0,0);
    await page.waitForTimeout(4650);
    assert(await notice.isVisible());
    await shot(page,'switch-changed');
    await el('.orbit').focus();
    const start=Date.now();
    await notice.waitFor({state:'detached'});
    assert(Date.now()-start>4100);
    await click('.smart-entry');
    assert(await el('.sp-confirm').isDisabled());
    assert.equal(await el('.check-box[aria-checked=true]').count(),0);
    await click('#tab-explorer');
    assert.equal(await el('.fx-seg-first').isDisabled(), true,
      'the current root crumb is not an enabled navigation destination');
    await click('.fx-file[title$="/a"] .fx-open');
    await el('.fx-preview-text').filter({hasText:'version 0'}).waitFor();
    await act(()=>test.revise());
    await el('.fx-preview-text').filter({hasText:'version 1'}).waitFor();
    await shot(page,'preview-rewrite');
    await act(()=>test.revise());
    await el('.fx-preview').waitFor({state:'detached'});
    await page.waitForFunction(()=>document.activeElement.matches('.fx-open'));
    assert.deepEqual(await act(()=>test.forbidden),[]);
    await page.close();

    const narrow=await setup('en',true,true);
    const button=narrow.locator('.orbit');
    assert.deepEqual(await speed(narrow),[0,0]);
    await shot(narrow,'english-dark-idle');
    await button.press('Enter');
    await narrow.evaluate(()=>test.batch({progress:{...test.progress,percent:55}}));
    assert.deepEqual(await speed(narrow),[0,0]);
    assert.equal(await narrow.locator('.disc').evaluate(e=>getComputedStyle(e).animationName),'none');
    assert.equal(await narrow.locator('.progress').getAttribute('stroke-dasharray'),'55 100');
    assert.equal(await button.evaluate(e=>getComputedStyle(e).outlineStyle),'solid');
    await shot(narrow,'english-dark-scan');
    await narrow.evaluate(()=>test.finish());
    await narrow.locator('.suggestions').waitFor();
    await narrow.emulateMedia({colorScheme:'light'});
    await shot(narrow,'english-light-ready');
    await narrow.locator('.suggestions').click();
    await narrow.locator('.smart-name').first().click();
    await shot(narrow,'english-light-expanded');
    await narrow.locator('.sp-back').click();
    await narrow.evaluate(()=>test.invalidate());
    await narrow.locator('.change-notice .btn-icon').click();
    await narrow.locator('.change-notice').waitFor({state:'detached'});
    await button.press('Enter');
    await narrow.evaluate(()=>test.finish());
    await narrow.locator('.suggestions').waitFor();
    await narrow.evaluate(()=>test.invalidate());
    await narrow.locator('.change-notice button').first().click();
    assert.equal(await narrow.evaluate(()=>test.starts.length),3);
    await button.press('Space');
    assert(await button.isDisabled());
    await narrow.evaluate(()=>test.finish({cancelled:true}));
    await narrow.waitForFunction(()=>document.activeElement.matches('.orbit'));
    assert.deepEqual(await narrow.evaluate(()=>test.forbidden),[]);
    await narrow.close();

    const motion=await setup();
    await motion.locator('.orbit').press('Enter');
    await motion.waitForTimeout(300);
    await pauseMotion(motion);
    await motion.emulateMedia({reducedMotion:'no-preference'});
    await motion.waitForTimeout(800);
    const resumed=await speed(motion);
    assert(Math.abs(resumed[0]-185)<18 && Math.abs(resumed[1]+41)<5);
    await motion.evaluate(()=>test.finish({failed:true}));
    await motion.locator('.hub-eyebrow').filter({hasText:'扫描失败'}).waitFor();
    await motion.waitForTimeout(840);
    await checkCoast(motion,'failed');
    await pauseMotion(motion);
    await motion.emulateMedia({reducedMotion:'no-preference'});
    await checkCoast(motion,'resumed idle');
    await motion.close();

    // Fresh clocks exercise the first-play race. Restart before the ticks finish slowing down.
    for (const [delay,input] of [[150,'mouse'],[300,'Enter'],[450,'mouse']]) {
      const fresh=await setup();
      const orbit=fresh.locator('.orbit');
      await watchRamp(fresh,680);
      if (input==='mouse') await orbit.click();
      else await orbit.press(input);
      await checkRamp(fresh,680,[185,-40.7]);
      await orbit.click();
      await fresh.evaluate(()=>test.finish({cancelled:true}));
      await fresh.locator('.power').waitFor();
      await fresh.waitForTimeout(delay);
      await watchRamp(fresh,680);
      await orbit.press('Space');
      await checkRamp(fresh,680,[185,-40.7],true);
      assert.deepEqual(await fresh.evaluate(()=>[test.starts.length,test.cancels]),[2,[1]]);
      await fresh.close();
    }

    const missing=await setup('zh',false);
    await missing.locator('.browse-entry').click();
    await missing.locator('#tab-explorer[aria-selected=true]').waitFor();
    await checkFolderLayout(missing, false);
    await missing.locator('#tab-routines').click();
    await missing.locator('.env-grid').waitFor();
    await shot(missing, 'routines-environment');
    await missing.close();
    const version = require('../package.json').version;
    assert.equal(require('../src-tauri/tauri.conf.json').version,version);
    console.log('package and Tauri version',version);
    assert.deepEqual(errors,[]);
    console.log('switch, motion, elapsed, stale, folders, suggestions, Live and keyboard OK');
  } finally {await browser.close();}
})().catch(e=>{console.error(e); process.exitCode=1;});
