// Walks through the browser app in Chromium against a real server.
// Run: node crates/server/tests/browser.cjs [path of trove-server]   (needs Playwright)
const { chromium } = require('playwright');
const fs = require('fs');
const { spawn, execSync } = require('child_process');
const W = require('path').join(require('os').tmpdir(), 'trove-browser-test');
const D = W + '/data';
const shot = async (p, n) => p.screenshot({ path: `${W}/${n}.png` });
let failed = 0;
(async () => {
  fs.rmSync(W, { recursive: true, force: true });
  fs.mkdirSync(D + '/files/Existing/Sub', { recursive: true });
  fs.writeFileSync(D + '/files/Existing/a.txt', 'hello');
  fs.writeFileSync(D + '/files/Existing/Sub/b.md', '# b');
  const srv = spawn(process.argv[2] ?? 'target/debug/trove-server', [], {
    env: { ...process.env, TROVE_DATA: D, TROVE_LISTEN: '127.0.0.1:8499', TROVE_SETUP_CODE: 'test-code-1234' },
    stdio: ['ignore', fs.openSync(`${W}/log`, 'w'), fs.openSync(`${W}/log2`, 'w')],
  });
  let b;
  try {
    await new Promise(r => setTimeout(r, 2500));
    b = await chromium.launch({ args: ['--no-proxy-server'] });
    const c = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 }, acceptDownloads: true });
    const p = await c.newPage();
    p.setDefaultTimeout(5000);
    p.on('console', m => {
      if (['error', 'warning'].includes(m.type())) console.log('CONSOLE', m.text(), m.location().url);
    });
    p.on('pageerror', e => console.log('PAGEERROR', e.message));
    const step = async (n, f) => {
      try {
        await f();
        console.log('ok', n);
      } catch (e) {
        failed++;
        console.log('FAIL', n, e.message.split('\n').slice(0, 6).join(' | '));
        await shot(p, 'fail-' + n.replace(/\W/g, '_'));
      }
    };
    await p.goto('https://localhost:8499/');
    const next = () => p.locator('form.panel button[type=submit]').click();
    await step('wizard', async () => {
      await p.fill('[name=code]', 'wrong');
      await next();
      await p.waitForSelector('.bad:not([hidden])');
      console.log('  ', await p.textContent('.bad:not([hidden])'));
      await p.fill('[name=code]', 'test-code-1234');
      await next();
      await p.waitForTimeout(700);
      for (let i = 0; i < 9; i++) {
        const h = await p.textContent('h1');
        console.log('  page:', h);
        await shot(p, 'w' + i);
        if (h === 'Your key') break;
        if (h === 'Something needs fixing first') {
          console.log(await p.textContent('.checks'));
          break;
        }
        if (h === 'Your first folder') {
          await p.fill('[name=name]', 'Family');
        }
        if (h === 'Keeping old files') await p.fill('[name=label]', 'Alex');
        await next();
        await p.waitForTimeout(h === 'Keeping old files' ? 2500 : 500);
      }
      await p.waitForSelector('.secret');
    });
    let secret;
    await step('open', async () => {
      secret = (await p.textContent('.secret')).trim();
      await p.check('input[type=checkbox]');
      await next();
      await p.waitForSelector('.side');
      await p.waitForSelector('.empty');
    });
    await shot(p, 'empty');
    fs.rmSync(`${W}/src`, { recursive: true, force: true });
    fs.mkdirSync(`${W}/src/Trip/Day 1`, { recursive: true });
    const big = require('crypto').randomBytes(30e6);
    fs.writeFileSync(`${W}/src/film.bin`, big);
    fs.writeFileSync(`${W}/src/note.txt`, 'first');
    fs.copyFileSync(`${W}/empty.png`, `${W}/src/pic.png`);
    fs.writeFileSync(`${W}/src/Trip/Day 1/x.txt`, 'x');
    fs.writeFileSync(`${W}/src/Trip/plan.md`, 'plan');
    fs.writeFileSync(`${W}/src/zero.dat`, '');
    const up = async (files, item = 'Files') => {
      await p.click('main button:has-text("Upload")');
      const [ch] = await Promise.all([p.waitForEvent('filechooser'), p.click(`.menu button:text-is("${item}")`)]);
      await ch.setFiles(files);
    };
    const lib = () => execSync(`cd '${D}/files' && find Family -type f -o -type d | sort`).toString().trim().split('\n').join(', ');
    await step('upload', async () => {
      await up(['film.bin', 'note.txt', 'pic.png', 'zero.dat'].map(f => `${W}/src/${f}`));
      await p.waitForSelector('.item:has-text("film.bin")', { timeout: 20000 });
      await p.waitForSelector('.item:has-text("zero.dat")');
      if (!fs.readFileSync(D + '/files/Family/film.bin').equals(big)) throw Error('content differs');
    });
    await step('upload dir', async () => {
      await up(`${W}/src/Trip`, 'A whole directory');
      await p.waitForSelector('.item:has-text("Trip")');
      await p.waitForTimeout(500);
      console.log('  ', lib());
    });
    await step('clash replace', async () => {
      fs.writeFileSync(`${W}/src/note.txt`, 'second');
      await up(`${W}/src/note.txt`);
      await shot(p, 'clash');
      await p.click('dialog button:text-is("Replace")');
      await p.waitForTimeout(1200);
      if (fs.readFileSync(D + '/files/Family/note.txt', 'utf8') !== 'second') throw Error('not replaced');
    });
    await step('clash both', async () => {
      await up(`${W}/src/note.txt`);
      await p.click('dialog button:text-is("Keep both")');
      await p.waitForSelector('.item:has-text("note (2).txt")');
    });
    const names = () => p.locator('.item:not(.titles) .name').allTextContents();
    await step('sort', async () => {
      await p.click('button[aria-label="Sort by Size"]');
      const big = await names();
      if (big[0] !== 'Trip' || big[1] !== 'film.bin') throw Error(big.join());
      await p.click('button[aria-label="Sort by Name"]');
      const down = await names();
      await p.click('button[aria-label="Sort by Name"]');
      const up = await names();
      if (down[1] !== 'film.bin' || up[1] !== 'zero.dat') throw Error(`${down} / ${up}`);
      await p.click('button[aria-label="Sort by Name"]');
    });
    await step('two uploads at once', async () => {
      fs.writeFileSync(`${W}/src/large.bin`, require('crypto').randomBytes(150e6));
      fs.writeFileSync(`${W}/src/quick.txt`, 'quick');
      await up(`${W}/src/large.bin`);
      await up(`${W}/src/quick.txt`);
      await p.waitForSelector('.item:has-text("quick.txt")');
      await p.waitForSelector('.item:has-text("large.bin")', { timeout: 30000 });
      if (await p.locator('.toast.bad').count()) throw Error(await p.textContent('.toast.bad'));
    });
    await shot(p, 'files');
    const act = async (n, a) => {
      await p.click(`button[aria-label="Actions for ${n}"]`);
      await p.click(`.menu button:text-is("${a}")`);
    };
    await step('preview pic', async () => {
      await p.click('.item:has-text("pic.png") .name');
      await p.waitForFunction(() => document.querySelector('.stage img')?.naturalWidth > 0);
      await shot(p, 'view');
      await p.keyboard.press('ArrowLeft');
      await p.waitForTimeout(700);
      console.log('  now', await p.textContent('.view header b'));
      await p.keyboard.press('Escape');
      await p.waitForSelector('dialog', { state: 'detached' });
    });
    await step('preview text', async () => {
      await p.click('.item:has-text("note.txt") .name');
      await p.waitForTimeout(800);
      const f = p.frames().find(f => f.url().includes('/c/'));
      if ((await f.textContent('body')).trim() !== 'second') throw Error('text');
      await p.keyboard.press('Escape');
    });
    await step('download', async () => {
      const [d] = await Promise.all([p.waitForEvent('download'), act('film.bin', 'Download').catch(() => p.click('.menu button:text-is("Download")'))]);
      if (!fs.readFileSync(await d.path()).equals(big)) throw Error('differs');
    });
    await step('zip', async () => {
      const [d] = await Promise.all([p.waitForEvent('download'), act('Trip', 'Download as zip')]);
      console.log(
        '  ',
        d.suggestedFilename(),
        execSync(`python3 -m zipfile -l ${await d.path()}`)
          .toString()
          .split('\n').length,
      );
    });
    await step('versions', async () => {
      await act('note.txt', 'Older versions');
      await p.waitForSelector('dialog table');
      await shot(p, 'versions');
      await p.click('dialog button:text-is("Restore")');
      await p.waitForTimeout(1000);
      const t = fs.readFileSync(D + '/files/Family/note.txt', 'utf8');
      if (t !== 'first') throw Error(t);
    });
    await step('rename', async () => {
      await act('zero.dat', 'Rename');
      await p.fill('dialog input', 'nothing.dat');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.item:has-text("nothing.dat")');
    });
    await step('rename bad', async () => {
      await act('nothing.dat', 'Rename');
      await p.fill('dialog input', 'note.txt');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .bad:not([hidden])');
      console.log('  ', await p.textContent('dialog .bad'));
      await p.keyboard.press('Escape');
    });
    await step('mkdir', async () => {
      await p.click('button:has-text("New directory")');
      await p.fill('dialog input', 'Papers');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.item:has-text("Papers")');
    });
    await step('move', async () => {
      await p.check('[aria-label="Select nothing.dat"]');
      await p.click('main button:text-is("Move")');
      await p.click('dialog .name:text-is("Papers")');
      await p.waitForTimeout(400);
      await p.click('dialog button:text-is("Move here")');
      await p.waitForSelector('.item:has-text("nothing.dat")', { state: 'detached' });
    });
    await step('drag', async () => {
      await p.dragAndDrop('.item:has-text("note (2).txt")', '.item:has-text("Papers")');
      await p.waitForSelector('.item:has-text("note (2)")', { state: 'detached' });
      await p.click('.item a:text-is("Papers")');
      await p.waitForSelector('.item:has-text("note (2).txt")');
      await p.waitForSelector('.crumbs h1:text-is("Papers")');
    });
    await step('live', async () => {
      fs.writeFileSync(D + '/files/Family/Papers/from-disk.txt', 'disk');
      await p.waitForSelector('.item:has-text("from-disk.txt")', { timeout: 15000 });
      await shot(p, 'live');
      await p.click('.crumbs a');
    });
    await step('search', async () => {
      await p.waitForSelector('.item:has-text("Trip")');
      await p.fill('[type=search]', 'disk');
      await p.waitForSelector('.item:has-text("Papers/from-disk.txt")');
      await p.fill('[type=search]', '');
      await p.waitForSelector('.item:has-text("Trip")');
    });
    await step('delete+restore', async () => {
      await act('Trip', 'Delete');
      await p.click('dialog button:text-is("Delete")');
      await p.waitForSelector('.item:has-text("Trip")', { state: 'detached' });
      await p.click('.side a:has-text("Deleted files")');
      await p.waitForSelector('main h1:text-is("Deleted files")');
      await p.waitForSelector('.item:has-text("Trip")');
      await shot(p, 'trash');
      await act('/Trip', 'Restore').catch(async () => {
        await p.locator('.item:has-text("Trip") button.plain').first().click();
        await p.click('.menu button:text-is("Restore")');
      });
      await p.waitForTimeout(1200);
      console.log('  ', lib());
    });
    await step('add folder', async () => {
      await p.click('.side button');
      await p.selectOption('dialog select', { index: 1 });
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.item:has-text("a.txt")', { timeout: 15000 });
    });
    await step('details', async () => {
      await p.click('button:text-is("Folder details")');
      await p.waitForSelector('dialog table');
      await p.waitForTimeout(500);
      await shot(p, 'details');
      await p.keyboard.press('Escape');
    });
    for (const [t, w] of [
      ['Overview', '.cards'],
      ['Computers', '.card'],
      ['Keys', '.card'],
      ['Activity', '.event'],
      ['Settings', 'form.card'],
    ])
      await step(t, async () => {
        await p.click(`.side a:has(span:text-is("${t}"))`);
        await p.waitForSelector('main ' + w);
        await p.waitForTimeout(500);
        await shot(p, t);
      });
    await step('settings save', async () => {
      await p.fill('[name=retention_days]', '60');
      await p.click('main button:text-is("Save")');
      await p.waitForSelector('.toast:has-text("Saved")');
    });
    await step('new key', async () => {
      await p.click('.side a:has(span:text-is("Keys"))');
      await p.click('button:has-text("New key")');
      await p.fill('dialog [name=label]', 'Vera');
      await p.selectOption('dialog select >> nth=0', 'viewer');
      await shot(p, 'newkey');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .secret');
      await shot(p, 'keyshown');
      global.vera = (await p.textContent('dialog .secret')).trim();
      await p.click('dialog button:has-text("It is saved")');
      await p.waitForSelector('.card:has-text("Vera")');
    });
    await step('connect', async () => {
      await p.click('.side a:has(span:text-is("Computers"))');
      await p.click('button:has-text("Connect a computer")');
      await p.waitForSelector('dialog canvas');
      await shot(p, 'connect');
      await p.click('dialog button:text-is("Done")');
    });
    await step('viewer phone', async () => {
      const c2 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 390, height: 800 }, hasTouch: true, isMobile: true, colorScheme: 'dark' });
      const q = await c2.newPage();
      q.setDefaultTimeout(5000);
      q.on('pageerror', e => console.log('PHONE', e.message));
      await q.goto('https://localhost:8499/');
      await q.fill('[name=key]', 'trv_nope');
      await q.click('button[type=submit]');
      await q.waitForSelector('.bad:not([hidden])');
      await shot(q, 'p-sign');
      await q.fill('[name=key]', vera);
      await q.click('button[type=submit]');
      await q.waitForSelector('.item');
      await q.waitForTimeout(500);
      await shot(q, 'p-files');
      await q.click('[aria-label=Menu]');
      await q.waitForTimeout(400);
      await shot(q, 'p-menu');
      await q.click('.side a:has(span:text-is("Computers"))');
      await q.waitForSelector('main .card');
      const o = await q.evaluate(() => document.documentElement.scrollWidth);
      if (o > 390) throw Error('too wide ' + o);
      await shot(q, 'p-comp');
      await c2.close();
    });
    await step('sign out', async () => {
      await p.click('.side a:has(span:text-is("Settings"))');
      await p.click('button:has-text("Sign out")');
      await p.waitForSelector('[name=key]');
    });
  } catch (e) {
    failed++;
    console.log('STOP', e.message);
  } finally {
    await b?.close();
    srv.kill('SIGTERM');
    process.exitCode = failed ? 1 : 0;
  }
})();
