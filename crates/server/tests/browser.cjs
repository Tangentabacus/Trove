// Walks through the browser app in Chromium against a real server.
// Run: node crates/server/tests/browser.cjs [path of trove-server]   (needs Playwright)
const { chromium } = require('playwright');
const fs = require('fs');
const { spawn, execSync } = require('child_process');
const W = require('path').join(require('os').tmpdir(), 'trove-browser-test');
const D = W + '/data';
const shot = async (p, n) => p.screenshot({ path: `${W}/${n}.png` });
const WINDOWS = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36';
// Stands in for Tailscale's service (docs/away.md §7).
const TAILSCALE = 'http://127.0.0.1:8498';
let failed = 0;
// What an authenticator app shows. A code works once, so the server is made to forget the last one.
const phone = secret => {
  execSync(`python3 -c "import sqlite3,sys;c=sqlite3.connect(sys.argv[1],timeout=20);c.execute('UPDATE second_factor SET last_step=0');c.commit()" ${D}/trove.db`);
  const bits = [...secret.replace(/\s/g, '')].map(c => 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567'.indexOf(c).toString(2).padStart(5, '0')).join('');
  const step = Buffer.alloc(8);
  step.writeBigInt64BE(BigInt(Math.floor(Date.now() / 30000)));
  const m = require('crypto').createHmac('sha1', Buffer.from(bits.match(/.{8}/g).map(b => parseInt(b, 2)))).update(step).digest();
  return String((m.readUInt32BE(m[19] & 15) & 0x7fffffff) % 1e6).padStart(6, '0');
};
(async () => {
  fs.rmSync(W, { recursive: true, force: true });
  fs.mkdirSync(D + '/files/Existing/Sub', { recursive: true });
  fs.writeFileSync(D + '/files/Existing/a.txt', 'hello');
  fs.writeFileSync(D + '/files/Existing/Sub/b.md', '# b');
  for (const f of ['Films', 'Music']) fs.mkdirSync(`${D}/files/${f}/Old`, { recursive: true });
  fs.writeFileSync(D + '/files/Films/Old/one.txt', 'film');
  fs.mkdirSync(W + '/second');
  const srv = spawn(process.argv[2] ?? 'target/debug/trove-server', [], {
    env: { ...process.env, TROVE_DATA: D, TROVE_LISTEN: '127.0.0.1:8499', TROVE_SETUP_CODE: 'test-code-1234', TROVE_AWAY_CONTROL: TAILSCALE, TROVE_BACKUP: W + '/second' },
    stdio: ['ignore', fs.openSync(`${W}/log`, 'w'), fs.openSync(`${W}/log2`, 'w')],
  });
  const testnet = process.env.TROVE_AWAY_TESTNET && spawn(process.env.TROVE_AWAY_TESTNET, ['127.0.0.1:8498'], { stdio: 'ignore' });
  let b, next2;
  try {
    await new Promise(r => setTimeout(r, 2500));
    b = await chromium.launch({ args: ['--no-proxy-server'] });
    const c = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 }, acceptDownloads: true, userAgent: WINDOWS });
    let p = await c.newPage();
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
    let secret, superKey, top, topPhone;
    await step('open', async () => {
      secret = (await p.textContent('.secret')).trim();
      await p.check('input[type=checkbox]');
      await next();
      await p.waitForSelector('h1:text-is("The key of the super admin")');
      superKey = (await p.textContent('.secret')).trim();
      await shot(p, 'w-super');
      await p.check('input[type=checkbox]');
      await next();
      await p.waitForSelector('.side');
      // Connecting a computer comes next.
      await p.waitForSelector('button:has-text("Connect this computer")');
      await shot(p, 'connect-first');
      await p.click('main a:has-text("Back to my files")');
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
      await up(`${W}/src/Trip`, 'A whole folder');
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
    await step('add several folders', async () => {
      const family = p.url();
      await p.click('.side button:has-text("Add folders")');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog [role=alert]:not([hidden])');
      await p.check('dialog label:has-text("All of them") input');
      if (await p.locator('dialog .pick label input:checked').count() !== 3) throw Error('not all are ticked');
      await p.uncheck('dialog .pick label:has-text("Existing") input');
      await p.fill('dialog [aria-label="Name for Films"]', 'Cinema');
      await p.fill('dialog [name=name]', 'Recipes');
      await p.click('dialog button:has-text("Another new folder")');
      await p.locator('dialog [name=name]').last().fill('Garden');
      await shot(p, 'add-folders');
      // One that cannot be added does not hold up the others, and can be tried again.
      fs.renameSync(D + '/files/Films', W + '/films');
      await p.click('dialog button:text-is("Add 4 folders")');
      await p.waitForSelector('dialog .pick:has-text("Films") .bad:has-text("does not exist")');
      await p.waitForSelector('dialog button:text-is("Close"):enabled');
      if (await p.locator('dialog .good:text-is("Added")').count() !== 3) throw Error('the others were not added');
      await shot(p, 'add-folders-one-failed');
      fs.renameSync(W + '/films', D + '/files/Films');
      await p.click('dialog button:text-is("Add")');
      await p.waitForSelector('dialog', { state: 'detached' });
      // It says so once the menu has them.
      await p.waitForSelector('.toast:has-text("4 folders were added")');
      const side = await p.locator('.side a[href^="#/files/"]').allTextContents();
      if (['Cinema', 'Family', 'Garden', 'Music', 'Recipes'].some(n => side.filter(s => s === n).length !== 1) || side.includes('Existing')) throw Error(side.join());
      await p.click('.side a:has(span:text-is("Cinema"))');
      await p.waitForSelector('.item:has-text("Old")');
      // The rest of this test is about the first folders.
      for (const n of ['Cinema', 'Garden', 'Music', 'Recipes']) await p.evaluate(async n => {
        const { api } = await import('/lib.js');
        await api('DELETE', `folders/${(await api('GET', 'folders')).items.find(f => f.name === n).folder_id}`);
      }, n);
      fs.rmSync(D + '/files/Garden', { recursive: true });
      fs.rmSync(D + '/files/Recipes', { recursive: true });
      await p.goto(family);
      await p.reload();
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
      const tall = await p.$eval('.stage iframe', e => e.getBoundingClientRect().height);
      if (tall < 600) throw Error(`the text is only ${tall} pixels high`);
      await shot(p, 'text');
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
      await act('note.txt', 'Versions');
      await p.waitForSelector('.version');
      const seen = () => p.locator('.version b').allTextContents();
      const before = await seen();
      const [now, old] = before.map(t => +t.split(' ')[1]);
      await shot(p, 'versions');
      // Looking at the old one, and from there at the current one.
      await p.locator('.version').nth(1).locator('button:text-is("Open")').click();
      await p.frameLocator('dialog.view iframe').locator('text=first').waitFor();
      if (!(await p.textContent('dialog.view header')).includes(`Version ${old},`)) throw Error('no number');
      await shot(p, 'version-open');
      await p.click('dialog.view button[aria-label=Next]');
      await p.waitForFunction(n => document.querySelector('dialog.view header').textContent.includes(`Version ${n},`), now);
      await p.click('dialog.view button[aria-label=Close]');
      const [d] = await Promise.all([p.waitForEvent('download'), p.locator('.version').nth(1).locator('button:text-is("Download")').click()]);
      if (fs.readFileSync(await d.path(), 'utf8') !== 'first') throw Error('the download is another version');
      await p.locator('.version').nth(1).locator('button:text-is("Restore")').click();
      await p.waitForSelector(`.version:has-text("Version ${now + 1}"):has-text("Current"):has-text("brought back from version ${old}")`);
      await p.waitForSelector(`.toast:has-text("as version ${now}")`);
      if ((await seen()).length !== before.length + 1) throw Error('a version is gone');
      await shot(p, 'versions-restored');
      await p.click('dialog button:text-is("Close")');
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
      await p.click('button:has-text("New folder")');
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
    await step('select all', async () => {
      const fam = D + '/files/Family';
      await p.click('.side a:has(span:text-is("Family"))');
      await p.click('.item a:text-is("Papers")');
      await p.waitForSelector('.crumbs h1:text-is("Papers")');
      for (let i = 0; i < 30; i++) fs.writeFileSync(`${fam}/Papers/n${i}.txt`, `${i}`);
      fs.writeFileSync(`${fam}/Papers/clash.txt`, 'a');
      await p.waitForFunction(() => document.querySelectorAll('.item:not(.titles)').length === 34, null, { timeout: 15000 });
      const ticked = () => p.locator('.item:not(.titles) input:checked').count();
      // Shift takes all in between, and the box at the top takes everything.
      await p.click('[aria-label="Select n3.txt"]');
      await p.click('[aria-label="Select n7.txt"]', { modifiers: ['Shift'] });
      if (await ticked() !== 5) throw Error(`shift ${await ticked()}`);
      if (!await p.$eval('[aria-label="Select all"]', e => e.indeterminate)) throw Error('not half');
      await p.keyboard.press('Escape');
      if (await ticked() !== 0) throw Error('escape');
      await p.keyboard.press('Control+a');
      if (await ticked() !== 34) throw Error('ctrl a');
      await p.keyboard.press('Escape');
      await p.click('[aria-label="Select all"]');
      await p.waitForSelector('main b:text-is("34 selected")');
      await shot(p, 'select-all');
      const [d] = await Promise.all([p.waitForEvent('download'), p.click('main button:text-is("Download")')]);
      if (d.suggestedFilename() !== 'Papers.zip') throw Error(d.suggestedFilename());
      const n = execSync(`python3 -c "import sys,zipfile;print(len(zipfile.ZipFile(sys.argv[1]).namelist()))" ${await d.path()}`).toString().trim();
      if (n !== '34') throw Error(`zip ${n}`);
      // Into a new folder, made on the way. It opens at once, because it is where things go.
      await p.click('main button:text-is("Move")');
      await p.waitForSelector('dialog button:text-is("Move here"):disabled');
      await shot(p, 'move-to');
      await p.click('dialog button:has-text("New folder")');
      await p.fill('dialog [name=name]', 'Sorted');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog p:text-is("/Papers/Sorted")');
      await p.click('dialog button:text-is("Move here")');
      await p.waitForSelector('.toast:has-text("Moved 34 items")');
      await p.waitForFunction(() => document.querySelectorAll('.item:not(.titles)').length === 1);
      // One that cannot go does not hold up the others.
      fs.writeFileSync(`${fam}/Papers/clash.txt`, 'b');
      fs.writeFileSync(`${fam}/Papers/free.txt`, 'b');
      await p.waitForSelector('.item:has-text("free.txt")', { timeout: 15000 });
      await p.waitForSelector('.item:has-text("clash.txt")', { timeout: 15000 });
      await p.check('[aria-label="Select clash.txt"]');
      await p.check('[aria-label="Select free.txt"]');
      await p.click('main button:text-is("Move")');
      await p.click('dialog .name:text-is("Sorted")');
      await p.waitForSelector('dialog p:text-is("/Papers/Sorted")');
      await p.click('dialog button:text-is("Move here")');
      await p.waitForSelector('.toast.bad:has-text("Moved 1 of 2 items"):has-text("clash.txt")');
      await shot(p, 'move-clash');
      await p.waitForSelector('.item:has-text("free.txt")', { state: 'detached' });
      // Everything goes, and all of it comes back.
      await p.click('[aria-label="Select all"]');
      await p.keyboard.press('Delete');
      await p.click('dialog button:text-is("Delete")');
      await p.waitForSelector('.empty');
      if (fs.existsSync(`${fam}/Papers/Sorted/n1.txt`)) await p.waitForTimeout(1500);
      if (fs.existsSync(`${fam}/Papers/Sorted/n1.txt`)) throw Error('still on the disk');
      await p.click('.side a:has-text("Deleted files")');
      await p.waitForSelector('.item:has-text("/Papers/Sorted")');
      await p.click('[aria-label="Select all"]');
      await shot(p, 'trash-all');
      await p.click('main button:text-is("Restore")');
      await p.waitForSelector('.toast:has-text("Restored")');
      await p.waitForTimeout(1500);
      if (fs.readdirSync(`${fam}/Papers/Sorted`).length !== 35) throw Error(lib());
    });
    await step('a picture that cannot be shown', async () => {
      fs.writeFileSync(D + '/files/Family/odd.heic', 'not a picture');
      await p.click('.side a:has(span:text-is("Family"))');
      await p.click('.item:has-text("odd.heic") .name', { timeout: 15000 });
      await p.waitForSelector('dialog .cannot button');
      await shot(p, 'cannot');
      await p.keyboard.press('Escape');
    });
    await step('add folder', async () => {
      await p.click('.side button');
      await p.check('dialog .pick label:has-text("Existing") input');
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
      ['Computers', '.device'],
      ['Users', '.user'],
      ['Activity', '.event'],
      ['Settings', 'form.card'],
    ])
      await step(t, async () => {
        await p.click(`.side a:has(span:text-is("${t}"))`);
        await p.waitForSelector('main ' + w);
        await p.waitForTimeout(500);
        await shot(p, t);
      });
    // A page that takes a moment says so, and one that opens at once does not.
    await step('loading', async () => {
      await p.evaluate(() => {
        window.signs = 0;
        new MutationObserver(all => all.forEach(m => m.addedNodes.forEach(n => { if (n.classList?.contains('loading')) window.signs++; }))).observe(document.body, { childList: true, subtree: true });
      });
      const loading = p.locator('.loading'), signs = () => p.evaluate(() => window.signs);
      let delay = 50;
      const late = async r => { await new Promise(done => setTimeout(done, delay)); await r.continue().catch(() => {}); };
      const some = /\/api\/v1\/(status|config|alerts|backup|events|keys|devices|library|folders\/[^/]+\/entries)(\?|$)/;
      await p.route(some, late);
      const pages = [['Existing', '.item:has-text("a.txt")'], ['Overview', '.cards'], ['Backup', '.card'], ['Users', '.user'], ['Computers', '.device'], ['Activity', '.event'], ['Settings', 'form.card'], ['Family', '.item:has-text("note.txt")']];
      const visit = async each => {
        for (const [t, w] of pages) {
          await p.click(`.side a:has(span:text-is("${t}"))`);
          if (each) {
            await loading.waitFor({ timeout: 3000 });
            await shot(p, 'loading-' + t);
          }
          await p.waitForSelector('main ' + w, { timeout: 10000 });
          await loading.waitFor({ state: 'detached' });
        }
      };
      await visit(false);
      if (await signs()) throw Error(`${await signs()} on quick pages`);
      delay = 1000;
      await visit(true);
      await p.click('.side button:has-text("Add folders")');
      await p.waitForSelector('.loading.over');
      await shot(p, 'loading-Add folders');
      await p.waitForSelector('dialog h2:text-is("Add folders")');
      if (await loading.count()) throw Error('it stays');
      await p.click('dialog button:text-is("Cancel")');
      // Leaving a slow page takes the sign away with it.
      await p.click('.side a:has(span:text-is("Overview"))');
      await loading.waitFor();
      await p.click('.side a:has(span:text-is("Deleted files"))');
      await p.waitForSelector('main h1:text-is("Deleted files")');
      await p.waitForTimeout(1500);
      if (await loading.count()) throw Error('it stays after leaving');
      await p.unroute(some, late);
      await p.click('.side a:has(span:text-is("Settings"))');
      await p.waitForSelector('main form.card');
    });
    const health = t => p.waitForSelector(`.side .health:has-text("${t}")`, { timeout: 25000 });
    await step('status', async () => {
      await health('Everything is up to date');
      // The connection goes, and comes back.
      await c.setOffline(true);
      await health('No connection');
      await shot(p, 'no-connection');
      await c.setOffline(false);
      await p.click('.side .health button');
      await health('Everything is up to date');
    });
    await step('what goes on right now', async () => {
      await p.click('.side >> text="Live"');
      await p.waitForSelector('.connected >> text=Has the web page open');
      const tiles = await p.locator('.tiles').innerText();
      for (const t of ['Uploads', 'Processor', 'Memory']) if (!tiles.includes(t)) throw Error(tiles);
      if (await p.locator('.plot path').count() < 3) throw Error('no lines');
      await p.locator('.plot').first().hover();
      await p.waitForSelector('.tip:not([hidden])');
      await p.click('button:text-is("24 hours") >> nth=0');
      await p.click('button:text-is("7 days")');
      await p.waitForSelector('.used >> text=Files changed');
      await shot(p, 'load');
      await p.click('.side >> text="Settings"');
    });
    await step('settings save', async () => {
      await p.fill('[name=retention_days]', '60');
      await p.click('main button:text-is("Save")');
      await p.waitForSelector('.toast:has-text("Saved")');
    });
    await step('new key', async () => {
      await p.click('.side a:has(span:text-is("Users"))');
      await p.click('button:has-text("New user")');
      await p.fill('dialog [name=label]', 'Vera');
      await p.selectOption('dialog select >> nth=0', 'viewer');
      await shot(p, 'newkey');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .secret');
      await shot(p, 'keyshown');
      global.vera = (await p.textContent('dialog .secret')).trim();
      await p.click('dialog button:has-text("It is saved")');
      await p.waitForSelector('.user:has-text("Vera")');
    });
    await step('the page of a user', async () => {
      await p.click('.user a:has-text("Vera")');
      await p.waitForSelector('main h1:has-text("Vera")');
      await p.click('main button:text-is("Change")');
      await p.fill('dialog [name=group]', 'Office');
      await p.check('dialog .who-pink');
      await shot(p, 'user-change');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('h1 .who-pink');
      await p.waitForSelector('main .tag:text-is("Office")');
      await p.selectOption('[aria-label="Folder"]', { label: 'Family' });
      await p.click('main button:text-is("Give access")');
      await p.waitForSelector('[aria-label="Role on Family"]');
      await p.waitForTimeout(300);
      await p.screenshot({ path: `${W}/user.png`, fullPage: true });
      await p.selectOption('[aria-label="Role on Family"]', '');
      await p.click('dialog button:text-is("Take it away")');
      await p.waitForSelector('[aria-label="Role on Family"]', { state: 'detached' });
      await p.click('main a:text-is("Users")');
      await p.click('[aria-label="Actions for the group Office"]');
      await p.click('.menu button:text-is("Rename the group")');
      await p.fill('dialog [name=to]', 'Team');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.group:has(h2:text-is("Team")) .user:has-text("Vera")');
      await p.waitForSelector('.group:has(h2:text-is("Runs the server")) .user:has-text("Super admin")');
      if (await p.locator('[aria-label="Actions for Super admin"]').count()) throw Error('an admin is offered to change the super admin');
      await shot(p, 'users');
    });
    const signIn = async (q, key) => {
      await q.goto('https://localhost:8499/');
      await q.fill('[name=key]', key);
      await q.click('button[type=submit]');
    };
    await step('the super admin signs in', async () => {
      const c0 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 } });
      top = await c0.newPage();
      top.setDefaultTimeout(5000);
      top.on('pageerror', e => { failed++; console.log('TOP', e.message); });
      await signIn(top, superKey);
      await top.waitForSelector('h1:text-is("Add your phone")');
      await shot(top, 'top-phone');
      await top.click('summary:has-text("I cannot scan it")');
      topPhone = await top.textContent('.secret');
      await top.fill('[name=code]', '000000');
      await top.click('button[type=submit]');
      await top.waitForSelector('.bad:not([hidden])');
      await top.fill('[name=code]', phone(topPhone));
      await top.click('button[type=submit]');
      await top.waitForSelector('h1:text-is("Keep these recovery codes")');
      await shot(top, 'top-recovery');
      await top.check('input[type=checkbox]');
      await top.click('button[type=submit]');
      await top.waitForSelector('.side');
      await top.waitForSelector('.cards');
      await shot(top, 'top');
      // From the second time on, only the code is asked for.
      await top.evaluate(() => sessionStorage.clear());
      await top.goto('about:blank');
      await signIn(top, superKey);
      await top.waitForSelector('h1:text-is("One more step")');
      await shot(top, 'top-code');
      await top.fill('[name=code]', phone(topPhone));
      await top.click('button[type=submit]');
      await top.waitForSelector('.side');
      // Whenever the page asks for a code from now on, the phone is at hand.
      let asked = 0;
      await top.addLocatorHandler(top.locator('dialog h2:text-is("Confirm that it is you")'), async () => {
        if (!asked++) await shot(top, 'top-ask');
        await top.fill('dialog [name=code]', phone(topPhone));
        await top.locator('dialog button[type=submit]:text-is("Confirm")').click();
      });
    });
    await step('codes for a user', async () => {
      const c0 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 390, height: 800 } }), q = await c0.newPage();
      q.setDefaultTimeout(5000);
      q.on('pageerror', e => { failed++; console.log('CODES', e.message); });
      await signIn(q, vera);
      await q.waitForSelector('.item');
      await q.goto('https://localhost:8499/#/settings');
      await q.click('#codes button:text-is("Turn on")');
      await q.waitForSelector('dialog .qr');
      await shot(q, 'codes-on');
      await q.click('dialog summary');
      const mine = await q.textContent('dialog .secret');
      await q.fill('dialog [name=code]', phone(mine));
      await q.click('dialog button[type=submit]');
      await q.click('dialog button:text-is("They are saved")');
      await q.waitForSelector('#codes button:text-is("Turn off")');
      const o = await q.evaluate(() => document.documentElement.scrollWidth);
      if (o > 390) throw Error('too wide ' + o);
      // This browser is known. Another one is not.
      await q.evaluate(() => sessionStorage.clear());
      await q.goto('about:blank');
      await signIn(q, vera);
      await q.waitForSelector('.item');
      const c9 = await b.newContext({ ignoreHTTPSErrors: true }), r = await c9.newPage();
      await signIn(r, vera);
      await r.waitForSelector('h1:text-is("One more step")');
      await c9.close();
      // Off again, after a code. Without one, nothing happens.
      await q.goto('https://localhost:8499/#/settings');
      const off = async () => { await q.click('#codes button:text-is("Turn off")'); await q.click('dialog button:text-is("Turn off")'); await q.waitForSelector('dialog h2:text-is("Confirm that it is you")'); };
      await off();
      await q.click('dialog button:text-is("Cancel")');
      await q.waitForSelector('.toast.bad:has-text("Nothing was changed")');
      await off();
      await q.fill('dialog [name=code]', phone(mine));
      await q.click('dialog button:text-is("Confirm")');
      await q.waitForSelector('#codes button:text-is("Turn on")');
      await c0.close();
    });
    const call = (token, method, path, body) => p.evaluate(async ([token, method, path, body]) => {
      const r = await fetch(`/api/v1/${path}`, { method, headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' }, body: body && JSON.stringify(body) });
      return { status: r.status, ...await r.json() };
    }, [token, method, path, body]);
    let laptop;
    await step('connect', async () => {
      await p.click('.side a:has(span:text-is("Computers"))');
      await p.click('main a:has-text("Connect a computer")');
      await p.click('button:has-text("Make a link")');
      const link = (await p.textContent('.secret')).trim();
      if (!/^trove:\/\/.*key=trh_/.test(link)) throw Error(link);
      await shot(p, 'connect');
      laptop = await call(link.split('key=')[1], 'POST', 'devices', { kind: 'sync', name: 'sam-laptop', platform: 'Windows 11' });
      await p.waitForSelector('.note:has-text("sam-laptop is connected")');
    });
    await step('many computers', async () => {
      await p.goto('https://localhost:8499/#/connect');
      await p.click('button:has-text("Set up many computers")');
      await p.fill('dialog [name=label]', 'Evidence room');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .bad:has-text("Choose at least one folder")');
      await p.selectOption('dialog [aria-label="Use of Family"]', 'editor');
      await p.fill('dialog [name=root]', 'Trove');
      await p.click('dialog button[type=submit]');
      if (await p.$('dialog h2:has-text("Install Trove on")')) throw Error('a place without a disk was taken');
      await p.fill('dialog [name=root]', 'D:\\Body cams');
      await p.selectOption('dialog [name=free_after]', '7');
      await shot(p, 'many');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog h2:has-text("Install Trove on Evidence room")');
      const line = (await p.textContent('dialog .secret')).trim();
      if (!/^LINK="trove:\/\/[^/]+\/#pin=[\w-]+&key=tre_\w{36}&root=D:\/Body%20cams&free_after=7"$/.test(line)) throw Error(line);
      await shot(p, 'many-made');
      const code = /key=(\w+)/.exec(line)[1];
      if ((await call(code, 'POST', 'devices', { kind: 'sync', name: 'evidence-1', shared: true, platform: 'Windows 11' })).status !== 200) throw Error('it connects no computer');
      await p.click('dialog button:has-text("Done")');
      await p.waitForSelector('main h1:has-text("Evidence room")');
      await p.waitForSelector('.device:has-text("evidence-1")');
      await p.click('main button:text-is("More")');
      await p.click('.menu button:has-text("End the link")');
      await p.click('dialog button:has-text("End the link")');
      await p.waitForSelector('main .tag:has-text("Link for many computers")', { state: 'detached' });
      if ((await call(code, 'POST', 'devices', { kind: 'sync', name: 'evidence-2' })).status !== 401) throw Error('the link still works');
    });
    await step('connect from the app', async () => {
      const q = await c.newPage();
      q.setDefaultTimeout(5000);
      await q.goto('https://localhost:8499/#/connect/Sam%27s%20PC');
      await q.waitForSelector('h1:has-text("Sign in to connect")');
      await shot(q, 'connect-sign-in');
      await q.fill('[name=key]', secret);
      await q.click('button[type=submit]');
      await q.waitForSelector('h1:text-is("Connect Sam\'s PC")');
      await shot(q, 'connect-app');
      // The browser has nothing that opens trove: here, so the link is looked for on its way.
      const asked = q.waitForResponse(r => r.url().endsWith('/handoff'));
      await q.click('button:has-text("Connect this computer")');
      if (!(await (await asked).json()).link.startsWith('trove://')) throw Error('no link');
      await q.waitForSelector('text=Nothing happened?');
      await q.goto('about:blank');
      await q.close();
    });
    await step('keys and computers', async () => {
      await p.click('.side a:has(span:text-is("Computers"))');
      await p.waitForSelector('.card:has-text("You") .device:has-text("sam-laptop")');
      await p.waitForTimeout(300);
      await p.screenshot({ path: `${W}/keys.png`, fullPage: true });
    });
    await step('a mass change', async () => {
      for (const [d, make] of [['Letters', i => `This is letter number ${i}.`], ['Noise', () => require('crypto').randomBytes(3000)]]) {
        fs.mkdirSync(`${W}/src/${d}`);
        for (let i = 0; i < 60; i++) fs.writeFileSync(`${W}/src/${d}/${String(i).padStart(2, 0)}.txt`, make(i));
      }
      await p.click('.side a:has(span:text-is("Family"))');
      for (const d of ['Letters', 'Noise']) {
        await up(`${W}/src/${d}`, 'A whole folder');
        await p.waitForSelector(`.item:has-text("${d}")`);
      }
      const folder = (await call(laptop.token, 'GET', 'folders')).items.find(f => f.name === 'Family').folder_id;
      const inside = async d => {
        const top = (await call(laptop.token, 'GET', `folders/${folder}/entries`)).items.find(e => e.name === d);
        for (;;) {
          const { items } = await call(laptop.token, 'GET', `folders/${folder}/entries?parent_id=${top.entry_id}&limit=100`);
          if (items.length === 60) return items.sort((a, b) => a.name.localeCompare(b.name));
        }
      };
      const good = await inside('Letters'), noise = await inside('Noise');
      await p.waitForTimeout(1100);
      const before = await p.evaluate(() => { const t = new Date(); return new Date(t - t.getTimezoneOffset() * 6e4).toISOString().slice(0, 19); });
      await p.waitForTimeout(1100);
      // What ransomware on the laptop would do.
      const hashes = await p.evaluate(all => new Promise((done, fail) => {
        const w = new Worker('/hasher.js'), out = [];
        w.onmessage = ({ data: { id, hash, error } }) => { if (error) fail(error); out[id] = hash; if (out.filter(Boolean).length === all.length) done(out); };
        all.forEach((b, id) => w.postMessage({ id, bytes: new Uint8Array(b).buffer }));
      }), noise.map(e => [...fs.readFileSync(`${W}/src/Noise/${e.name}`)]));
      const same = c => ({ content_hash: c.content_hash, size: c.size, blocks: [hashes[noise.indexOf(c)]] });
      const locked = (batch, from, to) => call(laptop.token, 'POST', `folders/${folder}/ops`, { batch, ops: good.slice(from, to).map((e, i) =>
        ({ op: 'modify', entry_id: e.entry_id, base_content: e.content_hash, mtime: new Date().toISOString(), ...same(noise[from + i]) })) });
      const some = await call(laptop.token, 'POST', `folders/${folder}/uploads`, { contents: noise.map(same) });
      if (some.status !== 200) throw Error(JSON.stringify(some));
      const r1 = await locked(1, 0, 30), r2 = await locked(2, 30, 60);
      const n = [...r1.results, ...r2.results].filter(r => r.reason === 'held').length;
      if (!n) throw Error(JSON.stringify(r2).slice(0, 500));
      await p.click('.side a:has(span:text-is("Overview"))');
      await p.waitForSelector('main .note.bad:has-text("60 files in Family became unreadable at once on sam-laptop.")');
      await p.waitForTimeout(300);
      await shot(p, 'held');
      await p.click('.side a:has(span:text-is("Family"))');
      await p.locator('main .note.bad details summary').click();
      await p.waitForSelector('main .note.bad pre:has-text("Letters/")');
      await shot(p, 'held-folder');
      await p.click('main .note.bad button:text-is("Put the files back")');
      await p.waitForSelector('main .note.bad', { state: 'detached' });
      // A file can be missing for a moment while the server puts the old one in its place.
      const read = f => { try { return fs.readFileSync(f, 'latin1'); } catch (e) { if (e.code === 'ENOENT') return null; throw e; } };
      const letters = () => fs.readdirSync(D + '/files/Family/Letters').sort().map(f => read(`${D}/files/Family/Letters/${f}`));
      const wait = async (what, f) => {
        for (let i = 0; i < 50; i++) { if (f()) return; await p.waitForTimeout(100); }
        throw Error(what);
      };
      const whole = () => letters().length === 60 && letters().every((t, i) => t === `This is letter number ${i}.`);
      await wait('the files are not back', whole);
      // Another day: some files are gone, one was added, and the directory goes back to before.
      await act('Letters', 'Open').catch(() => p.dblclick('.item:has-text("Letters")'));
      await p.waitForSelector('.item:has-text("07.txt")');
      for (const f of ['07.txt', '08.txt', '09.txt']) await p.check(`.item:has-text("${f}") input[type=checkbox]`);
      await p.click('main button:text-is("Delete")');
      await p.click('dialog button:text-is("Delete")');
      await p.waitForSelector('.item:has-text("08.txt")', { state: 'detached' });
      fs.writeFileSync(`${W}/src/extra.txt`, 'extra');
      await up(`${W}/src/extra.txt`);
      await p.waitForSelector('.item:has-text("extra.txt")');
      await p.click('main button:text-is("Restore to a date")');
      await p.waitForSelector('dialog');
      await p.waitForTimeout(400);
      await shot(p, 'rewind-early');
      await p.evaluate(v => { const e = document.querySelector('dialog input[type=datetime-local]'); e.value = v; e.dispatchEvent(new Event('change')); }, before);
      await p.waitForSelector('dialog li:has-text("3 files deleted since then")');
      await p.check('dialog label:has-text("Also move 1 file added since then") input');
      await shot(p, 'rewind');
      await p.click('dialog button:text-is("Restore")');
      await p.waitForSelector('.item:has-text("08.txt")');
      await p.waitForSelector('.item:has-text("extra.txt")', { state: 'detached' });
      await wait('the directory is not as it was', whole);
      await shot(p, 'rewound');
      await p.click('.toast button:text-is("Undo")');
      await p.waitForSelector('.item:has-text("extra.txt")');
      await wait('that was not undone', () => letters().length === 58);
      // When only an empty directory is new, it can go too.
      await p.waitForTimeout(1100);
      const now = await p.evaluate(() => { const t = new Date(); return new Date(t - t.getTimezoneOffset() * 6e4).toISOString().slice(0, 19); });
      await p.waitForTimeout(1100);
      await call(laptop.token, 'POST', `folders/${folder}/entries`, { path: '/Letters/Empty' });
      await p.waitForSelector('.item:has-text("Empty")');
      await p.click('main button:text-is("Restore to a date")');
      await p.evaluate(v => { const e = document.querySelector('dialog input[type=datetime-local]'); e.value = v; e.dispatchEvent(new Event('change')); }, now);
      await p.check('dialog label:has-text("Also move 1 folder added since then") input');
      await p.click('dialog button:text-is("Restore")');
      await p.waitForSelector('.item:has-text("Empty")', { state: 'detached' });
      await p.click('.side a:has(span:text-is("Computers"))');
      await p.waitForTimeout(300);
    });
    await step('a computer with a problem', async () => {
      const folder = (await call(laptop.token, 'GET', 'self')).access[0].folder_id;
      await call(laptop.token, 'PUT', `folders/${folder}/status`, { cursor: '0', state: 'ok', pending: { count: 0, bytes: 0 }, issues: [{ issue: 'file_busy', path: '/plan.txt', detail: 'Another program is using it' }, { issue: 'conflict', path: '/a (conflict copy).txt', detail: 'There are two versions of a.txt' }] });
      await p.reload();
      await health('2 things need your attention');
      await p.click('.side .health a');
      await p.waitForSelector('main .note.warn:has-text("1 item in"):has-text("cannot sync on sam-laptop")');
      await p.waitForSelector('main .note.warn:has-text("1 item in"):has-text("has two versions")');
      await p.waitForTimeout(300);
      await shot(p, 'problem');
      await p.click('.side a:has(span:text-is("Computers"))');
    });
    await step('too many lost keys', async () => {
      for (const name of ['a', 'b', 'c']) await c.request.post('https://localhost:8499/api/v1/key-requests', { data: { name } });
      await p.click('.side a:has(span:text-is("Users"))');
      await p.reload();
      await p.waitForSelector('.side .tag:text-is("3")');
      await shot(p, 'lost-many');
      await p.click('main button:text-is("Dismiss all")');
      await p.click('dialog button:text-is("Dismiss all")');
      await p.waitForSelector('main button:text-is("Dismiss all")', { state: 'detached' });
      if (await p.locator('main button:text-is("Dismiss")').count()) throw Error('some are left');
    });
    await step('lost key', async () => {
      const c3 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 390, height: 800 } });
      let q = await c3.newPage();
      q.setDefaultTimeout(8000);
      q.on('pageerror', e => console.log('LOST', e.message));
      await q.goto('https://localhost:8499/');
      await q.click('button:has-text("I lost my key")');
      await shot(q, 'lost-ask');
      await q.fill('[name=name]', 'vera');
      await q.click('button[type=submit]');
      const code = (await q.textContent('.code')).replace(/\D/g, '');
      await shot(q, 'lost-code');
      // It is still there after coming back.
      await q.reload();
      await q.waitForSelector('.code');
      const other = await c3.newPage();
      await other.goto('https://localhost:8499/');
      await other.waitForSelector('.code');
      await p.click('.side a:has(span:text-is("Users"))');
      await p.reload();
      await p.waitForSelector('.side .tag:text-is("1")');
      await shot(p, 'lost-request');
      await p.click('main button:has-text("Give a new key")');
      await p.fill('dialog [name=code]', code === '111111' ? '222222' : '111111');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .bad:not([hidden])');
      await p.fill('dialog [name=code]', code);
      await shot(p, 'lost-approve');
      await p.click('dialog button[type=submit]');
      // Two tabs wait for the same key. One gets it, and the other must not end it by asking again.
      const seen = await Promise.race([q, other].map(t => t.waitForSelector('.secret').then(() => t)));
      const rest = seen === q ? other : q;
      await rest.waitForSelector('h1:text-is("This goes on in another tab")');
      q = seen;
      await shot(q, 'lost-new');
      if ((await call(vera, 'GET', 'self')).status !== 401) throw Error('the old key still works');
      vera = (await q.textContent('.secret')).trim();
      await q.check('input[type=checkbox]');
      await q.click('button:has-text("Sign in")');
      await q.waitForSelector('.item');
      await c3.close();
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
      // Somebody who may only look can still take several things along.
      await q.check('[aria-label="Select all"]');
      await q.waitForSelector('main button:text-is("Download")');
      if (await q.locator('main button:text-is("Delete")').count()) throw Error('a viewer is offered to delete');
      await shot(q, 'p-chosen');
      await q.click('main button:text-is("Clear")');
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
    await step('an admin looks into every folder', async () => {
      const boss = await call(secret, 'POST', 'keys', { label: 'Boss' });
      if ((await call(secret, 'PATCH', `keys/${boss.key_id}`, { scopes: ['admin'] })).status !== 403) throw Error('an admin made an admin');
      await top.goto('https://localhost:8499/#/users/' + boss.key_id);
      await top.click('main button:text-is("More")');
      await top.click('.menu button:text-is("Make an admin")');
      await top.click('dialog button:text-is("Make admin")');
      await top.waitForSelector('main .tag:text-is("Admin")');
      await top.waitForTimeout(300);
      await top.screenshot({ path: `${W}/top-user.png`, fullPage: true });
      const c4 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 } });
      const q = await c4.newPage();
      q.setDefaultTimeout(8000);
      q.on('pageerror', e => console.log('ADMIN', e.message));
      await q.goto('https://localhost:8499/');
      await q.fill('[name=key]', boss.secret);
      await q.click('button[type=submit]');
      await q.click('.side a[href="#/explore"]');
      await q.click('main .item:has-text("Family")');
      await q.waitForSelector('.item:has-text("note.txt")');
      await shot(q, 'admin-looks');
      await q.click('.item:has-text("note.txt") .name');
      await q.waitForSelector('.stage pre.text:text-is("first")');
      await q.keyboard.press('Escape');
      // Changes show up at once here too.
      fs.writeFileSync(D + '/files/Family/for-the-admin.txt', 'new');
      await q.waitForSelector('.item:has-text("for-the-admin.txt")', { timeout: 15000 });
      await q.click('.side a:has(span:text-is("Computers"))');
      await q.waitForSelector('.card:has-text("Alex") .device:has-text("sam-laptop")');
      await shot(q, 'admin-computers');
      if (await q.locator('[aria-label="Actions for sam-laptop"]').count()) throw Error('an admin is offered to cut off the computer of another');
      await q.click('main a:has-text("Alex")');
      await q.waitForSelector('main :text("Only the super admin can change another admin.")');
      await q.goto('https://localhost:8499/#/backup');
      await q.waitForSelector('main :text("The super admin can set it up.")');
      await q.click('.side a:has(span:text-is("Users"))');
      await q.click('.user a:has-text("Vera")');
      await q.click('main td a:text-is("Existing")');
      await q.waitForSelector('.note.owner:has-text("Belongs to")');
      await q.waitForSelector('main button:has-text("Upload")');
      await c4.close();
    });
    await step('sharing one by one', async () => {
      const nia = await call(secret, 'POST', 'keys', { label: 'Nia' });
      await p.click('.side a:has-text("Family")');
      const give = async (item, role, download) => {
        await act(item, 'Share');
        await p.selectOption('dialog [aria-label="Share with"]', { label: 'Nia' });
        await p.selectOption('dialog .new [aria-label="What they may do"]', role);
        if (!download) await p.uncheck('dialog .new input');
        await p.waitForTimeout(200);
        await shot(p, `share-${role}`);
        await p.click('dialog button:text-is("Share")');
        await p.waitForSelector('dialog .person:not(.new):has-text("Nia")');
        await shot(p, `shared-${role}`);
        await p.click('dialog button:text-is("Done")');
        await p.waitForSelector(`[aria-label="Shared: ${item}"]`);
      };
      await give('Trip', 'editor', true);
      await give('pic.png', 'viewer', false);
      await give('film.bin', 'viewer', false);
      await give('note.txt', 'editor', true);
      await shot(p, 'share-marks');
      const c5 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 }, acceptDownloads: true });
      const q = await c5.newPage();
      q.setDefaultTimeout(8000);
      q.on('pageerror', e => { failed++; console.log('NIA', e.message); });
      q.on('console', m => m.type() === 'error' && console.log('NIA CONSOLE', m.text(), m.location().url));
      await q.goto('https://localhost:8499/');
      await q.fill('[name=key]', nia.secret);
      await q.click('button[type=submit]');
      await q.waitForSelector('h1:text-is("Shared with me")');
      await q.waitForSelector('.item:has-text("Trip")');
      await shot(q, 'nia-list');
      const back = () => q.click('.side a:has-text("Shared with me")');
      const menu = async n => {
        await q.click(`button[aria-label="Actions for ${n}"]`);
        const t = await q.locator('.menu button').allTextContents();
        await q.keyboard.press('Escape');
        return t.join();
      };
      // A directory that may be changed.
      await q.click('.item .name:has-text("Trip")');
      await q.waitForSelector('.item:has-text("plan.md")');
      await q.click('main button:has-text("Upload")');
      const [ch] = await Promise.all([q.waitForEvent('filechooser'), q.click('.menu button:text-is("Files")')]);
      await ch.setFiles([`${W}/src/quick.txt`, `${W}/src/zero.dat`]);
      await q.waitForSelector('.item:has-text("quick.txt")');
      await q.waitForSelector('.item:has-text("zero.dat")');
      if (!fs.existsSync(D + '/files/Family/Trip/quick.txt')) await q.waitForTimeout(1500);
      if (fs.readFileSync(D + '/files/Family/Trip/quick.txt', 'utf8') !== 'quick') throw Error('content');
      await q.click('main button:has-text("New folder")');
      await q.fill('dialog [name=name]', 'Nia was here');
      await q.click('dialog button:text-is("Create")');
      await q.waitForSelector('.item:has-text("Nia was here")');
      await q.click('.item .name:has-text("Day 1")');
      await q.waitForSelector('.item:has-text("x.txt")');
      await shot(q, 'nia-trip');
      const path = await q.textContent('.crumbs');
      if (/Family/.test(path) || !/Trip.*Day 1/.test(path)) throw Error(path);
      const m = await menu('x.txt');
      if (m !== 'Open,Download,Rename,Move,Versions,Delete') throw Error(m);
      // What others do there shows up at once.
      fs.writeFileSync(D + '/files/Family/Trip/Day 1/live.txt', 'live');
      await q.waitForSelector('.item:has-text("live.txt")', { timeout: 15000 });
      // What was deleted there can be found and brought back.
      await q.click('button[aria-label="Actions for live.txt"]');
      await q.click('.menu button:text-is("Delete")');
      const sure = q.locator('dialog button:text-is("Delete")');
      if (await sure.count()) await sure.click();
      await q.waitForSelector('.item:has-text("live.txt")', { state: 'detached' });
      await q.click('.side a:has-text("Deleted files")');
      await q.click('.item .name:has-text("Trip")', { timeout: 1500 }).catch(() => {});
      await q.click('button[aria-label="Actions for live.txt"]');
      await q.click('.menu button:has-text("Restore")');
      await q.waitForSelector('.item:has-text("live.txt")', { state: 'detached' });
      await shot(q, 'nia-trash');
      // A picture to look at only.
      await back();
      await q.click('.item .name:has-text("pic.png")');
      await q.waitForSelector('.item:has-text("pic.png")');
      const v = await menu('pic.png');
      if (v !== 'Open,Versions') throw Error(v);
      await q.click('.item:has-text("pic.png") .name');
      await q.waitForFunction(() => document.querySelector('.stage img')?.naturalWidth > 0);
      if (await q.locator('dialog button:text-is("Download")').count()) throw Error('offers a download');
      await shot(q, 'nia-picture');
      await q.keyboard.press('Escape');
      await back();
      await q.click('.item .name:has-text("film.bin")');
      await q.click('.item:has-text("film.bin") button.name');
      await q.waitForSelector('.toast.bad:has-text("cannot show")');
      // One file that may be replaced.
      await back();
      await q.click('.item .name:has-text("note.txt")');
      await q.waitForSelector('.item:has-text("note.txt")');
      fs.writeFileSync(`${W}/src/other-name.txt`, 'from Nia');
      const [c6] = await Promise.all([q.waitForEvent('filechooser'), q.click('main button:has-text("Replace with a newer version")')]);
      await c6.setFiles(`${W}/src/other-name.txt`);
      await q.waitForSelector('.toast:has-text("Uploaded note.txt")');
      await q.waitForTimeout(700);
      if (fs.readFileSync(D + '/files/Family/note.txt', 'utf8') !== 'from Nia') throw Error('not replaced');
      // Taken away while the page is open.
      await back();
      await p.click('[aria-label="Shared: Trip"]');
      await p.click('dialog .person:has-text("Nia") button:text-is("Remove")');
      await p.click('dialog button:text-is("Stop sharing")');
      await p.waitForSelector('dialog :text("Shared with nobody yet.")');
      await p.click('dialog button:text-is("Done")');
      await q.waitForSelector('.item:has-text("Trip")', { state: 'detached' });
      // A whole folder, without downloading.
      await p.click('main button:has-text("Folder details")');
      await p.selectOption('dialog [aria-label="Share with"]', { label: 'Nia' });
      await p.uncheck('dialog .new input');
      await p.click('dialog button:text-is("Share")');
      await p.waitForSelector('dialog .person:not(.new):has-text("Nia")');
      await shot(p, 'share-folder');
      await p.click('dialog .actions button:text-is("Close")');
      await q.waitForSelector('.item:has-text("Family")');
      const o = await q.evaluate(() => { document.body.style.width = ''; return document.documentElement.scrollWidth; });
      if (o > 1200) throw Error('too wide');
      await c5.close();
    });
    // Alerts, the backup and Tailscale are left to the super admin.
    const everyday = p;
    p = top;
    await step('alerts', async () => {
      const got = [];
      const ntfy = require('http').createServer((q, r) => { let b = ''; q.on('data', d => { b += d; }); q.on('end', () => { got.push(JSON.parse(b)); r.end('{}'); }); });
      await new Promise(r => ntfy.listen(8497, '127.0.0.1', r));
      for (const who of [everyday, top]) await who.click('.side a:has(span:text-is("Settings"))');
      const row = t => p.locator('.card:has(h2:text-is("Alerts")) .row.between', { has: p.locator(`b:text-is("${t}")`) });
      if (/null|undefined/.test(await p.locator('main').innerText())) throw Error('something is missing');
      await everyday.waitForSelector('.card:has(h2:text-is("Alerts")):has-text("Only the super admin can change this.")');
      if (await everyday.locator('.card:has(h2:text-is("Alerts")) button').count()) throw Error('an admin is offered to change the alerts');
      if (!await everyday.locator('[name=address]').isDisabled()) throw Error('an admin is offered to change the address');
      await row('Phone').getByRole('button', { name: 'Set up' }).click();
      const topic = await p.textContent('dialog b.mono');
      if (!/^trove-[a-z2-90]{14}$/.test(topic)) throw Error(topic);
      await shot(p, 'alerts-phone');
      await p.click('dialog summary');
      await p.fill('dialog [name=url]', `http://127.0.0.1:8497/${topic}`);
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.toast:has-text("It should reach your phone")');
      if (got[0]?.topic !== topic) throw Error(JSON.stringify(got));
      await row('Email').getByRole('button', { name: 'Set up' }).click();
      await p.fill('dialog [name=user]', 'sam@gmail.com');
      await p.fill('dialog [name=password]', 'abcd efgh');
      await p.waitForSelector('dialog a[href*=apppasswords]');
      if (await p.inputValue('dialog [name=host]') !== 'smtp.gmail.com') throw Error('no server');
      await shot(p, 'alerts-email');
      await p.fill('dialog [name=user]', 'sam@mail.invalid');
      await p.press('dialog [name=user]', 'Tab');
      await p.fill('dialog [name=host]', 'mail.invalid');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('.toast.bad:has-text("The email was not sent")', { timeout: 25000 });
      await row('Email').locator('.bad').waitFor();
      await p.locator('.card:has(h2:text-is("Alerts"))').scrollIntoViewIfNeeded();
      await shot(p, 'alerts');
      for (const t of ['Email', 'Phone']) {
        await row(t).getByRole('button', { name: 'Turn off' }).click();
        await row(t).getByRole('button', { name: 'Set up' }).waitFor();
      }
      ntfy.close();
    });
    await step('backup', async () => {
      await p.reload();
      await p.click('.side a:has(span:text-is("Overview"))');
      await p.click('main a:has-text("Set up a backup")');
      await p.click('main button:has-text("Use a disk or share")');
      await p.check(`dialog input[value="${W}/second"]`);
      await p.waitForSelector('dialog :text("This is the disk that your files are on")');
      await shot(p, 'backup-disk');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('h2:text-is("Backed up")', { timeout: 40000 });
      await p.waitForSelector('td:has-text("read back unchanged")', { timeout: 20000 });
      if (/null|undefined/.test(await p.locator('main').innerText())) throw Error('something is missing');
      await p.screenshot({ path: `${W}/backup.png`, fullPage: true });
      if (fs.readFileSync(W + '/second/trove-backup/Files/Existing/a.txt', 'utf8') !== fs.readFileSync(D + '/files/Existing/a.txt', 'utf8')) throw Error('not the same');
      await p.click('main button:text-is("Change")');
      await p.fill('dialog [name=keep_days]', '30');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('td:text-is("30 days")');
      await p.waitForFunction(() => !document.querySelector('main progress') && !document.querySelector('main button.main').disabled, null, { timeout: 40000 });
    });
    const PASSWORD = 'the password of the backup';
    await step('encrypt the backup', async () => {
      await p.click('main button:text-is("Change")');
      if (await p.isVisible('dialog [name=password]')) throw Error('a password without encryption');
      await p.check('dialog [name=encrypted]');
      await p.click('dialog button:text-is("Make a strong one")');
      if (!/^([a-z2-9]{4}-){5}[a-z2-9]{4}$/.test(await p.innerText('dialog code'))) throw Error('odd password');
      await p.fill('dialog [name=password]', PASSWORD);
      await p.check('dialog [name=saved]');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .bad:has-text("not the same")');
      await p.fill('dialog [name=password2]', PASSWORD);
      await p.locator('dialog [name=password]').scrollIntoViewIfNeeded();
      await shot(p, 'backup-encrypt');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('td:has-text("Yes, with your password")');
      await p.waitForSelector('b:text-is("There is still a copy that is not encrypted")', { timeout: 40000 });
      await p.waitForSelector('td:has-text("read back unchanged")', { timeout: 20000 });
      if (/null|undefined/.test(await p.locator('main').innerText())) throw Error('something is missing');
      await p.screenshot({ path: `${W}/backup-encrypted.png`, fullPage: true });
      fs.rmSync(W + '/second/trove-backup', { recursive: true });
      // Everything else can be changed without the password.
      await p.waitForFunction(() => !document.querySelector('main progress') && !document.querySelector('main button.main').disabled, null, { timeout: 40000 });
      await p.click('main button:text-is("Change")');
      await p.fill('dialog [name=keep_days]', '31');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('td:text-is("31 days")');
      await p.waitForFunction(() => !document.querySelector('main progress') && !document.querySelector('main button.main').disabled && !document.querySelector('main b:first-child')?.textContent.includes('still a copy'), null, { timeout: 40000 });
    });
    await step('backup to the cloud', async () => {
      await p.click('main button:text-is("Turn off")');
      await p.click('dialog button:text-is("Turn off")');
      await p.click('main button:has-text("Use cloud storage")');
      await p.fill('dialog [name=endpoint]', 'http://127.0.0.1:9');
      await p.fill('dialog [name=bucket]', 'files');
      await p.fill('dialog [name=access_key]', 'key');
      await p.fill('dialog [name=secret_key]', 'secret');
      await shot(p, 'backup-cloud');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('dialog .bad:has-text("cannot be reached")', { timeout: 30000 });
      await p.keyboard.press('Escape');
    });
    await step('away from home', async () => {
      if (!testnet) return console.log('   left out: TROVE_AWAY_TESTNET is not set');
      await p.click('.side a:has(span:text-is("Settings"))');
      await shot(p, 'away-off');
      await p.click('#away button:text-is("Turn on")');
      const url = await p.getAttribute('#away a:text-is("Sign in to Tailscale")', 'href', { timeout: 20000 });
      await shot(p, 'away-sign-in');
      const r = await fetch(`${TAILSCALE}/confirm?url=${encodeURIComponent(url)}`);
      if (!r.ok) throw Error('nobody asked for ' + url);
      await p.waitForSelector('#away :text("can be reached from anywhere")', { timeout: 30000 });
      await p.locator('#away').scrollIntoViewIfNeeded();
      await shot(p, 'away-on');
      await p.click('#away button:text-is("Turn off")');
      await p.click('dialog button:text-is("Turn off")');
      await p.waitForSelector('#away button:text-is("Turn on")', { timeout: 20000 });
    });
    p = everyday;
    await step('sign out', async () => {
      await p.click('.side a:has(span:text-is("Settings"))');
      await p.click('button:has-text("Sign out")');
      await p.waitForSelector('[name=key]');
      const r = await call(laptop.token, 'GET', 'self');
      if (r.status !== 200) throw Error('signing out cut off a computer');
    });
    await step('bring a server back', async () => {
      // The old server is gone, with its disk.
      srv.kill('SIGTERM');
      await new Promise(r => srv.on('exit', r));
      fs.renameSync(D, W + '/gone');
      const D2 = W + '/data2', c6 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1000, height: 800 } });
      fs.mkdirSync(D2);
      next2 = spawn(process.argv[2] ?? 'target/debug/trove-server', [], {
        env: { ...process.env, TROVE_DATA: D2, TROVE_LISTEN: '127.0.0.1:8497', TROVE_SETUP_CODE: 'test-code-1234', TROVE_BACKUP: W + '/second' }, stdio: ['ignore', fs.openSync(`${W}/log3`, 'w'), fs.openSync(`${W}/log4`, 'w')],
      });
      await new Promise(r => setTimeout(r, 2500));
      const q = await c6.newPage();
      q.setDefaultTimeout(8000);
      q.on('pageerror', e => console.log('BACK', e.message));
      await q.goto('https://localhost:8497/');
      await shot(q, 'back-first');
      await q.fill('[name=code]', 'nope');
      await q.click('button:has-text("Bring a server back")');
      await q.waitForSelector('.bad:not([hidden])');
      await q.fill('[name=code]', 'test-code-1234');
      await q.click('button:has-text("Bring a server back")');
      await q.waitForSelector('h1:text-is("Where is the backup?")');
      await shot(q, 'back-where');
      // Two in one place of the cloud: nobody may be led to the wrong one.
      const said = [];
      const two = encrypted => ({ encrypted, server_name: 'Home', finished_at: '2026-12-30T10:00:00.000Z', files: 4, bytes: 400 });
      await q.route('**/api/v1/setup/backup', r => {
        const v = r.request().postDataJSON();
        if (v.kind !== 's3') return r.continue();
        said.push(v.encrypted);
        return r.fulfill({ json: v.encrypted === undefined ? { found: [two(false), two(true)] } : { ...two(v.encrypted), folders: [], locked: v.encrypted } });
      });
      for (const [which, next] of [['true', 'h1:has-text("Password of the backup")'], ['false', 'p.warn:has-text("It is not encrypted")']]) {
        await q.check('[name=place][value=""]');
        await q.click('button[type=submit]');
        for (const n of ['endpoint', 'bucket', 'access_key', 'secret_key']) await q.fill(`[name=${n}]`, 'x');
        await q.click('button[type=submit]');
        await q.waitForSelector('h1:text-is("Which backup?")');
        await shot(q, 'back-which');
        await q.check(`[name=which][value=${which}]`);
        await q.click('button[type=submit]');
        await q.waitForSelector(next);
        await shot(q, `back-which-${which}`);
        await q.click('button:text-is("Back")');
        await q.waitForSelector('h1:text-is("Where is the backup?")');
      }
      if (said.join() !== ',true,,false') throw Error('asked for ' + said.join());
      await q.unroute('**/api/v1/setup/backup');
      await q.click('button[type=submit]');
      await q.fill('[name=password]', 'not the password');
      await q.click('button[type=submit]');
      await q.waitForSelector('.bad:has-text("not the password of the backup")', { timeout: 20000 });
      await shot(q, 'back-password');
      await q.fill('[name=password]', PASSWORD);
      await q.click('button[type=submit]');
      await q.waitForSelector('h1:has-text("Bring back")');
      await q.waitForSelector('td:text-is("Family")');
      await shot(q, 'back-what');
      await q.click('button[type=submit]');
      await q.waitForSelector('[name=key]', { timeout: 30000 });
      await q.fill('[name=key]', secret);
      await q.click('button[type=submit]');
      await q.waitForSelector('.side');
      await q.goto('https://localhost:8497/#/backup');
      await q.waitForSelector('h2:text-is("Backed up")', { timeout: 40000 });
      await shot(q, 'back-done');
      await q.click('.side a:has(span:text-is("Existing"))');
      await q.waitForSelector('.item:has-text("a.txt")');
      if (fs.readFileSync(D2 + '/files/Existing/a.txt', 'utf8') !== fs.readFileSync(W + '/gone/files/Existing/a.txt', 'utf8')) throw Error('not the same');
      await c6.close();
    });
  } catch (e) {
    failed++;
    console.log('STOP', e.message);
  } finally {
    await b?.close();
    srv.kill('SIGTERM');
    next2?.kill('SIGTERM');
    testnet?.kill?.();
    process.exitCode = failed ? 1 : 0;
  }
})();
