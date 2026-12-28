"""Materialize/verify ONE leaf substitution in an immutable commit; never modifies a checkout.

prepare REPO FULL_COMMIT PRIVATE_PARENT --ci-root CI_CONSUMER_CHECKOUT -> JSON for both trees.
verify REPO FULL_COMMIT PAIR --ci-root CI_CONSUMER_CHECKOUT --expect-seal SEAL after both builds.
Build the returned tree in an EXTERNAL target dir with ordinary `cargo build --locked
--offline --manifest-path TREE/cli/Cargo.toml --bin oms` and the same release/dev profile
as its independent ordinary comparator. `verify` again after build. No source/lock/env
rewrites, compiler wrapper, test cfg, test features, or injected dependencies.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile

LEAF = 'core/src/client/restricted_budget/wire/enrolled_socket.rs'
FIXED = 'cli/tests/swarm_tui_fixture/enrolled_socket.rs'
MODULES = ('agents_md_loader', 'apply_patch', 'base_system_prompt', 'edit_file',
           'output_limit', 'read_before_write', 'session_title', 'skills_loader')
OUTPUTS = {f'std_modules/{n}/{n}.wasm' for n in MODULES}
INPUT_ROOTS = ('std_modules', 'sdk/rust', 'core/wit', 'protocol')



def check(condition, message):
    if not condition:
        raise ValueError(message)


def private_dir(path):
    # Check before resolving; do not grant write access through a caller's symlink.
    check(path.is_absolute() and path.resolve(strict=True) == path, 'expected literal absolute directory')
    for parent in path.parents:
        m = parent.stat()
        check(m.st_uid in (0, os.getuid()) and (not m.st_mode & 0o022 or m.st_mode & stat.S_ISVTX),
              'unprotected ancestor of private build directory')
    info = path.stat()
    check(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077,
          'the witness directory must be owned, private (0700) and not a symlink')


def git(repo, *args, **kw):
    # Read local objects directly; never inherit GIT_DIR/alternate/worktree overrides.
    return subprocess.run(['git', '-C', str(repo), *args], check=True,
                          env={'PATH': os.defpath, 'GIT_CONFIG_NOSYSTEM': '1',
                               'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_NO_REPLACE_OBJECTS': '1'}, **kw)


def objects(repo, oid):
    check(bool(re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}', oid)), 'full commit ID required')
    check(git(repo, 'rev-parse', '--verify', oid + '^{commit}', capture_output=True, text=True)
          .stdout.strip() == oid, 'not the exact commit')
    entries = {}
    for line in git(repo, 'ls-tree', '-rz', oid, capture_output=True).stdout.rstrip(b'\0').split(b'\0'):
        header, name = line.split(b'\t', 1)
        mode, kind, blob = header.decode('ascii').split()
        name = os.fsdecode(name)
        check(kind == 'blob' and mode in ('100644', '100755', '120000'), 'unsupported Git tree entry')
        check(not name.startswith('/') and all(p not in ('', '.', '..', '.git') for p in name.split('/')),
              'untrusted pathname')
        entries[name] = (mode, blob)
    check(entries.get(LEAF, (None,))[0] == entries.get(FIXED, (None,))[0] == '100644'
          and entries[LEAF] != entries[FIXED], 'exact ordinary and fixture leaves required')
    return entries


def read_entry(path, root, mode):
    m = path.lstat()
    if mode == '120000':
        check(stat.S_ISLNK(m.st_mode) and path.resolve(strict=True).is_relative_to(root),
              f'link changed or escapes source: {path.relative_to(root)}')
        return os.fsencode(os.readlink(path))
    check(stat.S_ISREG(m.st_mode) and m.st_nlink == 1 and bool(m.st_mode & 0o111) == (mode == '100755'),
          f'unexpected file type/mode/link count: {path.relative_to(root)}')
    return path.read_bytes()


def blob_id(data, oid):
    h = hashlib.new('sha1' if len(oid) == 40 else 'sha256')
    h.update(f'blob {len(data)}\0'.encode()); h.update(data)
    return h.hexdigest()


def built_inputs(root, entries, oid):
    # Use the clean CI consumer checkout after it installed its trusted, same-run
    # std-modules artifact. Do not infer build provenance from the bytes alone.
    check(root.is_absolute() and root.resolve(strict=True) == root, 'literal CI consumer checkout required')
    wanted = {k: v for k, v in entries.items() if k.startswith(tuple(p+'/' for p in INPUT_ROOTS))}
    check({k for k in wanted if k.endswith('.wasm')} == OUTPUTS, 'unexpected module output set')
    paths = set()
    for prefix in INPUT_ROOTS:
        base = root/prefix
        check(base.is_dir() and base.resolve(strict=True) == base, 'untrusted component source root')
        for path in base.rglob('*'):
            if not stat.S_ISDIR(path.lstat().st_mode):
                paths.add(path.relative_to(root).as_posix())
    check(paths == wanted.keys(), 'CI source set changed; use the clean consumer (not a compiler target directory)')
    outputs, sources = {}, []
    for name, (mode, blob) in sorted(wanted.items()):
        path = root/name
        if name in OUTPUTS:
            check(mode == '100644' and path.resolve(strict=True) == path and path.stat().st_size <= 8 * 1024**2,
                  'component must be a bounded regular file at its fixed path')
            data = read_entry(path, root, mode)
            check(data.startswith(b'\0asm\x0d\0\x01\0'), 'built file is not a WebAssembly component')
            outputs[name] = data
        else:
            check(blob_id(read_entry(path, root, mode), oid) == blob, f'CI source not pinned: {name}')
            sources.append((name, mode, blob))
    digest = hashlib.sha256(json.dumps(sources, ensure_ascii=True, separators=(',', ':')).encode()).hexdigest()
    return outputs, digest


def verify(tree, entries, oid, outputs, twin):
    private_dir(tree)
    expected = dict(entries)
    if twin:
        expected[LEAF] = expected[FIXED]
    for name, data in outputs.items():
        expected[name] = ('100644', blob_id(data, oid))
    dirs = {str(p) for name in expected for p in Path(name).parents}
    found = set()
    for path in tree.rglob('*'):
        name = path.relative_to(tree).as_posix()
        if stat.S_ISDIR(path.lstat().st_mode):
            check(name in dirs, f'unlisted source directory: {name}')
            continue
        check(name in expected, f'unlisted file {name}')
        mode, wanted = expected[name]
        check(blob_id(read_entry(path, tree, mode), oid) == wanted, f'content differs from allowlist: {name}')
        found.add(name)
    check(found == expected.keys(), 'incomplete source snapshot')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=['prepare', 'verify'])
    parser.add_argument('repo', type=Path)
    parser.add_argument('commit')
    parser.add_argument('directory', type=Path)
    parser.add_argument('--ci-root', type=Path, required=True, help='clean consumer checkout after std-modules installation')
    parser.add_argument('--expect-seal', help='digest emitted before building this exact pair; required for verify')
    args = parser.parse_args()
    repo, directory = args.repo.resolve(strict=True), args.directory
    private_dir(directory)
    check(not directory.is_relative_to(repo) and not repo.is_relative_to(directory),
          'the private destination and source checkout must be disjoint')
    entries = objects(repo, args.commit)
    outputs, source_digest = built_inputs(args.ci_root, entries, args.commit)
    check(not directory.is_relative_to(args.ci_root) and not args.ci_root.is_relative_to(directory),
          'CI inputs and private destination must be disjoint')
    component_hashes = {k: hashlib.sha256(v).hexdigest() for k, v in sorted(outputs.items())}
    seal = hashlib.sha256(json.dumps([args.commit, entries[LEAF], entries[FIXED], source_digest, component_hashes],
                                     separators=(',', ':')).encode()).hexdigest()
    if args.mode == 'verify':
        check(args.expect_seal == seal, 'component/source receipt does not match the prebuild seal')
    if args.mode == 'prepare':
        check(args.expect_seal is None, 'prepare emits rather than accepts the seal')
        pair = Path(tempfile.mkdtemp(prefix='oms199-fixed-stream-', dir=directory))
        ordinary = pair/'ordinary'; ordinary.mkdir(mode=0o700)
        with tempfile.TemporaryFile(dir=directory) as archive:
            git(repo, 'archive', '--format=tar', args.commit, stdout=archive)
            archive.seek(0)
            with tarfile.open(fileobj=archive, mode='r:') as tar:
                check(all(m.isdir() or m.isreg() or m.issym() for m in tar), 'unexpected archive entry')
                tar.extractall(ordinary, filter='data')
        verify(ordinary, entries, args.commit, {}, False)
        for name, data in outputs.items():
            (ordinary/name).write_bytes(data)
        twin = pair/'twin'; shutil.copytree(ordinary, twin, symlinks=True)
        (twin/LEAF).write_bytes((twin/FIXED).read_bytes())
    else:
        pair = directory; ordinary = pair/'ordinary'; twin = pair/'twin'
    verify(ordinary, entries, args.commit, outputs, False)
    verify(twin, entries, args.commit, outputs, True)
    print(json.dumps(dict(pair=str(pair), ordinary=str(ordinary), tree=str(twin), commit=args.commit,
                          tracked=len(entries), changed=[LEAF], seal=seal, ordinary_blob=entries[LEAF][1],
                          twin_blob=entries[FIXED][1], component_inputs_sha256=source_digest,
                          components_sha256=component_hashes,
                          lock_sha256=hashlib.sha256((twin/'cli/Cargo.lock').read_bytes()).hexdigest())))


if __name__ == '__main__':
    main()
