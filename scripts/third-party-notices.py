"""Generate THIRD-PARTY-NOTICES.txt from the sources of the locked crates.

Reads Cargo.lock and the crate sources cargo has unpacked into its registry; it needs no network
and runs no cargo command. The crates are those linked into the Windows build: build scripts,
procedural macros and crates of other platforms are left out. A licence text that several crates
share is printed once, below the names of all of them.

Usage:
  python scripts/third-party-notices.py           # writes the file
  python scripts/third-party-notices.py --check   # fails when the file is out of date
"""
import argparse
import os
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTICES = ROOT / 'THIRD-PARTY-NOTICES.txt'
TARGET = 'x86_64-pc-windows-msvc'
TARGET_FLAGS = {'windows', 'panic'}
TARGET_VALUES = {
    ('target_arch', 'x86_64'), ('target_endian', 'little'), ('target_env', 'msvc'),
    ('target_family', 'windows'), ('target_feature', 'crt-static'), ('target_os', 'windows'),
    ('target_pointer_width', '64'), ('target_vendor', 'pc'), ('panic', 'unwind'),
}
LICENSE_FILE = re.compile(r'(?i)^(licen[cs]e|copying|copyright|notice|unlicense)')

# C libraries that a crate compiles into the program: crate, library, version source, licence file.
C_LIBRARIES = [
    ('curl-sys', 'libcurl', 'https://curl.se/', 'curl/COPYING'),
    ('libnghttp2-sys', 'nghttp2', 'https://nghttp2.org/', 'nghttp2/COPYING'),
    ('libz-sys', 'zlib', 'https://zlib.net/', 'src/zlib/LICENSE'),
]

HEADER = '''SSDownload third-party notices
================================

This file lists the software linked into SSDownload with its licence texts, and the
media components SSDownload downloads separately. SSDownload itself is licensed under
the MIT License in LICENSE.txt. scripts/third-party-notices.py writes this file.

Rust crates linked into the application
---------------------------------------
The source of each crate is at https://crates.io/crates/<name>/<version>. Where a crate
offers a choice that includes the MIT License, SSDownload uses it under that license.

'''

C_HEADER = '''
C libraries linked into the application
---------------------------------------

'''

SQLITE = '''  SQLite                       https://www.sqlite.org/

SQLite is in the public domain. Its source files carry this text in place of a legal
notice:

    The author disclaims copyright to this source code.  In place of
    a legal notice, here is a blessing:

       May you do good and not evil.
       May you find forgiveness for yourself and forgive others.
       May you share freely, never taking more than you give.

Rust standard library
---------------------
The application contains the standard library of Rust {rust} (https://www.rust-lang.org/),
Copyright (c) The Rust Project Contributors, under the MIT License, and the parts of
hashbrown, cfg-if and rustc-demangle that belong to it. Its Unicode tables are under the
Unicode License V3. The notices of the whole library are in COPYRIGHT-library.html of the
Rust distribution.

'''

RUST_MIT = '''Copyright (c) The Rust Project Contributors

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.'''

FOOTER = '''Setup program
-------------
SSDownload-<version>-Setup.exe and Uninstall.exe are built with NSIS 3.10
(https://nsis.sourceforge.io/), Copyright (C) 1999-2023 Contributors, under the
zlib/libpng license. The LZMA module of NSIS, Copyright (c) 1999-2006 Igor Pavlov, is
under the Common Public License 1.0 with the exception NSIS states for programs that
only link it.

Media components (downloaded separately, not bundled)
-----------------------------------------------------
SSDownload can install the following programs into the user's application-data folder.
They are separate programs, are not linked into SSDownload and are not included in the
installer or the portable ZIP.

  yt-dlp
    Project/source: https://github.com/yt-dlp/yt-dlp
    Release API: https://api.github.com/repos/yt-dlp/yt-dlp/releases
    Selected asset: yt-dlp.exe from the newest stable release (an install the application
    starts by itself takes the newest one published at least three days earlier)
    License: The Unlicense
    SSDownload hands yt-dlp plugins of its own
    ({plugins}),
    part of SSDownload's source under the MIT License; they are written into a folder for
    each run and are not a part of yt-dlp.

  Deno
    Project/source: https://github.com/denoland/deno
    Release API: https://api.github.com/repos/denoland/deno/releases
    Selected asset: deno-x86_64-pc-windows-msvc.zip from the newest stable release of
    major version 2
    License: MIT

  FFmpeg / ffprobe
    Upstream source: https://ffmpeg.org/ and https://github.com/FFmpeg/FFmpeg
    Windows build provider: https://github.com/FFmpeg-Builds/FFmpeg-Builds
    Release API: https://api.github.com/repos/FFmpeg-Builds/FFmpeg-Builds/releases/tags/latest
    Selected asset: the win64 LGPL shared build of the newest FFmpeg {ffmpeg}.x release branch
    (the newest published release branch while no {ffmpeg}.x branch is published; never a
    master snapshot)
    License: LGPL-3.0-or-later for the selected version-3 LGPL build. SSDownload does not
    install GPL-named builds.
    FFmpeg source and compliance information: https://ffmpeg.org/legal.html

Each file is checked against the SHA-256 published with its release. The release, address,
SHA-256, version and license of each installed component are recorded in current.json in
the tools folder. Each program keeps its own copyright and license; its license files are
in its own release.
'''


def applies(expression):
    """Whether the cfg() expression of a dependency table holds for the Windows build."""
    tokens = re.findall(r'\w+|"[^"]*"|[(),=]', expression)
    position = 0

    def parse():
        nonlocal position
        name = tokens[position]
        position += 1
        following = tokens[position] if position < len(tokens) else ''
        if following == '(':
            position += 1
            parts = []
            while tokens[position] != ')':
                parts.append(parse())
                if tokens[position] == ',':
                    position += 1
            position += 1
            return {'all': all(parts), 'any': any(parts), 'not': not any(parts)}[name]
        if following == '=':
            value = tokens[position + 1].strip('"')
            position += 2
            return (name, value) in TARGET_VALUES
        return name in TARGET_FLAGS

    return parse()


class Crates:
    """The locked crates and the folders of their unpacked sources."""

    def __init__(self):
        self.locked = {}
        for package in tomllib.loads((ROOT / 'Cargo.lock').read_text(encoding='utf-8'))['package']:
            self.locked.setdefault(package['name'], {})[package['version']] = package
        cargo_home = Path(os.environ.get('CARGO_HOME') or Path.home() / '.cargo')
        self.sources = sorted((cargo_home / 'registry' / 'src').glob('*'))

    def folder(self, name, version):
        for source in self.sources:
            if (source / f'{name}-{version}').is_dir():
                return source / f'{name}-{version}'
        raise SystemExit(f'The source of {name} {version} is not in the cargo registry; '
                         'run: cargo fetch --locked')

    def linked(self):
        """(name, version) -> (manifest, folder) of every crate linked into the Windows build."""
        found = {}
        application = tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))
        name = application['package']['name']
        self.visit(application, self.locked[name][application['package']['version']], found)
        return dict(sorted(found.items()))

    def visit(self, manifest, package, found):
        tables = [manifest.get('dependencies', {})]
        for target, table in manifest.get('target', {}).items():
            condition = re.fullmatch(r'cfg\((.*)\)', target, re.S)
            if applies(condition.group(1)) if condition else target == TARGET:
                tables.append(table.get('dependencies', {}))
        names = {entry.get('package', key) if isinstance(entry, dict) else key
                 for table in tables for key, entry in table.items()}
        # Cargo.lock names a version only where it holds several of the crate.
        for name, _, version in (entry.partition(' ') for entry in package.get('dependencies', [])):
            version = version or next(iter(self.locked[name]))
            if name not in names or (name, version) in found:
                continue
            folder = self.folder(name, version)
            child = tomllib.loads((folder / 'Cargo.toml').read_text(encoding='utf-8'))
            library = child.get('lib', {})
            if library.get('proc-macro') or library.get('proc_macro'):
                continue
            found[(name, version)] = (child, folder)
            self.visit(child, self.locked[name][version], found)


def license_files(expression, folder):
    """The licence files that go with the program: only the MIT text where MIT is a choice."""
    files = sorted(path for path in folder.iterdir()
                   if path.is_file() and LICENSE_FILE.match(path.name))
    choices = re.split(r'\s+OR\s+|/', expression)
    mit = [path for path in files if 'mit' in path.name.lower()]
    if len(choices) > 1 and 'MIT' in choices and mit:
        files = mit + [path for path in files if re.match(r'(?i)copyright|notice', path.name)]
    return files


def clean(text):
    return '\n'.join(line.rstrip() for line in text.lstrip('\ufeff').splitlines()).strip('\n')


def notices():
    crates = Crates()
    linked = crates.linked()
    texts = {}

    def add(user, text):
        texts.setdefault(' '.join(text.split()), (clean(text), []))[1].append(user)

    lines = []
    for (name, version), (manifest, folder) in linked.items():
        expression = manifest['package'].get('license', '')
        lines.append(f'  {name:<28} {version:<20} {expression}'.rstrip())
        files = license_files(expression, folder)
        if not files:
            raise SystemExit(f'{name} {version} has no licence file in its source')
        for path in files:
            add(f'{name} {version}', path.read_text(encoding='utf-8'))
    folders = {name: folder for (name, _), (_, folder) in linked.items()}
    libraries = []
    for crate, library, address, path in C_LIBRARIES:
        libraries.append(f'  {library:<28} {address}')
        add(library, (folders[crate] / path).read_text(encoding='utf-8'))
    toolchain = tomllib.loads((ROOT / 'rust-toolchain.toml').read_text(encoding='utf-8'))
    rust = toolchain['toolchain']['channel']
    add(f'Rust standard library {rust}', RUST_MIT)
    source = (ROOT / 'src' / 'tools.rs').read_text(encoding='utf-8')
    ffmpeg = re.search(r'^const FFMPEG_MAJOR: u32 = (\d+);', source, re.M).group(1)
    source = (ROOT / 'src' / 'media' / 'plugin.rs').read_text(encoding='utf-8')
    plugins = re.findall(r'include_bytes!\("(yt_dlp_plugin/\w+\.py)"\)', source)
    footer = FOOTER.replace('{ffmpeg}', ffmpeg).replace(
        '{plugins}', ',\n    '.join(f'src/media/{plugin}' for plugin in plugins))

    parts = [HEADER, '\n'.join(lines), '\n', C_HEADER, '\n'.join(libraries), '\n',
             SQLITE.format(rust=rust), footer, '\nLicense texts\n-------------\n']
    for text, users in texts.values():
        parts.append(f'\n{"=" * 80}\n{wrapped(users)}\n{"-" * 80}\n\n{text}\n')
    return ''.join(parts)


def wrapped(users):
    lines = ['']
    for index, user in enumerate(users):
        entry = user + (',' if index + 1 < len(users) else ':')
        if lines[-1] and len(lines[-1]) + 1 + len(entry) > 80:
            lines.append('')
        lines[-1] += (' ' if lines[-1] else '') + entry
    return '\n'.join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--check', action='store_true')
    arguments = parser.parse_args()
    generated = notices()
    if arguments.check:
        if not NOTICES.is_file() or NOTICES.read_text(encoding='utf-8') != generated:
            sys.exit(f'{NOTICES.name} is out of date; run: python scripts/third-party-notices.py')
        print(f'{NOTICES.name} is up to date.')
        return
    NOTICES.write_text(generated, encoding='utf-8', newline='\n')
    print(f'{NOTICES.name} written.')


if __name__ == '__main__':
    main()
