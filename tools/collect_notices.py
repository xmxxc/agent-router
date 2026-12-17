"""Collect build-target Cargo metadata and materialized Zig package notices."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

NOTICE = re.compile(r'^(licen[cs]e|unlicense|copying|copyright|notices?)(?:$|[-. _])', re.I)
UUCODE = 'uucode-0.2.0-ZZjBPlK5VADj7fdoq7G8LIHzD5o6FSkcBXXrRWr4jnrA'


def notices(directory):
    result = []
    for path in directory.iterdir():
        if path.is_file() and NOTICE.match(path.name):
            result.append(path)
        if path.is_dir() and path.name.lower() in ('licenses', 'licences', 'notices'):
            result.extend(p for p in path.rglob('*') if p.is_file())
    return sorted(result)


def copy_files(paths, source, destination):
    names = []
    for path in sorted(set(paths)):
        relative = path.relative_to(source)
        dest = destination / relative
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, dest)
        names.append(relative.as_posix())
    return names


def collect(prepared, target, out):
    metadata = json.loads(subprocess.check_output([
        'cargo', 'metadata', '--format-version', '1', '--locked', '--offline',
        '--manifest-path', str(prepared / 'Cargo.toml'), '--filter-platform', target,
    ]))
    records = []
    for package in sorted(metadata['packages'], key=lambda p: (p['name'], p['version'])):
        name, version = package['name'], package['version']
        source = Path(package['manifest_path']).parent
        dest = out / 'cargo' / f'{name}-{version}'
        if source in (prepared, prepared / 'crates/herdr', prepared / 'crates/peer'):
            dest.mkdir(parents=True)
            shutil.copyfile(prepared / 'LICENSE-WFC', dest / 'LICENSE-WFC')
            files = ['LICENSE-WFC']
        elif source == prepared / 'crates' / 'ghostty-vt':
            dest.mkdir(parents=True)
            shutil.copyfile(prepared / 'licenses/LICENSE-Herdr', dest / 'LICENSE-Herdr')
            files = ['LICENSE-Herdr']
        else:
            paths = notices(source)
            if package['license_file']:
                paths.append(source / package['license_file'])
            if name == 'curl-sys':
                # The static libcurl source has its own license alongside the bindings.
                paths.append(source / 'curl' / 'COPYING')
            if not paths:
                raise ValueError(f'Inspect missing notices for {name} {version}')
            files = copy_files(paths, source, dest)
        records.append(dict(name=name, version=version, license=package['license'],
                            repository=package['repository'], source=package['source'], notices=files))
    shutil.copyfile(prepared / 'Cargo.lock', out / 'Cargo.lock')
    vendor = prepared / 'vendor/libghostty-vt'
    cache = vendor / 'zig-pkg'
    if not (cache / UUCODE).is_dir():
        raise ValueError(f'Expected pinned uucode package at {cache / UUCODE}')
    zig = []
    for package in sorted(p for p in cache.iterdir() if p.is_dir()):
        destination = out / 'zig' / package.name
        files = copy_files(notices(package), package, destination)
        if package.name == UUCODE:
            # Zig omits the two licenses referenced by uucode's LICENSE.md.
            source = prepared / 'licenses/uucode'
            files.extend(copy_files([source / 'licenses/LICENSE_Bjoern_Hoehrmann',
                                     source / 'licenses/LICENSE_unicode'], source, destination))
        zig.append(dict(package_hash=package.name, notices=files))
    shutil.copyfile(vendor / 'LICENSE', out / 'LICENSE-Ghostty')
    shutil.copyfile(prepared / 'licenses/LICENSE-Herdr', out / 'LICENSE-Herdr')
    copy_files([prepared / 'licenses/LICENSE-simdutf-MIT', prepared / 'licenses/NOTICE-simdutf-isadetection'],
               prepared / 'licenses', out / 'simdutf')
    copy_files([vendor / 'pkg/README.md', vendor / 'pkg/afl++/LICENSE'], vendor, out / 'ghostty')
    provenance = out / 'provenance'
    for path in ('SOURCES.md', 'vendor/INPUTS.sha256', 'vendor/portable-pty.patches.md', 'vendor/libghostty-vt.patches.md',
                 'vendor/libghostty-vt.vendor.json', 'vendor/patches', 'packaging/windows'):
        source = prepared / path
        paths = [p for p in source.rglob('*') if p.is_file()] if source.is_dir() else [source]
        copy_files(paths, prepared, provenance)
    licenses = prepared / 'licenses'
    rgb_notices = copy_files([licenses / 'xorg-rgb/COPYING'], licenses, out)
    index = dict(target=target, cargo=records, zig_materialized=zig,
                 embedded_data=[dict(name='X.Org rgb', version='1.1.0', notices=rgb_notices,
                                     source='https://www.x.org/releases/individual/app/rgb-1.1.0.tar.xz')],
                 cargo_lock_sha256=hashlib.sha256((prepared / 'Cargo.lock').read_bytes()).hexdigest(),
                 scope='Cargo target metadata including build dependencies. Zig package directories describe fetched inputs, not a link map.')
    if '-windows-' in target:
        codex_notices = copy_files([licenses / 'codex/LICENSE', licenses / 'codex/NOTICE'], licenses, out)
        index['adapted_source'] = [dict(
            name='OpenAI Codex', version='0.172.0', license='Apache-2.0',
            commit='3d86e43b075adeba2193ec5c22ac92f55afd82e6',
            source='https://github.com/openai/codex/tree/3d86e43b075adeba2193ec5c22ac92f55afd82e6/codex-rs/uds/src',
            paths=['windows_socket_validation.rs', 'windows_peer.rs'], notices=codex_notices)]
    (out / 'sources.json').write_text(json.dumps(index, indent=2) + '\n', encoding='utf-8')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('target')
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    if args.output.exists():
        parser.error('output must be a new directory')
    with tempfile.TemporaryDirectory(dir=args.output.parent) as tmp:
        stage = Path(tmp) / 'notices'
        stage.mkdir()
        collect(Path(__file__).resolve().parents[1], args.target, stage)
        stage.rename(args.output)
