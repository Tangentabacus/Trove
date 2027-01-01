#!/usr/bin/env python3
"""Writes THIRD-PARTY-LICENSES.txt, which comes with every program: the licences of the libraries inside Trove.

Run deploy/licences.py after a library was added, removed or updated. Needs Rust and Go.
With --check, it only says whether the file names the same libraries as the lock files.
"""
import json, os, re, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / 'THIRD-PARTY-LICENSES.txt'
LINUX = ['x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl', 'i686-unknown-linux-musl']
WINDOWS = ['x86_64-pc-windows-msvc']
SHIPPED = {'trove-server': LINUX, 'trove-client': WINDOWS, 'trove-app': WINDOWS, 'trove-menu': WINDOWS, 'trove-wasm': ['wasm32-unknown-unknown']}
AWAY = [('linux', 'amd64'), ('linux', 'arm64'), ('linux', '386'), ('windows', 'amd64')]
# Parts that no lock file names. Their texts are in deploy/licences.
FIXED = {
    'Rust standard library': 'rust-std.txt',
    'musl (in the programs for Linux)': 'musl.txt',
    'Microsoft WebView2 loader (in the Windows app)': 'webview2-loader.txt',
}
# Published with the licence at the top of the code instead of in a file. Copied from there to deploy/licences.
COPIED = {'qrcodegen': 'qrcodegen.txt'}
# Published without a licence file or a copyright notice, which nobody here should make up.
BARE = {'webview2-com', 'webview2-com-sys'}
MIT = (ROOT / 'deploy/licences/rust-std.txt').read_text().split('\n-- ')[0]
MIT = MIT[MIT.index('Permission'):].strip()


def run(*args, cwd=ROOT, **env):
    return subprocess.run(args, cwd=cwd, env={**os.environ, **env}, check=True, stdout=subprocess.PIPE, text=True).stdout


def texts(directory, licence=None):
    files = [f for f in sorted(directory.iterdir()) if f.is_file() and f.suffix not in ('.go', '.rs')
             and re.match(r'(licen[sc]e|copying|copyright|notice|unlicense|patents)', f.name, re.I)]
    # Where the MIT licence is one of the choices, Trove takes that one.
    if any('mit' in f.name.lower() for f in files) and ' AND ' not in (licence or ''):
        files = [f for f in files if not re.search('apache|unlicense|zlib', f.name, re.I)]
    return [f.read_text(errors='replace').replace('\r\n', '\n').strip('\n').rstrip() for f in files]


def crates():
    known = {(p['name'], p['version']): p for p in json.loads(run('cargo', 'metadata', '--locked', '--format-version', '1'))['packages']}
    used = set()
    for package, targets in SHIPPED.items():
        for target in targets:
            tree = run('cargo', 'tree', '--locked', '-p', package, '-e', 'normal,no-proc-macro', '--target', target, '--prefix', 'none', '-f', '{p}')
            used |= {(name, version[1:]) for name, version, *_ in map(str.split, filter(None, tree.splitlines()))}
    for key in used:
        p = known[key]
        if p['source'] is None:
            continue
        found = texts(Path(p['manifest_path']).parent, p['license'])
        if not found and key[0] in COPIED:
            found = [(ROOT / 'deploy/licences' / COPIED[key[0]]).read_text().rstrip()]
        if not found:
            if key[0] not in BARE or p['license'] != 'MIT':
                sys.exit(f'{key[0]} has no licence text. Look for it at {p["repository"]}, and add it by hand.')
            found = [f'The package names the MIT licence, and has no copyright notice of its own. It comes from\n{p["repository"]}\n\n{MIT}']
        yield f'{key[0]} {key[1]}', p['license'], found


def modules():
    used = set()
    for system, arch in AWAY:
        used |= set(run('go', 'list', '-deps', '-f', '{{with .Module}}{{if not .Main}}{{.Path}} {{.Version}}\t{{.Dir}}{{end}}{{end}}', '.',
                        cwd=ROOT / 'away', GOOS=system, GOARCH=arch, CGO_ENABLED='0').split('\n')) - {''}
    for line in used:
        name, directory = line.split('\t')
        found = texts(Path(directory))
        if not found:
            sys.exit(f'{name} has no licence text. Add one by hand.')
        yield name, None, found
    yield 'Go standard library', None, texts(Path(run('go', 'env', 'GOROOT', cwd=ROOT / 'away').strip()))


def main():
    parts = sorted([*crates(), *modules(), *((n, None, [(ROOT / 'deploy/licences' / f).read_text().rstrip()]) for n, f in FIXED.items())],
                   key=lambda p: p[0].lower())
    names = [f'  {name}' + (f' ({licence})' if licence else '') for name, licence, _ in parts]
    if '--check' in sys.argv:
        there = OUT.read_text().split('\n\n')[1].splitlines()
        if there != names:
            print(*(f'- {n.strip()}' for n in there if n not in names), *(f'+ {n.strip()}' for n in names if n not in there), sep='\n')
            sys.exit('THIRD-PARTY-LICENSES.txt is not up to date. Run deploy/licences.py and commit the file.')
        return
    # Many share a text, so each is there once.
    shared = {}
    for name, _, found in parts:
        for text in found:
            shared.setdefault(' '.join(text.split()), (text, []))[1].append(name)
    out = ['Trove contains these libraries. Their licences follow, each with the libraries it belongs to.\nTrove itself: see LICENSE.', '\n'.join(names)]
    out += ['=' * 80 + '\n' + '\n'.join(dict.fromkeys(names)) + '\n' + '-' * 80 + '\n\n' + text for text, names in shared.values()]
    OUT.write_text('\n\n'.join(out) + '\n')


main()
