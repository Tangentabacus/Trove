// Walks through an admin's file explorer, preview and editor in Chromium against a real server.
// Run: node crates/server/tests/explorer.cjs [path of trove-server]   (needs Playwright, and python3 to make files)
const { chromium } = require('playwright');
const fs = require('fs');
const { spawn, execFileSync } = require('child_process');
const W = require('path').join(require('os').tmpdir(), 'trove-explorer-test'), D = W + '/data', AT = 'https://localhost:8489';
let failed = 0;
const must = (ok, what) => { if (!ok) throw Error(what); };

// Office files and zips, some of them made to do harm.
const MAKE = `
import sys, zipfile
d = sys.argv[1]
W = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"'
def pack(name, **parts):
    with zipfile.ZipFile(f'{d}/{name}', 'w', zipfile.ZIP_DEFLATED) as z:
        for n, t in parts.items(): z.writestr(n.replace('__', '/').replace('_rels', '_rels').replace('--', '.'), t)
word = lambda body, head='': f'<?xml version="1.0"?>{head}<w:document {W}><w:body>{body}</w:body></w:document>'
pack('letter.docx', **{'word__document--xml': word('<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Dear guests</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">We open at </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>nine &lt;b&gt;sharp&lt;/b&gt;</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>')})
pack('entities.docx', **{'word__document--xml': word('<w:p><w:r><w:t>&a;</w:t></w:r></w:p>', '<!DOCTYPE x [<!ENTITY a "boom">]>')})
pack('bomb.docx', **{'word__document--xml': ' ' * 60_000_000})
S = 'xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"'
pack('budget.xlsx', **{
  'xl__workbook--xml': f'<workbook {S}><sheets><sheet name="Costs" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" r:id="rId2"/></sheets></workbook>',
  'xl___rels__workbook--xml--rels': '<Relationships xmlns="x"><Relationship Id="rId1" Target="worksheets/a.xml"/><Relationship Id="rId2" Target="worksheets/b.xml"/></Relationships>',
  'xl__sharedStrings--xml': f'<sst {S}><si><t>Camera</t></si><si><r><t>Second </t></r><r><t>sheet</t></r></si></sst>',
  'xl__styles--xml': f'<styleSheet {S}><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>',
  'xl__worksheets__a--xml': f'<worksheet {S}><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1"><v>0.30000000000000004</v></c><c r="D1" s="1"><v>46387</v></c></row><row r="1000"><c r="A1000"><v>71000</v></c></row><row r="1001"><c r="A1001"><v>71001</v></c></row></sheetData></worksheet>',
  'xl__worksheets__b--xml': f'<worksheet {S}><sheetData><row r="1"><c r="A1" t="s"><v>1</v></c></row></sheetData></worksheet>'})
P = 'xmlns:p="p" xmlns:a="a" xmlns:r="r"'
pack('talk.pptx', **{'ppt__presentation--xml': f'<p:presentation {P}><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>',
  'ppt___rels__presentation--xml--rels': '<Relationships xmlns="x"><Relationship Id="rId1" Target="slides/slide1.xml"/></Relationships>',
  'ppt__slides__slide1--xml': f'<p:sld {P}><a:p><a:r><a:t>Welcome all</a:t></a:r></a:p></p:sld>'})
pack('photos.zip', **{'2026__beach--jpg': 'x' * 5000, 'read me--txt': 'hi'})
open(f'{d}/broken.zip', 'wb').write(b'PK\\x03\\x04' + b'0' * 100)
`;
const EVIL = '<script>parent.hacked = top.hacked = 1; new Image().src = "/hacked"</script><img src=x onerror="top.hacked=1">';

(async () => {
  fs.rmSync(W, { recursive: true, force: true });
  fs.mkdirSync(D, { recursive: true });
  const srv = spawn(process.argv[2] ?? 'target/debug/trove-server', [], {
    env: { ...process.env, TROVE_DATA: D, TROVE_LISTEN: '127.0.0.1:8489', TROVE_SETUP_CODE: 'test-code-1234' }, stdio: ['ignore', fs.openSync(`${W}/log`, 'w'), fs.openSync(`${W}/log2`, 'w')],
  });
  let b;
  try {
    b = await chromium.launch({ args: ['--no-proxy-server'] });
    const c = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1360, height: 850 }, deviceScaleFactor: 2, acceptDownloads: true });
    const p = await c.newPage(), asked = [];
    p.setDefaultTimeout(6000);
    p.on('pageerror', e => { failed++; console.log('PAGEERROR', e.message); });
    p.on('request', r => asked.push(r.url()));
    p.on('dialog', d => { failed++; console.log('DIALOG', d.message()); d.dismiss(); });
    const call = async (token, method, path, body, headers = {}) => {
      const r = await c.request.fetch(`${AT}/api/v1/${path}`, { method, headers: { ...(token && { authorization: `Bearer ${token}` }), ...headers }, data: body });
      const v = await r.json();
      if (!r.ok()) throw Error(`${method} ${path}: ${JSON.stringify(v)}`);
      return v;
    };
    for (let n = 0; ; n++) {
      try { await call('', 'GET', 'health'); break; } catch (e) { if (n > 50) throw e; await new Promise(r => setTimeout(r, 100)); }
    }
    const shot = n => p.screenshot({ path: `${W}/${n}.png` });
    const step = async (n, f) => {
      try { await f(); console.log('ok', n); } catch (e) {
        failed++;
        console.log('FAIL', n, e.message.split('\n').slice(0, 6).join(' | '));
        await shot('fail-' + n.replace(/\W/g, '_'));
        if (failed > 2) throw Error('too much went wrong');
        await p.evaluate(() => document.querySelectorAll('dialog').forEach(d => d.remove()));
      }
    };
    const sam = (await call('', 'POST', 'setup', { code: 'test-code-1234', label: 'Sam', address: 'localhost' }));
    const person = async (label, name) => {
      const k = await call(sam.secret, 'POST', 'keys', { label, scopes: ['folders.create'] });
      return { ...k, folder: (await call(k.secret, 'POST', 'folders', { name })).folder_id };
    };
    const nia = await person('Nia', 'Nia’s documents'), vera = await person('Vera', 'Film archive');
    await call(sam.secret, 'PATCH', `keys/${nia.key_id}`, { group: 'Studio' });
    await call(nia.secret, 'PUT', `folders/${nia.folder}/access/${vera.key_id}`, { role: 'viewer' });
    const src = W + '/src';
    fs.mkdirSync(src);
    execFileSync('python3', ['-c', MAKE, src]);
    const files = {
      'evil.html': EVIL, 'evil.svg': `<svg xmlns="http://www.w3.org/2000/svg" width="90" height="60" onload="top.hacked=1"><script>top.hacked=1</script><image href="${AT}/hacked"/><rect width="90" height="60" fill="teal"/></svg>`,
      'evil.md': `# Plan ${EVIL}\n\n[click](javascript:top.hacked=1) and **bold** ![p](${AT}/hacked)\n\n- one\n- two\n`,
      'people.csv': 'Name;Town\n"Smith; Jo";Oslo\n"<img src=x onerror=top.hacked=1>";Rome\n', 'settings.json': '{"a":{"b":[1,2]}}', 'windows.txt': 'one\r\ntwo\r\nthree\r\n',
      'unknown.xyz': 'plain after all', 'data.bin': Buffer.from([0, 1, 2, 255, 65, 66]), 'empty.txt': '', 'old.txt': Buffer.from([0x63, 0x61, 0x66, 0xe9]), 'wide.txt': Buffer.from('\ufeffhello', 'utf16le'),
    };
    for (const n of fs.readdirSync(src)) files[n] = fs.readFileSync(`${src}/${n}`);
    const put = (who, folder, path, data) => call(who.secret, 'PUT', `folders/${folder}/files?path=${encodeURIComponent(path)}`, Buffer.from(data));
    for (const [n, data] of Object.entries(files)) await put(nia, nia.folder, `/${n}`, data);
    await put(vera, vera.folder, '/2026/Trip/people of the trip.txt', 'Ann, Bo');
    const disk = n => fs.readFileSync(`${D}/files/Nia’s documents/${n}`);

    await step('all folders by person', async () => {
      await p.goto(AT);
      await p.fill('[name=key]', sam.secret);
      await p.click('button[type=submit]');
      await p.click('.side a[href="#/explore"]');
      await p.waitForSelector('.owned:has(h2:has-text("Nia")) .item:has-text("Nia’s documents")');
      await p.waitForSelector('.owned:has(h2:has-text("Vera")) .item:has-text("Film archive")');
      await p.waitForSelector('.owned:has(h2:has-text("Nia")) .tag:text-is("Studio")');
      await shot('people');
      await p.selectOption('[name=who]', { label: 'Group: Studio' });
      must(await p.locator('.owned').count() === 1, 'one group');
      await p.selectOption('[name=who]', { label: 'Vera' });
      must(await p.locator('.owned').count() === 1, 'one person');
      await p.selectOption('[name=who]', '');
    });
    await step('search everywhere', async () => {
      await p.fill('.filters [name=q]', 'people');
      await p.waitForSelector('.found .item:has-text("people of the trip.txt"):has(.by:has-text("Vera"))');
      await p.waitForSelector('.found .item:has-text("people.csv"):has(.by:has-text("Nia"))');
      await shot('search');
      await p.click('.found .place:has-text("Film archive/2026/Trip")');
      await p.waitForSelector('.note.owner:has-text("Belongs to Vera")');
      await p.waitForSelector('.crumbs:has-text("Trip")');
      await p.goBack();
      await p.waitForSelector('.found .item:has-text("people.csv")');
      must(await p.inputValue('.filters [name=q]') === 'people', 'the search is still there');
    });
    await step('a folder of somebody else', async () => {
      await p.click('.side a[href="#/explore"]');
      await p.click('.item:has-text("Nia’s documents")');
      await p.waitForSelector('.note.owner:has-text("Belongs to Nia"):has-text("Also used by Vera")');
      await p.locator('.item:has-text("budget.xlsx") .size').click();
      await p.waitForSelector('.about:has(h2:text-is("budget.xlsx")):has-text("can look"):has-text("Last change")');
      await shot('folder');
    });
    const open = async (name, selector) => {
      await p.click(`.item .name:text-is("${name}")`);
      await p.waitForSelector(`dialog.view ${selector}`);
      await p.waitForTimeout(150);
      await shot('see-' + name);
      const text = await p.textContent('dialog.view .stage');
      await p.keyboard.press('Escape');
      await p.waitForSelector('dialog', { state: 'detached' });
      return text;
    };
    for (const [name, selector] of Object.entries({
      'letter.docx': 'h2:has-text("Dear guests") ~ p:has(b:text-is("nine <b>sharp</b>")) ~ table td:has-text("Cell")', 'budget.xlsx': 'tr:has(td:text-is("Camera")):has(td:text-is("0.3")):has(td:text-is("2026-12-31"))',
      'talk.pptx': 'section:has-text("Welcome all")', 'photos.zip': 'td:text-is("2026/beach.jpg")', 'broken.zip': '.cannot', 'entities.docx': '.cannot:has-text("not a whole")', 'bomb.docx': '.cannot:has-text("too large")',
      'evil.html': 'pre.text:has-text("<script>")', 'evil.svg': '.picture img', 'evil.md': '.page h2:has-text("<script>")', 'people.csv': 'td:text-is("Smith; Jo") + td:text-is("Oslo")',
      'settings.json': 'pre.text:has-text("\\"b\\": [")', 'unknown.xyz': 'pre.text:has-text("plain after all")', 'data.bin': 'pre.text:has-text("AB")', 'old.txt': 'pre.text:has-text("café")', 'wide.txt': 'pre.text:has-text("hello")', 'empty.txt': 'p:has-text("empty")',
    })) await step(`see ${name}`, () => open(name, selector));
    await step('waiting for the server', async () => {
      const sign = p.locator('.loading'), home = p.url();
      let delay = 0;
      const late = async r => { await new Promise(done => setTimeout(done, delay)); await r.continue().catch(() => {}); };
      const some = /\/api\/v1\/(files|keys|folders\/[^/]+\/entries)|\/c\//;
      await p.route(some, late);
      delay = 900;
      await p.click('.item .name:text-is("budget.xlsx")');
      await p.waitForSelector('dialog.view .stage > .loading');
      await shot('loading-preview');
      await p.waitForSelector('dialog.view td:text-is("Camera")');
      must(!await sign.count(), 'it stays in the preview');
      await p.keyboard.press('Escape');
      await p.click('.side a[href="#/explore"]');
      await p.fill('[name=q]', 'budget');
      await p.waitForSelector('main .loading');
      await p.waitForSelector('main .found .item:has-text("budget.xlsx")');
      must(!await sign.count(), 'it stays in the search');
      await p.goto(home);
      await p.waitForSelector('main .loading');
      await p.waitForSelector('.item:has-text("budget.xlsx")');
      await sign.first().waitFor({ state: 'detached' });
      await p.unroute(some, late);
    });
    await step('rows that are too far down', async () => {
      const t = await open('budget.xlsx', 'tr:has(th:text-is("1000")) td:text-is("71000")');
      must(!t.includes('71001') && t.includes('Only the beginning'), t.slice(-80));
    });
    await step('nothing in a file runs', async () => {
      must(!asked.some(u => u.includes('hacked')), 'something was loaded');
      must(await p.evaluate(() => window.hacked === undefined), 'something ran');
      must(!await p.locator('a[href^="javascript"]').count(), 'a link');
    });
    const edit = async name => {
      const more = p.locator(`.item:has(.name:text-is("${name}")) [aria-label^="Actions"]`);
      // Scrolling closes a menu, so that has to be over first.
      await more.hover();
      await p.waitForTimeout(150);
      await more.click();
      await p.click('.menu button:text-is("Edit")');
      await p.waitForSelector('textarea.editor');
    };
    const save = async () => { await p.keyboard.press('Control+s'); await p.waitForSelector('[role=status]:text-is("Saved")'); };
    await step('edit and go back', async () => {
      await edit('windows.txt');
      await p.fill('[aria-label="Find"]', 'two');
      await p.keyboard.press('Enter');
      must(await p.evaluate(() => { const a = document.querySelector('textarea.editor'); return a.value.slice(a.selectionStart, a.selectionEnd); }) === 'two', 'found');
      await p.keyboard.type('2');
      await p.keyboard.press('Escape');
      await p.waitForSelector('h2:text-is("Leave without saving?")');
      await p.click('dialog button:text-is("Cancel")');
      await shot('edit');
      await save();
      await p.keyboard.press('Escape');
      await p.waitForSelector('dialog', { state: 'detached' });
      for (let n = 0; disk('windows.txt').toString() !== 'one\r\n2\r\nthree\r\n'; n++) { must(n < 50, 'on the disk'); await p.waitForTimeout(100); }
      await p.waitForSelector('.item:has(.name:text-is("windows.txt")) .by:has-text("Sam")');
      await p.locator('.item:has(.name:text-is("windows.txt")) .size').click();
      await p.click('.about button:text-is("Versions")');
      await p.waitForSelector('.version:has-text("Version 1"):has-text("Nia")');
      await shot('versions');
      await p.click('dialog button:text-is("Close")');
      const { items } = await call(nia.secret, 'GET', 'events?type=file.modified');
      must(items[0].message.startsWith('Sam, as an admin, changed') && items[0].data.as_admin, items[0].message);
    });
    await step('edit keeps the encoding', async () => {
      await edit('wide.txt');
      await p.keyboard.type('Oh, ');
      await save();
      await p.keyboard.press('Escape');
      for (let n = 0; !disk('wide.txt').equals(Buffer.from('\ufeffOh, hello', 'utf16le')); n++) { must(n < 50, 'on the disk'); await p.waitForTimeout(100); }
    });
    await step('two at once', async () => {
      await edit('settings.json');
      await p.keyboard.type('x');
      const e = (await call(nia.secret, 'GET', `folders/${nia.folder}/entries?q=settings`)).items[0];
      await call(nia.secret, 'PUT', `folders/${nia.folder}/files?path=/settings.json&base_content=${e.content_hash}`, Buffer.from('hers'));
      await p.keyboard.press('Control+s');
      await p.waitForSelector('dialog p:has-text("Nia saved settings.json")');
      await shot('two');
      await p.click('dialog button:text-is("Keep both files")');
      await p.waitForSelector('.toast:has-text("Both were kept")');
      await p.keyboard.press('Escape');
      const { items } = await call(nia.secret, 'GET', `folders/${nia.folder}/entries?q=settings`);
      must(items.length === 2, 'both: ' + items.map(i => i.name));
    });
    await step('a new text file', async () => {
      await p.click('main button:has-text("New text file")');
      await p.fill('dialog [name=name]', 'note.txt');
      await p.click('dialog button[type=submit]');
      await p.waitForSelector('textarea.editor');
      await p.keyboard.type('From the office');
      await save();
      await p.keyboard.press('Escape');
      await p.waitForSelector('.item:has-text("note.txt")');
    });
    await step('trash', async () => {
      await p.click('.item:has(.name:text-is("note.txt")) [aria-label^="Actions"]');
      await p.click('.menu button:text-is("Delete")');
      await p.click('dialog button:text-is("Delete")');
      await p.click('main a:has-text("Deleted files")');
      await p.waitForSelector('.item:has-text("/note.txt")');
    });
    await step('on a phone', async () => {
      await p.setViewportSize({ width: 390, height: 800 });
      for (const [n, to] of [['phone-people', '#/explore'], ['phone-folder', `#/explore/${nia.folder}`]]) {
        await p.goto(`${AT}/${to}`);
        await p.waitForSelector('main .item');
        await shot(n);
        const wide = await p.evaluate(() => document.documentElement.scrollWidth);
        must(wide <= 390, `${n} is ${wide} wide`);
      }
      await p.setViewportSize({ width: 1360, height: 850 });
    });
    await step('others keep the page they have', async () => {
      const c2 = await b.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1200, height: 800 } }), q = await c2.newPage();
      q.setDefaultTimeout(6000);
      await q.goto(AT);
      await q.fill('[name=key]', nia.secret);
      await q.click('button[type=submit]');
      await q.click('.item [aria-label="Actions for windows.txt"]');
      must(!await q.locator('.menu button:text-is("Edit")').count(), 'no editor');
      await q.keyboard.press('Escape');
      await q.click('.item .name:text-is("windows.txt")');
      await q.waitForSelector('.stage iframe');
      await q.goto(`${AT}/#/explore`);
      await q.waitForTimeout(300);
      must(!await q.locator('.filters').count(), 'no explorer');
      await c2.close();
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
