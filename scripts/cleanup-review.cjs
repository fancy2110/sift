// Run after pnpm build with playwright-core in NODE_PATH. Synthetic IPC only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function fixture(language, setting) {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  test.jobs = [];
  test.stops = 0;
  test.grants = [];
  test.picks = [null, '/Wrong', '/Synthetic/Small'];
  test.answer = (...statuses) => {
    const batch = test.jobs.at(-1);
    test.done({ method: batch.permanent ? 'delete' : 'trash',
      results: statuses.map((status, i) => ({ path: batch.items[i].path,
        ok: status === 'ok' || status === 'ok-with-error', cancelled: status === 'stop',
        error: status === 'fail' || status === 'ok-with-error' ? 'fixture denied' : null })) });
  };
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'plugin:dialog|open') return test.picks.shift();
    if (name === 'resolve_permission') { test.grants.push(args); return; }
    if (name === 'get_language') return language;
    if (name === 'monitor_status') return { cleanupMethod: setting };
    if (name === 'analyze_current') return {
      findings: ['a','b','c'].map((name,i) => ({ ...test.finding, name, id:name, fingerprint:'4096:1',
        path:'/Synthetic/Small/'+name, displayPath:name, reason:'sample', safety:i===2?'review':'safe' }))
    };
    if (name === 'list_dir_entries') {
      const listing = await invoke(name,args);
      for (const row of listing.entries) row.inode = row.name + (test.replaced ? '-new' : '');
      return listing;
    }
    if (name === 'clean_paths') {
      test.jobs.push(args.batch);
      return new Promise(resolve => test.done = resolve);
    }
    if (name === 'cancel_cleanup') { test.stops++; return true; }
    return invoke(name,args);
  };
}

(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  const errors = [];
  try {
    const uncertain = ['lost', 'ok-with-error', 'fail-without-error'];
    for (const scenario of ['mixed','race','permanent',...uncertain,'stale','failed','partial','switch','replace','skip','system']) {
      const permanent = scenario === 'permanent';
      const page = await browser.newPage({viewport:{width:980,height:640},
        colorScheme: permanent?'dark':'light', reducedMotion:'reduce'});
      page.setDefaultTimeout(4000);
      page.on('pageerror', e=>errors.push(e.message));
      await page.route('**/*', route => {
        const u = new URL(route.request().url());
        if (u.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(u.pathname)) return route.abort();
        return route.fulfill({path:'dist'+(u.pathname==='/'?'/index.html':u.pathname)});
      });
      const options = permanent ? ['ru','delete'] : ['zh','trash'];
      await page.addInitScript('('+installBridge+')();('+fixture+')(...'+JSON.stringify(options)+');');
      await page.goto('https://sift.invalid/');
      const click = selector => page.locator(selector).first().click();
      const act = fn => page.evaluate(fn);
      await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
      await click('.orbit');
      if (scenario === 'switch') {
        await click('.browse-entry');
        await click('[aria-haspopup=menu]');
        await click('[role=menuitemradio]:last-of-type[aria-checked=false]');
        await click('.fx-bar [aria-haspopup=menu]');
        await click('[role=menu] .scan-volume');
        await page.keyboard.press('Escape');
        assert.deepEqual(await act(()=>[test.starts.length,test.cancels.length]),[1,0]);
        await click('.fx-bar [aria-haspopup=menu]');
        await click('[role=menu] .scan-volume');
        await click('dialog[open] .btn-primary');
        await page.waitForFunction(()=>test.cancels.length === 1);
        assert.equal(await act(()=>test.starts.length),1);
        await act(()=>test.finish({cancelled:true}));
        await page.waitForFunction(()=>test.starts.length === 2);
        assert.deepEqual(await act(()=>test.starts.map(s=>s.root)),['/Synthetic/Small','/Synthetic/Large']);
      } else if (scenario === 'skip' || scenario === 'system') {
        if (scenario === 'skip') {
          await act(()=>test.batch({permissions:[{id:'p',name:'locked',path:'/Synthetic/Small/locked',tcc:true}]}));
          await act(()=>test.finish());
          await click('.suggestions');
          await page.locator('.sp-confirm:disabled').waitFor();
          await click('.scan-state [aria-haspopup=dialog]');
          await click('.perm-card .perm-btn:not(.primary)');
          await page.locator('.perm-card').waitFor({state:'detached'});
          assert.deepEqual(await act(()=>test.grants.map(g=>g.granted)),[false]);
          await page.keyboard.press('Escape');
          await click('.sp-back');
        } else {
          await act(()=>test.finish({progress:{...test.progress,denied:1}}));
        }
        await page.locator('.suggestions').filter({hasText:'查看 3 条建议'}).waitFor();
        await page.locator('.drawer-tab').waitFor();
        const details = page.locator('.drawer-tab[aria-haspopup=dialog]');
        await details.press('Enter');
        const drawer = page.locator('.drawer[open]');
        await drawer.filter({hasText:'1 处未读'}).waitFor();
        assert.match(await drawer.innerText(),/只读/);
        assert.equal(await drawer.locator('.perm-card').count(),0);
        if (scenario === 'system') assert.match(await drawer.innerText(),/系统保护/);
        else {
          assert.doesNotMatch(await drawer.innerText(),/系统保护/);
          assert.match(await drawer.innerText(),/Small\/locked/);
        }
        await page.keyboard.press('Escape');
        await page.waitForFunction(()=>document.activeElement.matches('.drawer-tab'));
        await page.locator('.drawer').waitFor({state:'detached'});
        await details.click();
        assert.equal(await act(()=>test.starts.length),1);
        await drawer.getByRole('button',{name:'重新扫描',exact:true}).click();
        await page.waitForFunction(()=>test.starts.length===2);
        assert.deepEqual(await act(()=>test.starts.map(s=>s.root)),['/Synthetic/Small','/Synthetic/Small']);
      } else {
        await act(()=>test.finish());
        await page.locator('.browse-entry').waitFor();
        await click('.suggestions');
        await page.locator('.check-box').first().waitFor();
        assert.equal(await page.locator('.check-box[aria-checked=true]').count(), permanent?0:2);
        if (scenario === 'partial') {
          await act(()=>test.batch({permissions:[{id:'p',name:'locked',path:'/Synthetic/Small/locked',tcc:true}]}));
          await page.locator('.sp-confirm:disabled').waitFor();
          assert.equal(await page.locator('.check-box:enabled').count(),0);
          await click('.scan-state .btn-primary');
          await page.locator('#scan-question').filter({hasText:'会清空当前选择'}).waitFor();
          await page.keyboard.press('Escape');
          await page.waitForFunction(()=>document.activeElement.matches('.scan-state .btn-primary'));
          assert.equal(await act(()=>test.starts.length),1);
          assert.equal(await page.locator('.check-box[aria-checked=true]').count(),2);
          await click('.scan-state [aria-haspopup=dialog]');
          await click('.perm-btn.primary');
          await click('.perm-btn.primary');
          await page.locator('dialog [role=alert]').filter({hasText:'/Synthetic/Small/locked'}).waitFor();
          assert.equal(await act(()=>test.grants.length),0);
          await click('.perm-btn.primary');
          await page.waitForFunction(()=>test.grants.length===1);
          assert.equal(await act(()=>test.grants[0].grantedPath),'/Synthetic/Small');
          await page.keyboard.press('Escape');
          assert(await page.locator('.sp-confirm').isDisabled());
        } else if (scenario === 'replace') {
          await click('#tab-explorer');
          await click('.fx-file[title$="/a"] .fx-open');
          await page.locator('.fx-preview').waitFor();
          await act(()=>{
            test.replaced = true;
            test.emit('fs://revision',{epoch:1,revision:1,storeRevision:1,stale:false,
              analysisStale:false,listingChanged:['/Synthetic/Small'],sizes:[],rejected:[]});
          });
          await page.locator('.notice').filter({hasText:'替换'}).waitFor();
          assert.equal(await page.locator('.fx-preview').count(),0);
          assert(await page.locator('.sp-confirm').isDisabled());
          await page.waitForFunction(()=>document.activeElement.matches('.fx-open'));
        } else {
          await click('.sp-status-r button:nth-child(2)');
          assert.equal(await page.locator('.check-box[aria-checked=true]').count(),2);
          await page.locator('.check-box').last().click();
          await page.locator('#tab-smart').press('ArrowRight');
          await page.locator('.fx-open').first().press('ArrowDown');
          assert(await page.locator('.fx-open').nth(1).evaluate(e=>e===document.activeElement));
          const add = page.locator('.fx-file[title$="/a"] .fx-act');
          await add.press('Space');
          assert.equal(await page.locator('.fx-preview').count(),0);
          await add.press('Enter');
          await page.locator('.fx-file[title$="/a"] .fx-open').press('Enter');
          await page.locator('.fx-preview-close').waitFor();
          await page.keyboard.press('Escape');
          await page.waitForFunction(()=>document.activeElement.matches('.fx-open'));
          await click('#tab-history');
          assert.equal(await page.locator('[role=tabpanel][inert]').count(),3);
          assert.equal(await page.locator('[role=tabpanel]:not([inert])').count(),1);
          await page.waitForFunction(()=>{
            const active = document.querySelector('[role=tabpanel]:not([inert])');
            return active.getAttribute('aria-labelledby') === 'tab-history' &&
              Math.abs(active.getBoundingClientRect().x - document.querySelector('.sp-body').getBoundingClientRect().x)<2;
          });
          await click('.sp-confirm');
          await page.waitForFunction(()=>document.activeElement.id==='review-heading');
          if (process.env.SIFT_SHOTS && (scenario === 'mixed' || permanent)) {
            await page.screenshot({path:process.env.SIFT_SHOTS+'/'+scenario+'.png',animations:'disabled'});
          }
          await page.keyboard.press('Enter');
          assert.equal(await act(()=>test.jobs.length),0);
          await page.keyboard.press('Escape');
          await page.waitForFunction(()=>document.activeElement.matches('.sp-confirm'));
          await click('#tab-routines');
          await click('.sp-confirm');
          assert.equal(await page.locator('dialog[open] li').count(),3);
          if (scenario === 'stale') {
            await act(()=>test.invalidate());
            await page.locator('.execute:disabled').waitFor();
          } else {
            if (permanent) {
              const methods = page.locator('dialog[open] input[type=radio]');
              const consent = page.locator('dialog[open] input[type=checkbox]');
              assert(await methods.first().isChecked());
              await methods.last().check();
              assert(!await consent.isChecked() && await page.locator('.execute').isDisabled());
              await consent.check();
              await methods.first().check();
              await methods.last().check();
              assert(!await consent.isChecked() && await page.locator('.execute').isDisabled());
              await consent.check();
              await click('dialog li button');
              assert(await methods.first().isChecked());
              await methods.last().check();
              assert(!await consent.isChecked() && await page.locator('.execute').isDisabled());
              await consent.check();
              if (process.env.SIFT_SHOTS) await page.screenshot({path:process.env.SIFT_SHOTS+'/authorized.png'});
              assert(await page.locator('dialog .btn-danger').isVisible());
            }
            await click('.execute');
            await page.waitForFunction(()=>test.jobs.length === 1);
            assert.equal(await act(()=>test.jobs[0].permanent),permanent);
            if (permanent) {
              assert.equal(await page.locator('dialog[open] button').count(),0);
              await act(()=>test.answer('ok','ok'));
            } else if (scenario === 'lost') await act(()=>test.answer('ok'));
            else if (uncertain.includes(scenario)) await page.evaluate(s=>test.answer('ok',s,'ok'),scenario);
            else if (scenario === 'failed') await act(()=>test.answer('fail','fail','fail'));
            else {
              await click('dialog[open] footer button');
              await page.waitForFunction(()=>test.stops===1);
              if (scenario==='mixed') await act(()=>test.answer('ok','fail','stop'));
              else await act(()=>test.answer('ok','ok','ok'));
            }
            const expected = {mixed:'成功 1 · 失败 1 · 未处理 1',race:'成功 3 · 失败 0 · 未处理 0',
              failed:'成功 0 · 失败 3 · 未处理 0',permanent:'Успешно 2'};
            const unknown = uncertain.includes(scenario);
            await page.locator('dialog[open]').filter({hasText:unknown?'结果待核实':expected[scenario]}).waitFor();
            if (process.env.SIFT_SHOTS && ['mixed','lost'].includes(scenario)) {
              await page.screenshot({path:process.env.SIFT_SHOTS+'/'+scenario+'-receipt.png'});
            }
            if (unknown) {
              assert.doesNotMatch(await page.locator('dialog[open]').innerText(),/成功|处理体积|✓/);
              assert.equal(await page.locator('dialog[open] .execute').count(),0);
            }
            if (permanent) {
              const receipt = await page.locator('dialog[open]').innerText();
              assert.match(receipt,/Удалить навсегда/);
              assert.doesNotMatch(receipt,/корзин/i);
            }
            await page.keyboard.press('Escape');
            await click('#tab-history');
            await page.locator('.latest').filter({hasText: unknown ? '结果待核实' : expected[scenario]}).waitFor();
            await click('#tab-smart');
            assert.equal(await page.locator('.check-box[aria-checked=true]').count(),scenario==='mixed'?1:0);
            if (unknown) {
              assert(await page.locator('.sp-confirm').isDisabled());
              assert.equal(await page.locator('.check-box:enabled').count(),0);
              assert.match(await page.locator('.smart-sheet').innerText(),/结果待核实/);
              assert.doesNotMatch(await page.locator('.smart-sheet').innerText(),/文件已变化/);
              await click('.smart-scroll .scan-state .btn-primary');
              await page.waitForFunction(()=>test.starts.length===2);
              assert(await page.locator('.sp-confirm').isDisabled());
              await act(()=>test.finish());
              await page.locator('.sp-confirm:enabled').waitFor();
            }
          }
        }
      }
      assert.equal(await act(()=>test.jobs.length),['partial','switch','stale','replace','skip','system'].includes(scenario)?0:1);
      assert.deepEqual(errors,[]);
      console.log(scenario,'OK');
      await page.close();
    }
  } finally { await browser.close(); }
})().catch(e=>{console.error(e); process.exitCode=1;});
