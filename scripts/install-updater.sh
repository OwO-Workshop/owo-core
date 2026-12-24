#!/usr/bin/env bash
# Bootstrap only the development updater. Enabling is a separate Control action.
set -euo pipefail
umask 077
exec python3 -IB - "$(dirname "$0")" "$@" <<'PY'
import argparse
from datetime import datetime, timezone
import fcntl
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

scripts = Path(sys.argv[1]).resolve()
parser = argparse.ArgumentParser(prog='install-updater.sh')
parser.add_argument('--from', dest='build', type=Path, help='add signed owo and owo-updater to a copy of the current release')
parser.add_argument('--dry-run', action='store_true', help='print launchd definitions without writing or loading them')
args = parser.parse_args(sys.argv[2:])
home = Path.home()
owo_home = Path(os.environ.get('OWO_HOME') or (home / '.owo')).resolve()
global_dir = owo_home / 'global'
root = global_dir / 'releases'
current = root / 'current'


def _build_env():
    env = {k: os.environ[k] for k in ('OWO_DEV_CERT', 'OWO_CODESIGN_IDENTITY', 'CARGO_HOME', 'RUSTUP_HOME') if os.environ.get(k)}
    env['OWO_HOME'] = str(owo_home)
    env['OWO_CTL_SOCK'] = os.environ.get('OWO_CTL_SOCK') or str(global_dir / 'run' / 'owod.sock')
    if os.environ.get('OWO_CODESIGN_IDENTITY') or os.environ.get('OWO_DEV_CERT'):
        env['OWO_CODESIGN_IDENTITY'] = (
            os.environ.get('OWO_CODESIGN_IDENTITY')
            or os.environ.get('OWO_DEV_CERT')
        )
    # Preserve absolute developer tool directories and canonical releases/current/bin,
    # never persisting a relative PATH.
    env['PATH'] = os.pathsep.join(dict.fromkeys([
        str(current / 'bin'),
        str(home / '.cargo/bin'),
        *(p for p in os.get_exec_path() if os.path.isabs(p)),
        '/usr/bin', '/bin', '/usr/sbin', '/sbin',
    ]))
    return env


def _safe_is_file(path):
    try:
        return path.is_file()
    except OSError:
        return False


def _resolve_current_bin(name, subdir, prefer_canonical=True):
    canon = current / subdir / name
    legacy = current / name
    if _safe_is_file(canon):
        return canon
    if _safe_is_file(legacy):
        return legacy
    return canon if prefer_canonical else legacy


def _build_jobs(env, prefer_canonical=True):
    prefix = _resolve_current_bin('owo-updater', 'libexec', prefer_canonical=prefer_canonical)
    owo_cli = _resolve_current_bin('owo', 'bin', prefer_canonical=prefer_canonical)
    return [
        dict(Label='dev.owo.updater', AssociatedBundleIdentifiers=['dev.owo.mux'],
             ProgramArguments=[str(prefix)],
             EnvironmentVariables=dict(env, OWO_UPDATER_EXEC=str(prefix)),
             KeepAlive=True, AbandonProcessGroup=True, ProcessType='Background'),
        dict(Label='dev.owo.updater.check', AssociatedBundleIdentifiers=['dev.owo.mux'],
             ProgramArguments=[str(owo_cli), 'updater', 'check'],
             EnvironmentVariables=env, StartCalendarInterval={'Minute': 0}, ProcessType='Background'),
    ]


env = _build_env()
if args.dry_run:
    print(json.dumps(_build_jobs(env, prefer_canonical=True), indent=2))
    sys.exit(0)

launchctl_policy = os.environ.get('OWO_LAUNCHCTL', '')
if launchctl_policy:
    sys.exit(f'Refusing launchctl under OWO_LAUNCHCTL={launchctl_policy}.')

release = current.resolve(strict=True)
has_owod = (release / 'bin' / 'owod').is_file() or (release / 'owod').is_file()
if not current.is_symlink() or release.parent != root or not has_owod:
    sys.exit('Expected a managed OwO development release. Stage one with scripts/dev-swap.sh.')

lock_flags = os.O_CREAT | os.O_RDWR
if hasattr(os, 'O_NOFOLLOW'):
    lock_flags |= os.O_NOFOLLOW
lock_fd = os.open(root / '.activate.lock', lock_flags, 0o600)
lock = os.fdopen(lock_fd, 'a+')
try:
    fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit('An update is already running. Wait for owo updater status to show idle.')

domain = f'gui/{os.getuid()}'
agents = home / 'Library/LaunchAgents'
agents.mkdir(parents=True, exist_ok=True)
helpers = ('cutting-edge-worker.sh', 'cutting_edge.py')
binaries = ('owo', 'owo-updater')
is_canonical_release = (release / 'bin').is_dir()


def next_chronological_id(releases_dir):
    ts = datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    prefix = f'{ts}-'
    max_seq = 0
    for entry in releases_dir.iterdir():
        if entry.name.startswith(prefix):
            part = entry.name[len(prefix):].split('-', 1)[0]
            if part.isdigit():
                max_seq = max(max_seq, int(part))
    seq = max_seq + 1
    while (releases_dir / f'{ts}-{seq:04d}-000000000000').exists():
        seq += 1
    return f'{ts}-{seq:04d}-000000000000'


def persist_updater_env(target_dir, env_map):
    target_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
    dest = target_dir / 'updater-env.json'
    if dest.is_symlink():
        sys.exit(f'Refusing symlink {dest}.')
    fd, tmp_name = tempfile.mkstemp(prefix='.updater-env.', dir=target_dir)
    tmp_path = Path(tmp_name)
    try:
        os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as fh:
            json.dump(env_map, fh, indent=2, sort_keys=True)
            fh.write('\n')
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, dest)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def verify(directory):
    for binary in binaries:
        path = (directory / ('bin' if binary == 'owo' else 'libexec') / binary)
        if not path.is_file():
            path = directory / binary
        subprocess.run(['codesign', '--verify', '--strict', path], check=True)
    for item in binaries + helpers:
        subdir = 'bin' if item == 'owo' else 'libexec'
        path = directory / subdir / item
        if not path.is_file():
            path = directory / item
        if not path.is_file() or not os.access(path, os.X_OK):
            sys.exit(f'Missing executable {item}. Build both binaries and pass --from DIR.')


candidate = None
if args.build:
    if is_canonical_release:
        candidate = root / next_chronological_id(root)
        candidate.mkdir(mode=0o700)
    else:
        candidate = Path(tempfile.mkdtemp(prefix='updater-', dir=root))
    try:
        shutil.copytree(release, candidate, symlinks=True, dirs_exist_ok=True)
        if is_canonical_release:
            for dname in ('bin', 'libexec'):
                d = candidate / dname
                if d.is_symlink() or (d.exists() and not d.is_dir()):
                    sys.exit(f'Expected a local {dname} directory.')
                d.mkdir(mode=0o700, exist_ok=True)
            for name in binaries + helpers:
                src = (args.build if name in binaries else scripts) / name
                dst = candidate / ('bin' if name == 'owo' else 'libexec') / name
                dst.unlink(missing_ok=True)
                shutil.copyfile(src, dst)
                dst.chmod(0o700)
                # Remove any stale root-level or libexec/owo duplicate.
                (candidate / name).unlink(missing_ok=True)
            (candidate / 'libexec' / 'owo').unlink(missing_ok=True)
            old_meta = {}
            meta_file = release / 'release.json'
            if meta_file.is_file() and not meta_file.is_symlink():
                try:
                    loaded = json.loads(meta_file.read_text(encoding='utf-8'))
                    if isinstance(loaded, dict):
                        old_meta = loaded
                except (OSError, ValueError):
                    pass
            (candidate / 'release.json').write_text(
                json.dumps({
                    'schema_version': 1,
                    'release_id': candidate.name,
                    'created_unix_ms': int(time.time() * 1000),
                    'source': 'install-updater',
                    'previous_release_id': release.name,
                    'commits': dict(old_meta.get('commits') or {}),
                    'apps': dict(old_meta.get('apps') or {}),
                }, indent=2, sort_keys=True) + '\n',
                encoding='utf-8',
            )
            os.chmod(candidate / 'release.json', 0o600)
        else:
            for name in binaries + helpers:
                path = candidate / name
                path.unlink(missing_ok=True)
                shutil.copyfile((args.build if name in binaries else scripts) / name, path)
                path.chmod(0o700)
                mirror = candidate / 'libexec'
                if name in binaries:
                    if mirror.is_symlink() or (mirror.exists() and not mirror.is_dir()):
                        sys.exit('Expected a local libexec directory.')
                    mirror.mkdir(mode=0o700, exist_ok=True)
                    (mirror / name).unlink(missing_ok=True)
                    os.link(path, mirror / name)
        verify(candidate)
        with tempfile.TemporaryDirectory(dir=root) as temp:
            link = Path(temp) / 'current'
            link.symlink_to(candidate.name)
            if current.resolve() != release:
                sys.exit('Release changed during setup. Retry once the other installation has finished.')
            os.replace(link, current)
    finally:
        if current.resolve() != candidate:
            shutil.rmtree(candidate, ignore_errors=True)
    print(f'Previous release retained at {release}')
else:
    verify(current)

jobs = _build_jobs(env, prefer_canonical=is_canonical_release)
persist_updater_env(global_dir, env)


def write_job(path, data):
    with tempfile.TemporaryDirectory(dir=agents) as temp:
        staged = Path(temp) / path.name
        staged.write_bytes(data)
        os.replace(staged, path)


def loaded(target):
    return subprocess.run(['launchctl', 'print', target], capture_output=True).returncode == 0


previous = []
try:
    for job in jobs:
        label = job['Label']
        target = f'{domain}/{label}'
        file = agents / f'{label}.plist'
        original = file.read_bytes() if file.exists() else None
        active = loaded(target)
        if active:
            subprocess.run(['launchctl', 'bootout', target], check=True)
        previous.append((target, file, original, active))
        write_job(file, plistlib.dumps(job))
        subprocess.run(['launchctl', 'bootstrap', domain, file], check=True)
except (OSError, subprocess.CalledProcessError) as error:
    print(f'Updater installation failed ({error}). Restoring previous jobs.', file=sys.stderr)
    if args.build and candidate is not None and current.resolve() == candidate:
        with tempfile.TemporaryDirectory(dir=root) as temp:
            link = Path(temp) / 'current'
            link.symlink_to(release.name)
            os.replace(link, current)
        shutil.rmtree(candidate, ignore_errors=True)
    for target, file, original, active in reversed(previous):
        try:
            if loaded(target):
                subprocess.run(['launchctl', 'bootout', target], check=True)
            if original is None:
                file.unlink(missing_ok=True)
            else:
                write_job(file, original)
                if active:
                    subprocess.run(['launchctl', 'bootstrap', domain, file], check=True)
        except (OSError, subprocess.CalledProcessError) as rollback_error:
            print(f'Check {target} manually ({rollback_error}).', file=sys.stderr)
    sys.exit('Check launchctl in the logged-in desktop account, then retry.')
print('Installed. Inspect with owo updater status and opt in with owo updater enable.')
PY
