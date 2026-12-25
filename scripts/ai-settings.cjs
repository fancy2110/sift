// Run against pnpm build with playwright-core on NODE_PATH. No real AI or app storage.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function fixture(language) {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const profile = { id: 'legacy', name: 'Legacy', provider: 'openai', hasToken: true,
    endpoint: 'https://example.invalid/v1/chat/completions', model: 'test' };
  const config = { enabled: false, activeProfile: profile.id, hasToken: true, profiles: [profile] };
  test.saves = [];
  test.prompts = 0;
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'get_language') return language;
    if (name === 'get_ai_config') return structuredClone(config);
    if (name === 'save_ai_profile') {
      const { headers, token, ...draft } = args.profile;
      test.saves.push({ keyAbsent: token === null, count: headers.length,
        retained: headers.every(field => field.value === null),
        supplied: headers.every(field => !!field.value) });
      Object.assign(profile, draft, { headerNames: headers.map(field => field.name) });
      return structuredClone(config);
    }
    if (name === 'set_ai_enabled') {
      config.enabled = args.enabled;
      return structuredClone(config);
    }
    if (name === 'ai_prompt') {
      test.prompts++;
      return 'OK';
    }
    return invoke(name, args);
  };
}

async function check(page, language) {
  const strings = require('../src/lib/locales/' + language + '.json');
  const problems = [];
  page.on('pageerror', error => problems.push(error.message));
  page.on('console', message => { if (/dummy-/.test(message.text())) problems.push('credential in console'); });
  page.setDefaultTimeout(4500);
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
    return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
  });
  await page.addInitScript('(' + installBridge + ')();(' + fixture + ')(' + JSON.stringify(language) + ');');
  await page.goto('https://sift.invalid/');
  const find = selector => page.locator(selector);
  await find('.hub-settings-btn').click();
  const edit = find('.ai-profile .ai-mini').first();
  const auth = find('.ai-auth'), wire = find('.ai-wire');
  const rows = find('.ai-header-row');
  const name = i => rows.nth(i).locator('[type=text]');
  const secret = i => rows.nth(i).locator('[type=password]');
  const save = find('.ai-editor .ai-editor-actions button').last();
  await find('.ai-profiles .ai-add').click();
  await find('.ai-editor select').first().selectOption('');
  assert.equal(await find('.ai-editor > input').nth(1).inputValue(), '');
  await find('.ai-editor .btn-ghost').click();
  await edit.click();
  assert.equal(await auth.inputValue(), 'key');
  assert.equal(await wire.inputValue(), 'chat');
  assert.equal(await find('.ai-editor [type=password]').inputValue(), '');
  assert.equal(await find('.ai-token-ok').innerText(), strings['settings.aiTokenSaved']);
  await wire.selectOption('responses');
  assert.equal(await find('.ai-editor > input').nth(1).inputValue(), 'https://example.invalid/v1/responses');
  await auth.selectOption('headers');
  assert.equal(await find('.ai-editor > [type=password]').count(), 0);
  assert.equal(await find('.ai-auth option:checked').textContent(), strings['settings.aiHeaders']);
  await secret(0).evaluate(el => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain', 'dummy-token\r\nX-Extra: value');
    el.dispatchEvent(new ClipboardEvent('paste', { clipboardData, bubbles: true, cancelable: true }));
  });
  await find('.ai-validation').waitFor();
  assert.equal(await secret(0).inputValue(), '');
  await secret(0).fill('Bearer dummy-token');
  for (const invalid of ['Host', 'bad name', 'X:a']) {
    await name(0).fill(invalid);
    await save.click();
    assert.equal(await find('.ai-validation').textContent(), strings['err.aiHeadersInvalid']);
  }
  await name(0).fill('Byted-Authorization');
  await find('.ai-header-add').click();
  await name(1).fill('byted-authorization');
  await secret(1).fill('dummy-key');
  await save.click();
  assert.equal(await page.evaluate(() => test.saves.length), 0);
  await name(1).fill('X-User-Api-Key');
  await find('.ai-header-add').click();
  await name(2).fill('X-User-Platform');
  await secret(2).fill('ark');
  await find('.ai-header-add').click();
  await rows.last().locator('button').click();
  assert.equal(await rows.count(), 3);
  const layout = async () => {
    const overflow = await page.evaluate(() => {
      const sheet = document.querySelector('.set-sheet').getBoundingClientRect();
      const result = [...document.querySelectorAll('.set-scroll, .ai-config-cell, .ai-editor, .ai-editor *, .ai-profile, .ai-test')]
        .filter(el => el instanceof HTMLElement && !el.matches('input, option, select'))
        .filter(el => el.scrollWidth > el.clientWidth + 1 || el.getBoundingClientRect().right > sheet.right + 1)
        .map(el => el.className);
      if (sheet.left < 0 || sheet.right > innerWidth || sheet.bottom > innerHeight + 1) result.push('sheet');
      return result;
    });
    assert.deepEqual(overflow, [], language + ' overflow ' + overflow);
  };
  await layout();
  assert.equal(await page.evaluate(() => /dummy-/.test(document.body.innerText + JSON.stringify(localStorage))), false);
  await save.click();
  await find('.ai-editor').waitFor({ state: 'hidden' });
  assert.deepEqual(await page.evaluate(() => test.saves[0]), { keyAbsent:true, count:3, retained:false, supplied:true });
  assert.equal(await find('.ai-test').count(), 0);
  await edit.click();
  assert.equal(await auth.inputValue(), 'headers');
  assert.equal(await wire.inputValue(), 'responses');
  assert.equal(await rows.count(), 3);
  assert.equal(await secret(0).inputValue(), '');
  assert.equal(await secret(0).getAttribute('placeholder'), '••••••••');
  await rows.last().locator('button').click();
  await save.click();
  await find('.ai-editor').waitFor({ state: 'hidden' });
  assert.deepEqual(await page.evaluate(() => test.saves[1]), { keyAbsent:true, count:2, retained:true, supplied:false });
  assert.equal(await page.evaluate(() => test.prompts), 0);
  await find('.set-group [role=switch]').first().click();
  await find('.ai-test').click();
  assert.equal(await page.evaluate(() => test.prompts), 1);
  await layout();
  assert.equal(await page.evaluate(() => /dummy-/.test(document.body.innerText + JSON.stringify(localStorage))), false);
  assert.deepEqual(problems, []);
}

(async () => {
  const browser = await chromium.launch({ channel:'chrome', headless:true });
  try {
    for (const language of ['zh', 'zh-TW', 'en', 'ja', 'ko', 'hi', 'id', 'ru']) {
      for (const viewport of [{width:980,height:640}, {width:1280,height:832}]) {
        for (const colorScheme of ['light','dark']) {
          const page = await browser.newPage({ viewport, colorScheme, reducedMotion:'reduce' });
          await check(page, language);
          await page.close();
        }
      }
      console.log(language, 'legacy, masked headers, validation, save, opt-in test and 4 layouts OK');
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
