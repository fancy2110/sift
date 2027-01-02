// pnpm build && NODE_PATH=<playwright-core install>/node_modules node scripts/explorer-parent-navigation.cjs
// Exercise Browse path navigation against a synthetic Tauri bridge only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { installBridge } = require('./scan-feedback.cjs');

function installExplorerFixture() {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const root = '/Synthetic/Small';
  const directory = (name, base) => ({
    name,
    path: base + '/' + name,
    isDir: true,
    size: 4096,
    quality: 'exact',
    sizeVerified: true
  });
  const listings = {
    [root]: [directory('Users', root)],
    [root + '/Users']: [directory('Projects', root + '/Users')],
    [root + '/Users/Projects']: []
  };
  test.explorerRequests = [];
  window.__TAURI_INTERNALS__.invoke = async (name, args) => {
    if (name === 'list_dir_entries') {
      const path = args.path || root;
      test.explorerRequests.push(path);
      return { path, entries: listings[path] ?? [] };
    }
    return invoke(name, args);
  };
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const errors = [];
  try {
    const page = await browser.newPage({
      viewport: { width: 1080, height: 680 },
      reducedMotion: 'reduce'
    });
    page.setDefaultTimeout(5000);
    page.on('pageerror', error => errors.push(error.message));
    await page.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.host !== 'sift.invalid' || !/^\/(assets\/[\w.-]+)?$/.test(url.pathname)) return route.abort();
      return route.fulfill({ path: 'dist' + (url.pathname === '/' ? '/index.html' : url.pathname) });
    });
    await page.addInitScript('(' + installBridge + ')();(' + installExplorerFixture + ')();');
    await page.goto('https://sift.invalid/');
    await page.locator('.hub-scope[title="/Synthetic/Small"]').waitFor();
    await page.locator('.browse-entry').click();

    const path = page.getByRole('navigation', { name: '目录路径' });
    await path.waitFor();
    const root = '/Synthetic/Small';
    const rootCrumb = path.getByRole('button', { name: root, exact: true });
    await rootCrumb.waitFor();
    assert.equal(await rootCrumb.getAttribute('aria-current'), 'location');
    assert.equal(await rootCrumb.isDisabled(), true, 'root has no parent destination');
    assert.equal(await page.getByRole('button', { name: '上一级' }).count(), 0,
      'the separate parent button is redundant with the path');

    await page.locator(`.fx-open[title="${root}/Users"]`).click();
    const usersPath = root + '/Users';
    const usersCrumb = path.getByRole('button', { name: usersPath, exact: true });
    await usersCrumb.waitFor();
    assert.equal(await usersCrumb.isDisabled(), true, 'current directory is not a navigation target');
    assert.equal(await rootCrumb.isDisabled(), false, 'ancestor path remains navigable');

    await page.locator(`.fx-open[title="${usersPath}/Projects"]`).click();
    const projectsPath = usersPath + '/Projects';
    await path.getByRole('button', { name: projectsPath, exact: true }).waitFor();
    await usersCrumb.focus();
    await usersCrumb.press('Enter');
    await page.waitForFunction(expected => test.explorerRequests.includes(expected), usersPath);
    assert.equal(await path.getByRole('button', { name: usersPath, exact: true }).getAttribute('aria-current'), 'location');
    assert.equal(await path.getByRole('button', { name: usersPath, exact: true }).isDisabled(), true);
    assert.deepEqual((await page.evaluate(() => test.explorerRequests)).slice(-3),
      [usersPath, projectsPath, usersPath]);
    assert.deepEqual(errors, []);
    console.log('Browse parent navigation, keyboard path access, and root state OK');
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
