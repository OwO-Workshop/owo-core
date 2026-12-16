#!/usr/bin/env python3
"""One update pass for the opt-in development channel. The Control service owns scheduling."""
import fcntl
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PRODUCTS = {'core': 'owod', 'speak': 'owo-speak', 'macros': 'owo-macrosd'}
APPS = {'core': 'OwO Mux.app', 'speak': 'OwO Speak.app', 'macros': 'OwO Macros.app'}
CORE_APPS = ('OwO Mux.app', 'OwO Buddy.app')
BINARY_APPS = {
    'owo-mux': 'OwO Mux.app',
    'owo-buddy-app': 'OwO Buddy.app',
    'owo-speak': 'OwO Speak.app',
    'owo-macrosd': 'OwO Macros.app',
}


def resolve_identity(env=None):
    mapping = os.environ if env is None else env
    return mapping.get('OWO_CODESIGN_IDENTITY') or mapping.get('OWO_DEV_CERT') or 'Apple Development'


IDENTITY = resolve_identity()
ERRORS = (OSError, RuntimeError, ValueError, KeyError, TypeError, subprocess.SubprocessError)


def query(*args, cwd=None, timeout=30):
    env = None
    if args[0] == 'git':
        env = dict(os.environ, GIT_TERMINAL_PROMPT='0', GIT_CONFIG_GLOBAL=os.devnull,
                   GIT_CONFIG_NOSYSTEM='1')
    result = subprocess.run(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, check=True, timeout=timeout, text=True)
    return result.stdout.strip()


def remote(product):
    return f'https://github.com/OwO-Workshop/owo-{product}.git'


def head(product):
    match = re.fullmatch(r'([a-f0-9]{40})\s+HEAD', query('git', 'ls-remote', remote(product), 'HEAD'))
    if not match:
        raise RuntimeError('invalid default branch response')
    return match[1]


def fetch(product, revision, source):
    query('git', 'init', '-q', source)
    query('git', 'fetch', '--no-tags', '--depth=1', remote(product), revision, cwd=source, timeout=180)
    query('git', 'checkout', '-q', '--detach', 'FETCH_HEAD', cwd=source)
    if query('git', 'rev-parse', 'HEAD', cwd=source) != revision:
        raise RuntimeError('unexpected checkout')


def link_binary(destination, binary, source):
    alias = destination / binary
    if alias != source:
        alias.unlink(missing_ok=True)
        alias.symlink_to(source.relative_to(destination))
    dest_resolved = destination.resolve()
    for directory in ('libexec', 'Contents/MacOS'):
        folder = destination / directory
        if folder.is_symlink() or folder.resolve() != dest_resolved / directory:
            raise RuntimeError('unsupported linked installation directory')
        if directory == 'libexec':
            if folder.exists() and not folder.is_dir():
                raise RuntimeError('unsupported linked installation directory')
            folder.mkdir(mode=0o700, exist_ok=True)
        target = folder / binary
        if folder.is_dir() and (directory == 'libexec' or target.exists()):
            target.unlink(missing_ok=True)
            os.link(source, target)


def stage_manifests(source, destination):
    """Overwrite Core component manifests from the freshly fetched source tree."""
    dest_resolved = destination.resolve()
    components_dir = destination
    for part in ('share', 'owo', 'components'):
        components_dir = components_dir / part
        if components_dir.is_symlink() or components_dir.resolve() != dest_resolved / components_dir.relative_to(destination):
            raise RuntimeError('unsupported linked component manifest directory')
        if components_dir.exists() and not components_dir.is_dir():
            raise RuntimeError('unsupported component manifest directory')
        components_dir.mkdir(mode=0o700, exist_ok=True)
    manifests = sorted((source / 'crates').glob('*/owo-component.json'))
    if not manifests:
        raise RuntimeError('missing workspace component manifests')
    seen = set()
    for manifest_path in manifests:
        data = json.loads(manifest_path.read_text(encoding='utf-8'))
        service_id = data.get('service_id') if isinstance(data, dict) else None
        if not isinstance(service_id, str) or not re.fullmatch(r'[a-z0-9-]+', service_id):
            raise RuntimeError(f'invalid component service_id in {manifest_path.parent.name}')
        if service_id in seen:
            raise RuntimeError(f'duplicate component service_id: {service_id}')
        seen.add(service_id)
        target = components_dir / f'{service_id}.json'
        target.unlink(missing_ok=True)
        shutil.copyfile(manifest_path, target)
        target.chmod(0o600)


def _ensure_safe_dir(base, parts):
    base_resolved = base.resolve()
    cur = base
    for part in parts:
        cur = cur / part
        if cur.is_symlink() or cur.resolve() != base_resolved / cur.relative_to(base):
            raise RuntimeError('unsupported linked pack directory')
        if cur.exists() and not cur.is_dir():
            raise RuntimeError('unsupported pack directory')
        cur.mkdir(mode=0o700, exist_ok=True)
    return cur


def _copy_pack_tree(src, dst):
    if dst.is_symlink():
        raise RuntimeError('unsupported linked pack entry')
    tmp_dir = Path(tempfile.mkdtemp(prefix=f'.{dst.name}.tmp.', dir=dst.parent))
    tmp_dir.chmod(0o700)
    backup_dir = None
    try:
        for dirpath, dirnames, filenames in os.walk(src, followlinks=False):
            rel = Path(dirpath).relative_to(src)
            cur = tmp_dir / rel
            cur.mkdir(mode=0o700, exist_ok=True)
            for d in dirnames:
                sub = Path(dirpath) / d
                if sub.is_symlink():
                    raise RuntimeError('symlink disallowed in pack source')
                (cur / d).mkdir(mode=0o700, exist_ok=True)
            for f in filenames:
                fp = Path(dirpath) / f
                if fp.is_symlink():
                    raise RuntimeError('symlink disallowed in pack source')
                target = cur / f
                shutil.copyfile(fp, target)
                target.chmod(0o600)
        if dst.exists():
            backup_dir = Path(tempfile.mkdtemp(prefix=f'.{dst.name}.old.', dir=dst.parent))
            backup_dir.rmdir()
            os.replace(dst, backup_dir)
        os.replace(tmp_dir, dst)
        tmp_dir = None
        if backup_dir is not None and backup_dir.exists():
            shutil.rmtree(backup_dir, ignore_errors=True)
    except Exception:
        if backup_dir is not None and backup_dir.exists() and not dst.exists():
            try:
                os.replace(backup_dir, dst)
            except OSError:
                pass
        if tmp_dir is not None and tmp_dir.exists():
            shutil.rmtree(tmp_dir, ignore_errors=True)
        raise


def stage_packs(source, destination):
    """Stage shipped runtime biome and buddy packs into destination/share/owo/."""
    src_biomes = source / 'spec' / 'packs' / 'biomes'
    if src_biomes.is_dir():
        rel_biomes = _ensure_safe_dir(destination, ('share', 'owo', 'packs', 'biomes'))
        for entry in sorted(src_biomes.iterdir()):
            if not entry.is_dir() or entry.is_symlink() or entry.name == 'starter-temple':
                continue
            if not (entry / 'biome.json').is_file():
                continue
            _copy_pack_tree(entry, rel_biomes / entry.name)

    src_buddies = source / 'spec' / 'buddies'
    if src_buddies.is_dir():
        rel_buddies = _ensure_safe_dir(destination, ('share', 'owo', 'buddies'))
        for entry in sorted(src_buddies.iterdir()):
            if not entry.is_dir() or entry.is_symlink() or not (entry / 'buddy.json').is_file():
                continue
            _copy_pack_tree(entry, rel_buddies / entry.name)


def sync_live_packs(release_dir, owo_home):
    """Sync staged biome and buddy packs from a release into $OWO_HOME."""
    staged_biomes = release_dir / 'share' / 'owo' / 'packs' / 'biomes'
    if staged_biomes.is_dir():
        live_biomes = _ensure_safe_dir(owo_home, ('packs', 'biomes'))
        for entry in sorted(staged_biomes.iterdir()):
            if entry.is_dir() and not entry.is_symlink() and (entry / 'biome.json').is_file():
                _copy_pack_tree(entry, live_biomes / entry.name)

    staged_buddies = release_dir / 'share' / 'owo' / 'buddies'
    if staged_buddies.is_dir():
        live_buddies = _ensure_safe_dir(owo_home, ('buddy', 'global', 'buddies'))
        for entry in sorted(staged_buddies.iterdir()):
            if entry.is_dir() and not entry.is_symlink() and (entry / 'buddy.json').is_file():
                _copy_pack_tree(entry, live_buddies / entry.name)


def stage(product, source, destination):
    """Build entirely inside the disposable checkout and private release copy."""
    def run(*args):
        with (source.parent / 'build.log').open('ab') as log:
            subprocess.run(args, cwd=source, env=dict(os.environ, OWO_CODESIGN_IDENTITY=IDENTITY,
                           CARGO_TARGET_DIR=str(source / 'target')), timeout=1200, check=True,
                           stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)

    def sign(path):
        run('codesign', '--force', '--timestamp=none', '--sign', IDENTITY, path)
        run('codesign', '--verify', '--deep', '--strict', path)

    app_names = CORE_APPS if product == 'core' else (APPS[product],)
    for app_name in app_names:
        app = destination / app_name
        if app.exists():
            if (app / 'Contents/Library/SystemExtensions').exists():
                raise RuntimeError('development builds cannot replace a system extension')
            shutil.rmtree(app)

    if product == 'core':
        if (source / 'scripts/fetch-libghostty-vt.sh').is_file():
            run('bash', 'scripts/fetch-libghostty-vt.sh')
        run('cargo', 'build', '--workspace', '--locked', '--release', '--bins')
        for path in (source / 'target/release').iterdir():
            if path.is_file() and os.access(path, os.X_OK) and re.fullmatch('owo[a-z0-9-]*', path.name):
                target = destination / path.name
                target.unlink(missing_ok=True)
                shutil.copyfile(path, target)
                target.chmod(0o700)
                sign(target)
                link_binary(destination, path.name, target)
        for name in ('owo', 'owod', 'owo-updater', 'owo-mux', 'owo-ptyd', 'owo-buddy-app'):
            if not os.access(source / 'target/release' / name, os.X_OK):
                raise RuntimeError('missing core executable')
        for name in ('cutting-edge-worker.sh', 'cutting_edge.py'):
            target = destination / name
            target.unlink(missing_ok=True)
            shutil.copyfile(source / 'scripts' / name, target)
            target.chmod(0o700)
        stage_manifests(source, destination)
        stage_packs(source, destination)
        run('bash', 'scripts/package-mux-app.sh', '--binary', destination / 'owo-mux', '--out', destination)
        sign(destination / 'OwO Mux.app')
        run('bash', 'scripts/package-buddy-app.sh', '--no-sign', '--binary', destination / 'owo-buddy-app', '--out', destination)
        sign(destination / 'OwO Buddy.app')
        return

    app = destination / APPS[product]
    binary = PRODUCTS[product]
    targets = [binary] + (['owo-core-xpc'] if product == 'speak' else [])
    for name in targets:
        run('swift', 'build', '-c', 'release', '--product', name)
    run('bash', 'scripts/bundle-app.sh', *(source / '.build/release' / name for name in targets), destination)
    if product == 'macros':
        sign(app)
    else:
        run('codesign', '--verify', '--deep', '--strict', app)
    link_binary(destination, binary, app / 'Contents/MacOS' / binary)


# The independent PTY host owns live child processes. Never signal it. It reconnects
# when the hub returns and uses the newly staged binary at its next normal start.
CORE_SERVICES = {'owod': None, 'owo-authd': 'auth', 'owo-stats': 'stats',
                 'owo-hw-broker': 'hw', 'owo-buddyd': 'buddy',
                 'owo-buddy-app': None, 'owo-mux': 'mux'}
LAUNCHD_LABELS = {'owod': 'dev.owo.owod', 'owo-authd': 'dev.owo.authd',
                  'owo-stats': 'dev.owo.stats', 'owo-hw-broker': 'dev.owo.hw-broker',
                  'owo-buddyd': 'dev.owo.buddyd'}


def running(root, services):
    """Limit process ownership to exact release paths for this user and installation."""
    matches = {}
    for line in query('ps', '-ww', '-U', str(os.getuid()), '-o', 'pid=,comm=').splitlines():
        pid, path = line.strip().split(None, 1)
        exe = Path(path)
        binary = exe.name
        if root not in exe.parents and exe.is_absolute() and str(exe).startswith(('/var/', '/tmp/')):
            exe = Path('/private' + path)
        if binary not in services or root not in exe.parents:
            continue
        release, *parts = exe.relative_to(root).parts
        if not release or release in ('.', '..'):
            continue
        relative = '/'.join(parts)
        allowed = {binary, 'libexec/' + binary}
        if binary in BINARY_APPS:
            allowed.add(f'{BINARY_APPS[binary]}/Contents/MacOS/{binary}')
        if relative not in allowed:
            continue
        if binary in matches:
            raise RuntimeError('ambiguous running installation')
        args = query('ps', '-ww', '-p', pid, '-o', 'args=')
        if not (args == path or args.startswith(path + ' ')):
            raise RuntimeError('unrecognized process arguments')
        flags = args[len(path):].split()
        if '--socket' in flags and binary != 'owod':
            raise RuntimeError('custom socket in use')
        matches[binary] = (int(pid), Path(path), relative, flags)
    return matches


def stop(pid, exe):
    if query('ps', '-p', str(pid), '-o', 'comm=') != str(exe):
        raise RuntimeError('process changed during update')
    os.kill(pid, signal.SIGTERM)
    for _ in range(100):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(.1)
    raise RuntimeError('service did not stop cleanly')


LAUNCH_ENV_VARS = ('OWO_HOME', 'OWO_CTL_SOCK')
LAUNCH_DISCOVER_ATTEMPTS = 60
LAUNCH_DISCOVER_INTERVAL = 0.05


def app_bundle(exe):
    if sys.platform != 'darwin':
        return None
    path = Path(exe)
    if (len(path.parents) >= 3 and path.parent.name == 'MacOS'
            and path.parents[1].name == 'Contents'
            and path.parents[2].suffix == '.app'):
        bundle = path.parents[2]
        if not bundle.is_symlink() and (bundle / 'Contents/Info.plist').is_file():
            return bundle
    return None


def _same_exe(reported, target):
    reported = reported.strip()
    if not reported:
        return False
    target_path = Path(target)
    if reported == str(target_path):
        return True
    rep_path = Path(reported)
    if not rep_path.is_absolute() or rep_path.name != target_path.name:
        return False
    try:
        return rep_path.resolve() == target_path.resolve()
    except (OSError, RuntimeError):
        return False


def _pids_for_exe(exe):
    pids = set()
    for line in query('ps', '-ww', '-U', str(os.getuid()), '-o', 'pid=,comm=').splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) == 2 and parts[0].isdigit() and _same_exe(parts[1], exe):
            pids.add(int(parts[0]))
    return pids


class _LaunchedApp:
    """Process handle for a macOS .app bundle launched via LaunchServices."""

    def __init__(self, exe, before_pids):
        self._exe = Path(exe)
        self._pid = None
        self._before_pids = before_pids
        self._returncode = None

    def _resolve_pid(self):
        if self._returncode is not None:
            return None
        if self._pid is None:
            try:
                new_pids = _pids_for_exe(self._exe) - self._before_pids
            except ERRORS:
                return None
            if new_pids:
                self._pid = min(new_pids)
        return self._pid

    def _is_alive(self, pid):
        try:
            output = query('ps', '-ww', '-p', str(pid), '-o', 'uid=,comm=')
        except ERRORS:
            return False
        parts = output.strip().split(None, 1)
        if len(parts) != 2 or not parts[0].isdigit() or int(parts[0]) != os.getuid():
            return False
        return _same_exe(parts[1], self._exe)

    def poll(self):
        if self._returncode is not None:
            return self._returncode
        pid = self._resolve_pid()
        if pid is None:
            return 1
        if self._is_alive(pid):
            return None
        self._returncode = 0
        return 0

    def terminate(self):
        pid = self._resolve_pid()
        if pid is None:
            return
        if not self._is_alive(pid):
            self._returncode = 0
            return
        try:
            os.kill(pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            self._returncode = 0

    def wait(self, timeout=None):
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            code = self.poll()
            if code is not None:
                return code
            if deadline is not None and time.monotonic() >= deadline:
                raise subprocess.TimeoutExpired(cmd=[str(self._exe)], timeout=timeout)
            time.sleep(0.1)


def _open_command(bundle, flags):
    cmd = ['/usr/bin/open', '-n', '-g']
    for var in LAUNCH_ENV_VARS:
        value = os.environ.get(var)
        if value:
            cmd.extend(['--env', f'{var}={value}'])
    cmd.append(str(bundle))
    if flags:
        cmd.append('--args')
        cmd.extend(flags)
    return cmd


def start(exe, flags):
    bundle = app_bundle(exe)
    if bundle is not None:
        before = _pids_for_exe(exe)
        subprocess.run(_open_command(bundle, flags), cwd=Path.home(),
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, check=True, timeout=15)
        app = _LaunchedApp(exe, before)
        for attempt in range(LAUNCH_DISCOVER_ATTEMPTS):
            if app._resolve_pid() is not None:
                break
            if attempt + 1 < LAUNCH_DISCOVER_ATTEMPTS:
                time.sleep(LAUNCH_DISCOVER_INTERVAL)
        return app
    return subprocess.Popen([exe, *flags], cwd=Path.home(), start_new_session=True,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL)


def control(release, *args):
    result = json.loads(query(release / 'owo', *args, timeout=5))
    if not isinstance(result, dict):
        raise RuntimeError('unexpected Control response')
    return result


def ready(release, required):
    for _ in range(40):
        try:
            online = {s['service_id'] for s in control(release, '--discover')['services']}
            if required <= online:
                return
        except ERRORS:
            pass  # transient disconnect during planned hub handoff
        time.sleep(.25)
    raise RuntimeError('services did not register after restart')


def switch(current, target):
    with tempfile.TemporaryDirectory(dir=current.parent) as tmp:
        link = Path(tmp) / 'current'
        link.symlink_to(target.name)
        os.replace(link, current)


def restart(product, old, new):
    services = CORE_SERVICES if product == 'core' else {PRODUCTS[product]: product}
    active = running(old.parent, services)
    required = {services[name] for name in active if services[name]}
    if product == 'core' and 'owod' not in active:
        raise RuntimeError('hub is outside the managed release')
    online = set()
    if product == 'core':
        online = {s['service_id'] for s in control(old, '--discover')['services']}
    if (product == 'speak' and active) or 'speak' in online:
        status = control(old, 'speak', 'status')
        if status.get('state') != 'idle' or status.get('active_meeting_id'):
            raise RuntimeError('Speak is busy')
    if (product == 'macros' and active) or 'macros' in online:
        if control(old, 'macros', 'status').get('capturing') is not False:
            raise RuntimeError('Macros is capturing')
    if 'owo-buddy-app' in active and 'buddy' in online:
        required.add('buddy')
    if 'owod' in active:
        required.update(online & {'speak', 'macros', 'ptyd'})
    managed = {}
    for binary, label_name in LAUNCHD_LABELS.items():
        if binary not in active:
            continue
        target = f'gui/{os.getuid()}/{label_name}'
        result = subprocess.run(['launchctl', 'print', target], text=True, capture_output=True, timeout=5)
        if result.returncode == 0:
            if f'pid = {active[binary][0]}\n' not in result.stdout:
                if binary == 'owod':
                    raise RuntimeError('different launchd hub')
                if 'program = ' in result.stdout and str(old.parent) not in result.stdout:
                    continue
                raise RuntimeError(f'different launchd {binary}')
            managed[binary] = target

    current = old.parent / 'current'
    if current.resolve() != old:
        raise RuntimeError('installation changed during build')
    switch(current, new)
    stopped = []
    started = []
    kicked = []
    try:
        for binary in reversed(services):
            if binary in active and binary not in managed:
                pid, exe, _, _ = active[binary]
                stop(pid, exe)
                stopped.append(binary)
        if 'owod' in managed:
            query('launchctl', 'kickstart', '-k', managed['owod'])
            kicked.append('owod')
        if 'owod' in active:
            if 'owod' not in managed:
                started.append(start(new / active['owod'][2], active['owod'][3]))
            ready(new, online & {'ptyd', 'speak', 'macros'})
        for binary in services:
            if binary == 'owod':
                continue
            if binary in managed:
                query('launchctl', 'kickstart', '-k', managed[binary])
                kicked.append(binary)
            elif binary in stopped:
                _, _, relative, flags = active[binary]
                started.append(start(new / relative, flags))
        if active:
            ready(new, required)
            if any(proc.poll() is not None for proc in started):
                raise RuntimeError('updated service exited')
    except ERRORS:
        switch(current, old)
        for child in reversed(started):
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=10)
        if 'owod' in kicked:
            query('launchctl', 'kickstart', '-k', managed['owod'])
        if 'owod' in stopped:
            _, exe, _, flags = active['owod']
            start(exe, flags)
        for binary in services:
            if binary == 'owod':
                continue
            if binary in kicked:
                query('launchctl', 'kickstart', '-k', managed[binary])
            elif binary in stopped:
                _, exe, _, flags = active[binary]
                start(exe, flags)
        ready(old, required)
        raise


def prune(root):
    # Only directories with a matching successful update receipt belong to us.
    current = (root / 'current').resolve(strict=True)
    owned = []
    for directory in root.glob('edge-*'):
        match = re.fullmatch(r'edge-(core|speak|macros)-([0-9a-f]{12})-[a-z0-9_]{8}', directory.name)
        if not match or directory.is_symlink() or directory == current:
            continue
        receipt = directory / ('.cutting-edge-' + match[1])
        if receipt.is_file() and re.fullmatch(match[2] + r'[a-f0-9]{28}', receipt.read_text().strip()):
            owned.append(directory)
    if len(owned) <= 3:
        return
    processes = query('ps', '-ww', '-U', str(os.getuid()), '-o', 'comm=').splitlines()
    for candidate in sorted(owned, key=lambda d: d.stat().st_mtime_ns, reverse=True)[3:]:
        if not any(candidate in Path(exe).parents for exe in processes):
            shutil.rmtree(candidate)


def update(root):
    current = root / 'current'
    ok = True
    for product, binary in PRODUCTS.items():
        old = current.resolve(strict=True)
        if not current.is_symlink() or old.parent != root or not (old / 'owod').is_file():
            raise RuntimeError('expected a managed development release')
        if not (old / binary).is_file() and not (old / APPS[product]).is_dir():
            print(product, 'not installed')
            continue
        phase = 'checking GitHub'
        candidate = None
        try:
            revision = head(product)
            marker = f'.cutting-edge-{product}'
            if (old / marker).is_file() and (old / marker).read_text().strip() == revision:
                print(product, 'unchanged', revision[:12])
                continue
            with tempfile.TemporaryDirectory(dir=root) as tmp:
                source = Path(tmp) / 'source'
                phase = 'fetching revision'
                fetch(product, revision, source)
                phase = 'building and signing'
                candidate = Path(tempfile.mkdtemp(prefix=f'edge-{product}-{revision[:12]}-', dir=root))
                shutil.copytree(old, candidate, symlinks=True, dirs_exist_ok=True)
                stage(product, source, candidate)
                (candidate / marker).unlink(missing_ok=True)

            phase = 'activating'
            restart(product, old, candidate)
            if product == 'core' and root.name == 'releases' and root.parent.name == 'global':
                phase = 'syncing runtime packs'
                sync_live_packs(candidate, root.parent.parent)
            phase = 'recording verified revision'
            (candidate / marker).write_text(revision + '\n')
            print(product, 'updated', revision[:12])
        except ERRORS as error:
            ok = False
            if candidate and candidate != current.resolve():
                if (phase != 'activating' or str(candidate) not in
                        query('ps', '-ww', '-U', str(os.getuid()), '-o', 'comm=')):
                    shutil.rmtree(candidate)
            # Never send compiler output, git messages or environment values to Control.
            reason = str(error) if isinstance(error, RuntimeError) else type(error).__name__
            print(product, 'failed', phase, reason)
    try:
        prune(root)
    except ERRORS:
        print('Release cleanup deferred')
    return ok


if __name__ == '__main__':
    if os.environ.pop('OWO_UPDATE_MANAGED', None) != '1':
        sys.exit('Use owo updater check through Control.')
    try:
        home = Path(os.environ.get('OWO_HOME') or (Path.home() / '.owo'))
        releases = (home / 'global/releases').resolve(strict=True)
        with (releases / '.cutting-edge.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            success = update(releases)
    except ERRORS as failure:
        sys.exit(f'Check the development installation ({type(failure).__name__}).')
    sys.exit(0 if success else 1)
