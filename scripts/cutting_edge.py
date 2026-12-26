#!/usr/bin/env python3
"""One update pass for the opt-in development channel. The Control service owns scheduling."""
from datetime import datetime, timezone
import ctypes
import errno
import fcntl
import functools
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

PRODUCTS = {'core': 'owod', 'speak': 'owo-speak', 'macros': 'owo-macrosd', 'print': 'owo-printd', 'osrs': 'owo-osrsd', 'frame': 'owo-frame'}
APPS = {'core': 'OwO Mux.app', 'speak': 'OwO Speak.app', 'macros': 'OwO Macros.app', 'print': 'OwO Print.app', 'osrs': 'OwO OSRS.app', 'frame': 'OwO Frame.app'}
CORE_APPS = ('OwO Mux.app', 'OwO Buddy.app')
BINARY_APPS = {
    'owo-mux': 'OwO Mux.app',
    'owo-buddy-app': 'OwO Buddy.app',
    'owo-speak': 'OwO Speak.app',
    'owo-macrosd': 'OwO Macros.app',
    'owo-printd': 'OwO Print.app',
    'owo-osrsd': 'OwO OSRS.app',
    'owo-frame': 'OwO Frame.app',
}
# Nested helper `.app` bundles hosted inside a parent OwO `.app` (never launched via `/usr/bin/open`).
HELPER_APPS = {
    'owo-ptyd': 'OwO Mux.app/Contents/Helpers/OwO Pty.app',
}
MONOREPO_REPO = 'OwO-Workshop/owo-core.git'
PRODUCT_SUBDIRS = {
    'print': 'apps/owo-print',
    'osrs': 'apps/owo-osrs',
    'speak': 'swift/owo-speak',
    'macros': 'swift/owo-macros',
    'frame': 'swift/owo-frame',
}
GUI_BINARIES = frozenset(BINARY_APPS.keys())
BIN_DIR_BINARIES = frozenset({'owo', 'owod'})
CORE_REQUIRED_BINS = ('owo', 'owod', 'owo-updater', 'owo-mux', 'owo-ptyd', 'owo-buddy-app')
ACTIVATE_LOCK_FILENAME = '.activate.lock'
RELEASE_METADATA_FILENAME = 'release.json'
STAGED_APPS_DIRNAME = '.staged-apps'
APPS_ARCHIVE_DIRNAME = 'apps-archive'
PROC_PIDPATHINFO_MAXSIZE = 4096
class _RetainCandidateError(RuntimeError):
    """Activation failed with unrestored app archives; retain candidate/apps-archive."""


ERRORS = (OSError, RuntimeError, ValueError, KeyError, TypeError, subprocess.SubprocessError)


@functools.lru_cache(maxsize=1)
def _get_libproc():
    if sys.platform != 'darwin':
        return None
    try:
        lib = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True)
        lib.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
        lib.proc_pidpath.restype = ctypes.c_int
        return lib
    except (OSError, AttributeError):
        return None


def _proc_pidpath(pid):
    """Return `(live_path, unlinked)` via Darwin `proc_pidpath`, or `(None, False)` if unavailable."""
    if pid <= 0 or pid > 2_147_483_647:
        return (None, False)
    lib = _get_libproc()
    if lib is None:
        return (None, False)
    buf = ctypes.create_string_buffer(PROC_PIDPATHINFO_MAXSIZE)
    ctypes.set_errno(0)
    rc = lib.proc_pidpath(int(pid), buf, PROC_PIDPATHINFO_MAXSIZE)
    if rc > 0:
        raw = buf.value.decode('utf-8', 'surrogateescape')
        return (raw or None, False)
    if ctypes.get_errno() == errno.ENOENT:
        return (None, True)
    return (None, False)


def resolve_identity(env=None):
    mapping = os.environ if env is None else env
    return mapping.get('OWO_CODESIGN_IDENTITY') or mapping.get('OWO_DEV_CERT') or ''


def _check_env_forbid(var_name, label, env=None):
    mapping = os.environ if env is None else env
    raw = mapping.get(var_name, '')
    if not raw:
        return
    if raw == 'forbid':
        raise RuntimeError(f'{label} forbidden by {var_name}=forbid')
    raise RuntimeError(f'unsupported {var_name} value: {raw}')


def check_launchctl_allowed(env=None):
    _check_env_forbid('OWO_LAUNCHCTL', 'launchctl', env=env)


def check_app_launch_allowed(env=None):
    _check_env_forbid('OWO_APP_LAUNCH', 'app launch', env=env)


def open_activate_lock(releases_dir):
    """Open and exclusively lock `$OWO_HOME/global/releases/.activate.lock` with `O_NOFOLLOW`."""
    lock_path = Path(releases_dir) / ACTIVATE_LOCK_FILENAME
    flags = os.O_CREAT | os.O_RDWR
    if hasattr(os, 'O_NOFOLLOW'):
        flags |= os.O_NOFOLLOW
    fd = os.open(lock_path, flags, 0o600)
    fh = os.fdopen(fd, 'a+')
    try:
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except Exception:
        fh.close()
        raise
    return fh


def query(*args, cwd=None, timeout=30):
    env = None
    if args[0] == 'git':
        env = dict(os.environ, GIT_TERMINAL_PROMPT='0', GIT_CONFIG_GLOBAL=os.devnull,
                   GIT_CONFIG_NOSYSTEM='1')
    elif args[0] == 'launchctl':
        check_launchctl_allowed()
    result = subprocess.run(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, check=True, timeout=timeout, text=True)
    return result.stdout.strip()


def remote():
    return f'https://github.com/{MONOREPO_REPO}'


def head():
    match = re.fullmatch(r'([a-f0-9]{40})\s+HEAD', query('git', 'ls-remote', remote(), 'HEAD'))
    if not match:
        raise RuntimeError('invalid default branch response')
    return match[1]


def fetch(revision, source):
    query('git', 'init', '-q', source)
    query('git', 'fetch', '--no-tags', '--depth=1', remote(), revision, cwd=source, timeout=180)
    query('git', 'checkout', '-q', '--detach', 'FETCH_HEAD', cwd=source)
    if query('git', 'rev-parse', 'HEAD', cwd=source) != revision:
        raise RuntimeError('unexpected checkout')


def _bin_path(release, name):
    canonical = release / 'bin' / name
    return canonical if canonical.is_file() else (release / name)


def owo_bin_path(release):
    return _bin_path(release, 'owo')


def owod_bin_path(release):
    return _bin_path(release, 'owod')


def default_app_dirs(env=None):
    mapping = os.environ if env is None else env
    if 'OWO_APP_BUNDLE_DIRS' in mapping:
        raw = mapping['OWO_APP_BUNDLE_DIRS'].strip()
        if not raw:
            return ()
        dirs = [Path(p) for p in raw.split(os.pathsep) if p]
    else:
        dirs = [Path('/Applications'), Path.home() / 'Applications']
    return tuple(d for d in dirs if d.is_dir() and not d.is_symlink())


def canonical_socket_paths(root=None, env=None):
    mapping = os.environ if env is None else env
    candidates = set()
    raw_sock = mapping.get('OWO_CTL_SOCK', '').strip()
    if raw_sock:
        candidates.add(Path(raw_sock))
    raw_home = mapping.get('OWO_HOME', '').strip()
    if raw_home:
        candidates.add(Path(raw_home) / 'global' / 'run' / 'owod.sock')
    else:
        candidates.add(Path.home() / '.owo' / 'global' / 'run' / 'owod.sock')
    if root is not None:
        r = Path(root)
        if r.name == 'releases' and r.parent.name == 'global':
            candidates.add(r.parent / 'run' / 'owod.sock')
    normalized = set()
    for p in candidates:
        s = str(p)
        normalized.add(s)
        if s.startswith(('/var/', '/tmp/')):
            normalized.add('/private' + s)
        elif s.startswith(('/private/var/', '/private/tmp/')):
            normalized.add(s[len('/private'):])
        try:
            normalized.add(str(p.resolve()))
        except (OSError, RuntimeError):
            pass
    return normalized


def _is_canonical_socket(sock_arg, root=None, env=None):
    if not sock_arg or sock_arg.startswith('-'):
        return False
    allowed = canonical_socket_paths(root=root, env=env)
    if sock_arg in allowed:
        return True
    try:
        return str(Path(sock_arg).resolve()) in allowed
    except (OSError, RuntimeError):
        return False


def _validate_socket_flags(flags, binary, root=None, env=None):
    if binary == 'owod':
        return
    idx = 0
    while idx < len(flags):
        tok = flags[idx]
        if tok == '--socket':
            if idx + 1 >= len(flags) or not _is_canonical_socket(flags[idx + 1], root=root, env=env):
                raise RuntimeError('custom socket in use')
            idx += 2
            continue
        if tok.startswith('--socket='):
            val = tok.split('=', 1)[1]
            if not _is_canonical_socket(val, root=root, env=env):
                raise RuntimeError('custom socket in use')
        idx += 1


def next_chronological_release_id(root, sha_hint=''):
    ts = datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    hex_chars = re.sub(r'[^0-9a-f]', '', (sha_hint or '').lower())[:12]
    sha12 = hex_chars.ljust(12, '0') if hex_chars else '0' * 12
    prefix = f'{ts}-'
    max_seq = 0
    for entry in root.iterdir():
        if entry.name.startswith(prefix):
            seq_part = entry.name[len(prefix):].split('-', 1)[0]
            if seq_part.isdigit():
                max_seq = max(max_seq, int(seq_part))
    seq = max_seq + 1
    while True:
        candidate = f'{ts}-{seq:04d}-{sha12}'
        if not (root / candidate).exists():
            return candidate
        seq += 1


def read_release_metadata(release_dir):
    path = release_dir / RELEASE_METADATA_FILENAME
    if not path.is_file() or path.is_symlink():
        return None
    try:
        data = json.loads(path.read_text(encoding='utf-8'))
        return data if isinstance(data, dict) else None
    except (OSError, ValueError):
        return None


def write_release_metadata(release_dir, data):
    path = release_dir / RELEASE_METADATA_FILENAME
    if path.is_symlink():
        raise RuntimeError('refusing symlink release.json')
    fd, tmp_name = tempfile.mkstemp(prefix='.release.json.', dir=release_dir)
    tmp_path = Path(tmp_name)
    try:
        os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as fh:
            json.dump(data, fh, indent=2, sort_keys=True)
            fh.write('\n')
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def _ensure_safe_dir(base, parts):
    base_resolved = base.resolve()
    cur = base
    for part in parts:
        cur = cur / part
        if cur.is_symlink() or cur.resolve() != base_resolved / cur.relative_to(base):
            raise RuntimeError('unsupported linked directory')
        if cur.exists() and not cur.is_dir():
            raise RuntimeError('unsupported directory')
        cur.mkdir(mode=0o700, exist_ok=True)
    return cur


def stage_manifests(source, destination):
    """Overwrite Core component manifests from the freshly fetched source tree."""
    components_dir = _ensure_safe_dir(destination, ('share', 'owo', 'components'))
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


def _build_log_path(source):
    persisted = os.environ.get('OWO_UPDATER_LOG_FILE', '').strip()
    if persisted:
        return Path(persisted)
    return source.parent / 'build.log'


def _bundle_script_supports_bundle_version(source):
    bundle_script = source / 'scripts' / 'bundle-app.sh'
    if not bundle_script.is_file() or bundle_script.is_symlink():
        return False
    try:
        text = bundle_script.read_text(encoding='utf-8', errors='ignore')
    except OSError:
        return False
    return bool(re.search(r'(?m)^\s*(?:[^#\n]*\|)?--bundle-version(?:\)|=|\|)', text))


def _has_system_extension(app_name, *extra_dirs):
    for container in (*default_app_dirs(), *extra_dirs):
        if container is not None and (Path(container) / app_name / 'Contents/Library/SystemExtensions').exists():
            return True
    return False


def stage(products, source, destination):
    """Build inside the disposable monorepo checkout and stage canonical layout + .staged-apps/."""
    product_list = [products] if isinstance(products, str) else list(products)
    identity = resolve_identity()
    log_path = _build_log_path(source)
    shared_cargo_target = str(source / 'target')

    def run(*args, cwd=None):
        env = dict(os.environ, CARGO_TARGET_DIR=shared_cargo_target)
        if identity:
            env['OWO_CODESIGN_IDENTITY'] = identity
        with log_path.open('ab') as log:
            subprocess.run(args, cwd=source if cwd is None else cwd, env=env, timeout=1200, check=True,
                           stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)

    def sign_binary(path):
        helper = source / 'scripts' / 'codesign-owo.sh'
        if helper.is_file():
            cmd = ['bash', str(helper)]
            if identity:
                cmd.extend(['--identity', identity])
            cmd.extend(['--', str(path)])
            run(*cmd)
        else:
            sign_id = identity or 'Apple Development'
            run('codesign', '--force', '--sign', sign_id, '--options', 'runtime',
                '--timestamp=none', '--preserve-metadata=entitlements', str(path))
            run('codesign', '--verify', '--deep', '--strict', str(path))

    staged_apps_dir = _ensure_safe_dir(destination, (STAGED_APPS_DIRNAME,))
    active_products = []
    for product in product_list:
        if product == 'speak' and _has_system_extension(APPS['speak'], destination, staged_apps_dir):
            print('speak skipped: OwO Speak.app contains SystemExtensions')
            continue
        app_names = CORE_APPS if product == 'core' else (APPS[product],)
        for app_name in app_names:
            # Fail fast before running expensive cargo/swift builds if any non-Speak app holds a SystemExtension.
            if _has_system_extension(app_name, destination, staged_apps_dir):
                raise RuntimeError('development builds cannot replace a system extension')
            for container in (destination, staged_apps_dir):
                app = container / app_name
                if app.exists():
                    shutil.rmtree(app)
        active_products.append(product)

    bundle_version = f'2.0.0.{int(time.time())}'
    workspace_cargo_built = False

    if 'core' in active_products:
        if (source / 'scripts/fetch-libghostty-vt.sh').is_file():
            run('bash', 'scripts/fetch-libghostty-vt.sh')
        run('cargo', 'build', '--workspace', '--locked', '--release', '--bins')
        workspace_cargo_built = True
        for name in CORE_REQUIRED_BINS:
            if not os.access(source / 'target/release' / name, os.X_OK):
                raise RuntimeError('missing core executable')

        bin_dir = _ensure_safe_dir(destination, ('bin',))
        libexec_dir = _ensure_safe_dir(destination, ('libexec',))

        # Remove any legacy root-level daemon dupes & GUI binaries from libexec/ inherited via copytree.
        for gui_bin in GUI_BINARIES:
            (destination / gui_bin).unlink(missing_ok=True)
            (libexec_dir / gui_bin).unlink(missing_ok=True)

        for path in sorted((source / 'target/release').iterdir()):
            if not (path.is_file() and os.access(path, os.X_OK) and re.fullmatch('owo[a-z0-9-]*', path.name)):
                continue
            if path.name in GUI_BINARIES:
                # GUI binaries live strictly inside their signed .app bundles (never libexec/ or root).
                continue
            target_dir = bin_dir if path.name in BIN_DIR_BINARIES else libexec_dir
            target = target_dir / path.name
            target.unlink(missing_ok=True)
            shutil.copyfile(path, target)
            target.chmod(0o700)
            sign_binary(target)
            legacy_root = destination / path.name
            if legacy_root != target:
                legacy_root.unlink(missing_ok=True)

        for name in ('cutting-edge-worker.sh', 'cutting_edge.py'):
            target = libexec_dir / name
            target.unlink(missing_ok=True)
            shutil.copyfile(source / 'scripts' / name, target)
            target.chmod(0o700)
            (destination / name).unlink(missing_ok=True)

        stage_manifests(source, destination)
        stage_packs(source, destination)

        run('bash', 'scripts/package-mux-app.sh', '--sign', '--bundle-version', bundle_version,
            '--binary', source / 'target/release/owo-mux', '--out', staged_apps_dir)
        run('bash', 'scripts/package-buddy-app.sh', '--sign', '--bundle-version', bundle_version,
            '--binary', source / 'target/release/owo-buddy-app', '--out', staged_apps_dir)

    for product in active_products:
        if product == 'core':
            continue
        app = staged_apps_dir / APPS[product]
        binary = PRODUCTS[product]
        subdir = PRODUCT_SUBDIRS[product]
        if product in ('print', 'osrs'):
            if not workspace_cargo_built:
                run('cargo', 'build', '--locked', '--release', '--bin', binary)
            rust_bin = source / 'target/release' / binary
            if not (rust_bin.is_file() and os.access(rust_bin, os.X_OK)):
                raise RuntimeError(f'missing {product} executable')
            pkg_cmd = [
                'bash', f'{subdir}/scripts/package-app.sh', '--sign', '--bundle-version', bundle_version,
                '--binary', rust_bin,
            ]
            if product == 'osrs':
                plugin_dir = source / subdir / 'runelite-plugin'
                run('./gradlew', '--no-daemon', 'jar', cwd=plugin_dir)
                plugin_jar = plugin_dir / 'build/libs/owo-osrs-bridge.jar'
                if not plugin_jar.is_file() or plugin_jar.is_symlink():
                    raise RuntimeError('missing osrs plugin jar')
                pkg_cmd.extend(['--plugin-jar', plugin_jar])
            pkg_cmd.extend(['--out', staged_apps_dir])
            run(*pkg_cmd)
        else:
            pkg_dir = source / subdir
            targets = [binary] + (['owo-core-xpc'] if product == 'speak' else [])
            for name in targets:
                run('swift', 'build', '-c', 'release', '--product', name, cwd=pkg_dir)
            bundle_cmd = ['bash', 'scripts/bundle-app.sh']
            if _bundle_script_supports_bundle_version(pkg_dir):
                bundle_cmd.extend(['--bundle-version', bundle_version])
            bundle_cmd.extend(pkg_dir / '.build/release' / name for name in targets)
            bundle_cmd.append(staged_apps_dir)
            run(*bundle_cmd, cwd=pkg_dir)
        # Companion packaging scripts sign with Hardened Runtime, unified Dev<->Prod DR, and
        # entitlements; never re-sign and strip them. Verify with `-v` so DRs are checked too.
        run('codesign', '--verify', '--deep', '--strict', '-v', '--', app)
        (destination / binary).unlink(missing_ok=True)
        (destination / 'libexec' / binary).unlink(missing_ok=True)
    return active_products


CORE_SERVICES = {
    'owod': None,
    'owo-authd': 'auth',
    'owo-stats': 'stats',
    'owo-hw-broker': 'hw',
    'owo-buddyd': 'buddy',
    'owo-buddy-app': None,
    'owo-mux': 'mux',
}
LAUNCHD_LABELS = {
    'owod': 'dev.owo.owod',
    'owo-authd': 'dev.owo.authd',
    'owo-stats': 'dev.owo.stats',
    'owo-hw-broker': 'dev.owo.hw-broker',
    'owo-buddyd': 'dev.owo.buddyd',
    'owo-ptyd': 'dev.owo.ptyd',
    'owo-printd': 'dev.owo.printd',
    'owo-osrsd': 'dev.owo.osrsd',
    'owo-frame': 'dev.owo.frame',
}


def running(root, services, app_dirs=None):
    """Track managed processes across both releases/ and canonical /Applications/ (~Applications/)."""
    matches = {}
    root_resolved = Path(root).resolve()
    resolved_app_dirs = []
    for d in (default_app_dirs() if app_dirs is None else app_dirs):
        try:
            resolved_app_dirs.append((Path(d), Path(d).resolve()))
        except OSError:
            continue

    for line in query('ps', '-ww', '-U', str(os.getuid()), '-o', 'pid=,comm=').splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) != 2:
            continue
        pid, path = parts
        exe = Path(path)
        binary = exe.name
        if binary not in services:
            continue
        norm_exe = exe
        if root not in norm_exe.parents and norm_exe.is_absolute() and str(norm_exe).startswith(('/var/', '/tmp/')):
            norm_exe = Path('/private' + path)

        relative = None
        if root in norm_exe.parents or root_resolved in norm_exe.parents:
            base = root if root in norm_exe.parents else root_resolved
            release, *rel_parts = norm_exe.relative_to(base).parts
            if not release or release in ('.', '..'):
                continue
            cand = '/'.join(rel_parts)
            allowed = {binary, 'bin/' + binary, 'libexec/' + binary}
            if binary in BINARY_APPS:
                allowed.add(f'{BINARY_APPS[binary]}/Contents/MacOS/{binary}')
            if cand in allowed:
                relative = cand
        elif binary in BINARY_APPS or binary in HELPER_APPS:
            app_rel = BINARY_APPS.get(binary) or HELPER_APPS[binary]
            expected_rel = f'{app_rel}/Contents/MacOS/{binary}'
            for raw_dir, res_dir in resolved_app_dirs:
                for base in (raw_dir, res_dir):
                    if base in norm_exe.parents:
                        cand = '/'.join(norm_exe.relative_to(base).parts)
                        if cand == expected_rel:
                            relative = str(exe)
                            break
                if relative is not None:
                    break

        if relative is None:
            continue
        if binary in matches:
            raise RuntimeError('ambiguous running installation')
        args = query('ps', '-ww', '-p', pid, '-o', 'args=')
        if not (args == path or args.startswith(path + ' ')):
            raise RuntimeError('unrecognized process arguments')
        flags = args[len(path):].split()
        _validate_socket_flags(flags, binary, root=root)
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
    if path.name in HELPER_APPS:
        return None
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
        check_app_launch_allowed()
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
    result = json.loads(query(owo_bin_path(release), *args, timeout=5))
    if not isinstance(result, dict):
        raise RuntimeError('unexpected Control response')
    return result


def probe_hub_identity(release):
    """Best-effort `(hub_pid, hub_epoch)` probe via `owo activate --probe-hub`."""
    try:
        resp = control(release, 'activate', '--probe-hub')
    except ERRORS:
        return None
    if not isinstance(resp, dict) or not resp.get('healthy'):
        return None
    hub_pid = resp.get('hub_pid')
    hub_epoch = resp.get('hub_epoch')
    if hub_pid is None and hub_epoch is None:
        return None
    return (hub_pid, hub_epoch)


def _hub_identity_changed(pre_identity, post_identity):
    if pre_identity is None:
        return True
    if post_identity is None:
        return False
    pre_pid, pre_epoch = pre_identity
    post_pid, post_epoch = post_identity
    if pre_pid is not None and (post_pid is None or post_pid == pre_pid):
        return False
    if pre_epoch is not None and (post_epoch is None or post_epoch == pre_epoch):
        return False
    return True


def _ptyd_has_zero_live_sessions(release):
    try:
        resp = control(release, 'ptyd', 'session_list')
    except ERRORS:
        return False
    sessions = resp.get('sessions') if isinstance(resp, dict) else None
    if not isinstance(sessions, list):
        return False
    return all(isinstance(s, dict) and s.get('live') is False for s in sessions)


def ready(release, required, previous_hub_identity=None):
    for _ in range(40):
        try:
            if previous_hub_identity is not None:
                post_identity = probe_hub_identity(release)
                if not _hub_identity_changed(previous_hub_identity, post_identity):
                    time.sleep(.25)
                    continue
            online = {s['service_id'] for s in control(release, '--discover')['services']}
            if required <= online:
                return
        except ERRORS:
            pass  # transient disconnect during planned hub handoff
        time.sleep(.25)
    if previous_hub_identity is not None:
        raise RuntimeError('hub did not restart with new (hub_pid, hub_epoch) or services offline')
    raise RuntimeError('services did not register after restart')


def switch(current, target):
    with tempfile.TemporaryDirectory(dir=current.parent) as tmp:
        link = Path(tmp) / 'current'
        link.symlink_to(target.name)
        os.replace(link, current)


def swap_staged_apps(release, old_release=None, apps_dir=None):
    """Atomically swap every staged `.app` via native `owo activate --swap-app`, rolling back partial swaps on error."""
    staged_dir = release / STAGED_APPS_DIRNAME
    if not staged_dir.is_dir():
        return {}
    archive_dir = release / APPS_ARCHIVE_DIRNAME
    swapped = {}
    owo = owo_bin_path(release)
    try:
        for app_path in sorted(staged_dir.iterdir()):
            if not (app_path.is_dir() and not app_path.is_symlink() and app_path.name.endswith('.app')):
                continue
            cmd = [
                str(owo), 'activate', '--swap-app', str(app_path),
                '--name', app_path.name,
                '--archive-dir', str(archive_dir),
                '--lock-held',
            ]
            if old_release is not None and (old_release / app_path.name).is_dir():
                cmd.extend(['--unregister', str(old_release / app_path.name)])
            if apps_dir is not None:
                cmd.extend(['--apps-dir', str(apps_dir)])
            out = json.loads(query(*cmd, timeout=60))
            entries = out.get('swapped_apps') or []
            if entries:
                swapped[app_path.name] = entries[0]
    except ERRORS:
        if swapped:
            try:
                restore_archived_apps(release, swapped)
            except ERRORS:
                pass
        raise
    shutil.rmtree(staged_dir, ignore_errors=True)
    return swapped


def restore_archived_apps(release, swapped_apps):
    """Restore previously archived non-.app backups (or remove freshly created bundles) on rollback."""
    if not swapped_apps:
        return
    owo = owo_bin_path(release)
    first_error = None
    for app_name, info in reversed(list(swapped_apps.items())):
        if not isinstance(info, dict):
            continue
        try:
            canonical_raw = info.get('canonical_path')
            archive_raw = info.get('archive_path')
            if archive_raw and canonical_raw:
                archive_path = Path(archive_raw)
                if archive_path.is_dir():
                    apps_dir = Path(canonical_raw).parent
                    # Pass archive_path directly with --name (swap_app_bundle validates --name, not source suffix).
                    query(
                        str(owo), 'activate', '--swap-app', str(archive_path),
                        '--name', app_name,
                        '--apps-dir', str(apps_dir),
                        '--no-dr-check',
                        '--lock-held',
                        timeout=60,
                    )
            elif info.get('swapped_existing') is False and canonical_raw:
                canonical_path = Path(canonical_raw)
                if canonical_path.is_dir() and not canonical_path.is_symlink():
                    shutil.rmtree(canonical_path, ignore_errors=True)
        except ERRORS as err:
            if first_error is None:
                first_error = err
    if first_error is not None:
        raise first_error


def _resolve_target_exe(new, binary, relative, swapped_apps=None):
    if swapped_apps and binary in BINARY_APPS:
        info = swapped_apps.get(BINARY_APPS[binary])
        if isinstance(info, dict) and info.get('canonical_path'):
            return Path(info['canonical_path']) / 'Contents' / 'MacOS' / binary
    rel_path = Path(relative)
    if rel_path.is_absolute():
        return rel_path
    candidate = new / rel_path
    if candidate.exists():
        return candidate
    if binary in BIN_DIR_BINARIES and (new / 'bin' / binary).exists():
        return new / 'bin' / binary
    if binary not in GUI_BINARIES and (new / 'libexec' / binary).exists():
        return new / 'libexec' / binary
    return candidate


def _check_launchd_program_exists_in_new(stdout, releases_root, new_release, binary):
    """Fail closed before swapping if a launchd plist points at a path invalidated by `new`."""
    current_prefix = f'{releases_root}/current/'
    for line in stdout.splitlines():
        stripped = line.strip()
        if stripped.startswith('program = '):
            prog = stripped[len('program = '):].strip()
            if prog.startswith(current_prefix):
                rel = prog[len(current_prefix):]
                # Only reject when `new` actually has canonical layout populated (non-empty) and
                # lacks `rel` (keeps minimal test fixtures without copied binaries unaffected).
                if (new_release / 'bin').is_dir() and not (new_release / rel).exists():
                    raise RuntimeError(f'legacy LaunchAgent path for {binary}; run owo daemon install')
            elif binary in BINARY_APPS and (new_release / STAGED_APPS_DIRNAME / BINARY_APPS[binary]).is_dir():
                user_bundle_prefix = f'{Path.home() / "Applications" / BINARY_APPS[binary]}/'
                sys_apps = Path('/Applications')
                if (prog.startswith(user_bundle_prefix) and sys_apps.is_dir()
                        and not sys_apps.is_symlink() and os.access(sys_apps, os.W_OK)):
                    raise RuntimeError(f'legacy LaunchAgent path for {binary}; run owo daemon install')


def restart(products, old, new, swapped_apps=None):
    product_list = [products] if isinstance(products, str) else list(products)
    services = {}
    if 'core' in product_list:
        services.update(CORE_SERVICES)
    for product in product_list:
        if product != 'core':
            services[PRODUCTS[product]] = product
    active = running(old.parent, services)
    required = {services[name] for name in active if services[name]}
    if 'core' in product_list and 'owod' not in active:
        raise RuntimeError('hub is outside the managed release')
    online = set()
    if 'core' in product_list:
        online = {s['service_id'] for s in control(old, '--discover')['services']}
    if ('speak' in product_list and 'owo-speak' in active) or 'speak' in online:
        status = control(old, 'speak', 'status')
        if status.get('state') not in ('idle', 'error') or status.get('active_meeting_id'):
            raise RuntimeError('Speak is busy')
    if ('macros' in product_list and 'owo-macrosd' in active) or 'macros' in online:
        if control(old, 'macros', 'status').get('capturing') is not False:
            raise RuntimeError('Macros is capturing')
    if ('print' in product_list and 'owo-printd' in active) or 'print' in online:
        printers = control(old, 'print', 'list_printers').get('printers')
        if not isinstance(printers, list) or any(
            not isinstance(p, dict) or p.get('state') not in ('idle', 'finish', 'failed', 'offline')
            for p in printers
        ):
            raise RuntimeError('Print is busy')
    if ('osrs' in product_list and 'owo-osrsd' in active) or 'osrs' in online:
        status = control(old, 'osrs', 'status')
        if status.get('running') is not False or status.get('state') not in ('stopped', 'error'):
            raise RuntimeError('OSRS is busy')

    # Auto-restart owo-ptyd only when strictly 0 live PTY sessions exist.
    if 'core' in product_list and 'ptyd' in online and _ptyd_has_zero_live_sessions(old):
        ptyd_active = running(old.parent, {'owo-ptyd': 'ptyd'})
        if 'owo-ptyd' in ptyd_active:
            services['owo-ptyd'] = 'ptyd'
            active['owo-ptyd'] = ptyd_active['owo-ptyd']
            required.add('ptyd')

    if 'owo-buddy-app' in active and 'buddy' in online:
        required.add('buddy')
    if 'owod' in active:
        required.update(online & {'speak', 'macros', 'print', 'osrs', 'frame', 'ptyd'})

    # Probe with `new`'s `owo` binary first so first-time upgrades from pre-#383 still verify
    # `(hub_pid, hub_epoch)` continuity.
    pre_hub_identity = None
    if 'owod' in active:
        pre_hub_identity = probe_hub_identity(new) if owo_bin_path(new).is_file() else probe_hub_identity(old)
        if pre_hub_identity is None:
            pre_hub_identity = probe_hub_identity(old)

    managed = {}
    launchctl_env = os.environ.get('OWO_LAUNCHCTL', '')
    if launchctl_env and launchctl_env != 'forbid':
        check_launchctl_allowed()
    if launchctl_env != 'forbid':
        for binary, label_name in LAUNCHD_LABELS.items():
            if binary not in active:
                continue
            target = f'gui/{os.getuid()}/{label_name}'
            result = subprocess.run(['launchctl', 'print', target], text=True, capture_output=True, timeout=5)
            if result.returncode == 0:
                if f'pid = {active[binary][0]}\n' not in result.stdout:
                    if binary == 'owod':
                        raise RuntimeError('different launchd hub')
                    if ('program = ' in result.stdout
                            and str(old.parent) not in result.stdout
                            and str(active[binary][1]) not in result.stdout):
                        continue
                    raise RuntimeError(f'different launchd {binary}')
                _check_launchd_program_exists_in_new(result.stdout, old.parent, new, binary)
                managed[binary] = target

    current = old.parent / 'current'
    if current.resolve() != old:
        raise RuntimeError('installation changed during build')

    # Perform canonical `.app` swap ONLY AFTER all preflight checks pass and old unmanaged
    # processes are stopped, so busy sessions are never mutated underneath running apps.
    stopped = []
    started = []
    kicked = []
    swapped_this_pass = {}
    switched = False
    try:
        for binary in reversed(list(services)):
            if binary in active and binary not in managed:
                pid, exe, _, _ = active[binary]
                stop(pid, exe)
                stopped.append(binary)

        if swapped_apps is None and (new / STAGED_APPS_DIRNAME).is_dir():
            swapped_this_pass = swap_staged_apps(new, old_release=old)
            swapped_apps = swapped_this_pass
            meta = read_release_metadata(new)
            if meta is not None and swapped_this_pass:
                apps_map = dict(meta.get('apps') or {})
                apps_map.update(swapped_this_pass)
                meta['apps'] = apps_map
                write_release_metadata(new, meta)
        elif swapped_apps is None:
            meta = read_release_metadata(new)
            if meta and isinstance(meta.get('apps'), dict):
                swapped_apps = meta['apps']

        switch(current, new)
        switched = True

        if 'owod' in managed:
            query('launchctl', 'kickstart', '-k', managed['owod'])
            kicked.append('owod')
        if 'owod' in active:
            if 'owod' not in managed:
                _, _, relative, flags = active['owod']
                started.append(start(_resolve_target_exe(new, 'owod', relative, swapped_apps), flags))
            restarting_services = {services[b] for b in active if b != 'owod' and services.get(b)}
            preserved_online = (online & {'ptyd', 'speak', 'macros', 'print', 'osrs', 'frame'}) - restarting_services
            ready(new, preserved_online, previous_hub_identity=pre_hub_identity)

        # Start non-GUI daemons before GUI apps so buddy is registered before OwO Buddy.app opens.
        non_gui = [b for b in services if b != 'owod' and b not in GUI_BINARIES]
        gui_apps = [b for b in services if b in GUI_BINARIES]
        for binary in non_gui:
            if binary in managed:
                query('launchctl', 'kickstart', '-k', managed[binary])
                kicked.append(binary)
            elif binary in stopped:
                _, _, relative, flags = active[binary]
                started.append(start(_resolve_target_exe(new, binary, relative, swapped_apps), flags))

        if 'owo-buddy-app' in active and ('buddy' in required or 'owo-buddyd' in active or 'buddy' in online):
            ready(new, {'buddy'})

        for binary in gui_apps:
            if binary in managed:
                query('launchctl', 'kickstart', '-k', managed[binary])
                kicked.append(binary)
            elif binary in stopped:
                _, _, relative, flags = active[binary]
                started.append(start(_resolve_target_exe(new, binary, relative, swapped_apps), flags))

        if active:
            ready(new, required)
            if any(proc.poll() is not None for proc in started):
                raise RuntimeError('updated service exited')
    except ERRORS as error:
        if switched:
            switch(current, old)
        for child in reversed(started):
            try:
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=10)
            except ERRORS:
                pass
        # Restore archived `.app` bundles STRICTLY BEFORE relaunching previous GUI apps.
        restore_failed = False
        if swapped_this_pass:
            try:
                restore_archived_apps(new, swapped_this_pass)
            except ERRORS:
                restore_failed = True
        if 'owod' in kicked:
            query('launchctl', 'kickstart', '-k', managed['owod'])
        if 'owod' in stopped:
            _, exe, _, flags = active['owod']
            start(exe, flags)
        non_gui_rb = [b for b in services if b != 'owod' and b not in GUI_BINARIES]
        gui_apps_rb = [b for b in services if b in GUI_BINARIES]
        for binary in (*non_gui_rb, *gui_apps_rb):
            if binary in kicked:
                query('launchctl', 'kickstart', '-k', managed[binary])
            elif binary in stopped:
                _, exe, _, flags = active[binary]
                start(exe, flags)
        if stopped or kicked:
            ready(old, required)
        if restore_failed:
            raise _RetainCandidateError(f'{error} (archived app restore incomplete)') from error
        raise


def _normalize_proc_path(raw):
    if raw.startswith(('/var/', '/tmp/')):
        return Path('/private' + raw)
    return Path(raw)


def _live_user_processes():
    """Return `(pid_or_none, comm_path, live_path, unlinked)` tuples for the current user."""
    entries = []
    for line in query('ps', '-ww', '-U', str(os.getuid()), '-o', 'pid=,comm=').splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split(None, 1)
        if len(parts) == 2 and parts[0].isdigit():
            pid = int(parts[0])
            comm_path = _normalize_proc_path(parts[1])
            live_raw, unlinked = _proc_pidpath(pid)
            live_path = _normalize_proc_path(live_raw) if live_raw else None
            entries.append((pid, comm_path, live_path, unlinked))
        else:
            entries.append((None, _normalize_proc_path(stripped), None, False))
    return entries


def _live_process_paths():
    return [
        live_path if live_path is not None else comm_path
        for _, comm_path, live_path, _ in _live_user_processes()
    ]


def _norm_bases(path):
    p = Path(path)
    bases = {p, _normalize_proc_path(str(p))}
    try:
        bases.add(_normalize_proc_path(str(p.resolve())))
    except OSError:
        pass
    return bases


def _release_has_live_process(release_dir, proc_paths=None):
    if proc_paths is None:
        proc_paths = _live_process_paths()
    bases = _norm_bases(release_dir)
    return any(any(b in p.parents for b in bases) for p in proc_paths)


def _is_stale_release_path(root, path, active_release_name=None):
    if path is None:
        return False
    norm = _normalize_proc_path(str(path))
    for base in _norm_bases(root):
        if base in norm.parents:
            rel_parts = norm.relative_to(base).parts
            if len(rel_parts) >= 2 and rel_parts[1] == APPS_ARCHIVE_DIRNAME:
                return True
            if (active_release_name is not None and rel_parts
                    and rel_parts[0] not in ('current', active_release_name)):
                return True
    return False


def _is_managed_ptyd_comm(root, comm_path):
    if comm_path is None or comm_path.name != 'owo-ptyd':
        return False
    norm = _normalize_proc_path(str(comm_path))
    if any(base in norm.parents for base in _norm_bases(root)):
        return True
    expected_rel = f'{HELPER_APPS["owo-ptyd"]}/Contents/MacOS/owo-ptyd'
    for d in default_app_dirs():
        for base in _norm_bases(d):
            if base in norm.parents and '/'.join(norm.relative_to(base).parts) == expected_rel:
                return True
    return False


def _maybe_finish_deferred_ptyd_restart(root, release):
    """Kickstart `dev.owo.ptyd` if running from `apps-archive/`, stale release, or unlinked with 0 live PTYs."""
    stale_pids = set()
    for pid, comm_path, live_path, unlinked in _live_user_processes():
        if pid is None:
            continue
        is_ptyd = (comm_path.name == 'owo-ptyd') or (live_path is not None and live_path.name == 'owo-ptyd')
        if not is_ptyd:
            continue
        if _is_stale_release_path(root, live_path, active_release_name=release.name):
            stale_pids.add(pid)
        elif unlinked and _is_managed_ptyd_comm(root, comm_path):
            stale_pids.add(pid)
    if not stale_pids:
        return False
    launchctl_env = os.environ.get('OWO_LAUNCHCTL', '')
    if launchctl_env == 'forbid':
        return False
    if launchctl_env:
        check_launchctl_allowed()
    if not _ptyd_has_zero_live_sessions(release):
        return False
    target = f'gui/{os.getuid()}/{LAUNCHD_LABELS["owo-ptyd"]}'
    result = subprocess.run(['launchctl', 'print', target], text=True, capture_output=True, timeout=5)
    if result.returncode != 0 or not any(f'pid = {pid}\n' in result.stdout for pid in stale_pids):
        return False
    query('launchctl', 'kickstart', '-k', target)
    ready(release, {'ptyd'})
    return True


def prune(root):
    """Prune old cutting-edge releases (keeping 3 newest previous plus any active paths)."""
    current = (root / 'current').resolve(strict=True)
    owned = []
    for directory in root.iterdir():
        if directory.is_symlink() or not directory.is_dir() or directory == current or directory.name.startswith('.'):
            continue
        meta = read_release_metadata(directory)
        if meta is not None and meta.get('source') == 'cutting-edge':
            owned.append(directory)
            continue
        match = re.fullmatch(r'edge-(core|speak|macros|print|osrs|frame)-([0-9a-f]{12})-[a-z0-9_]{8}', directory.name)
        if match:
            receipt = directory / ('.cutting-edge-' + match[1])
            if receipt.is_file() and re.fullmatch(match[2] + r'[a-f0-9]{28}', receipt.read_text().strip()):
                owned.append(directory)
    if len(owned) <= 3:
        return
    proc_paths = _live_process_paths()
    for candidate in sorted(owned, key=lambda d: (d.stat().st_mtime_ns, d.name), reverse=True)[3:]:
        if not _release_has_live_process(candidate, proc_paths):
            shutil.rmtree(candidate)


def _installed_commits_from_release(release_dir):
    commits = {}
    meta = read_release_metadata(release_dir)
    if meta and isinstance(meta.get('commits'), dict):
        for k, v in meta['commits'].items():
            if isinstance(v, str) and re.fullmatch(r'[0-9a-fA-F]{40}', v):
                commits[k] = v.lower()
    for prod in PRODUCTS:
        if prod in commits:
            continue
        receipt = release_dir / f'.cutting-edge-{prod}'
        if receipt.is_file() and not receipt.is_symlink():
            val = receipt.read_text(encoding='utf-8').strip()
            if re.fullmatch(r'[0-9a-fA-F]{40}', val):
                commits[prod] = val.lower()
    return commits


def _product_installed(release_dir, product, binary):
    if product == 'core':
        return owod_bin_path(release_dir).is_file()
    if (release_dir / binary).is_file() or (release_dir / 'libexec' / binary).is_file():
        return True
    if (release_dir / APPS[product]).is_dir():
        return True
    meta = read_release_metadata(release_dir)
    if meta and isinstance(meta.get('apps'), dict) and APPS[product] in meta['apps']:
        return True
    return any((d / APPS[product]).is_dir() for d in default_app_dirs())


def update(root):
    current = root / 'current'
    old = current.resolve(strict=True)
    if not current.is_symlink() or old.parent != root or not owod_bin_path(old).is_file():
        raise RuntimeError('expected a managed development release')

    installed = []
    for product, binary in PRODUCTS.items():
        if _product_installed(old, product, binary):
            installed.append(product)
        else:
            print(product, 'not installed')

    updatable = []
    for product in installed:
        if product == 'speak' and _has_system_extension(APPS['speak'], old):
            print('speak skipped: OwO Speak.app contains SystemExtensions')
            continue
        updatable.append(product)

    ok = True
    phase = 'checking GitHub'
    candidate = None
    try:
        revision = head()
        commits = _installed_commits_from_release(old)
        old_meta = read_release_metadata(old)
        needs_upgrade = old_meta is None or any(commits.get(p) != revision for p in updatable)
        if not needs_upgrade:
            phase = 'completing deferred owo-ptyd restart'
            if _maybe_finish_deferred_ptyd_restart(root, old):
                print('core', 'restarted deferred owo-ptyd', revision[:12])
            for product in updatable:
                print(product, 'unchanged', revision[:12])
        else:
            with tempfile.TemporaryDirectory(dir=root) as tmp:
                source = Path(tmp) / 'source'
                phase = 'fetching revision'
                fetch(revision, source)
                phase = 'building and signing'
                rel_id = next_chronological_release_id(root, revision)
                candidate = root / rel_id
                candidate.mkdir(mode=0o700)
                shutil.copytree(
                    old, candidate, symlinks=True, dirs_exist_ok=True,
                    ignore=shutil.ignore_patterns(APPS_ARCHIVE_DIRNAME, STAGED_APPS_DIRNAME),
                )
                staged_products = stage(updatable, source, candidate)
                for product in PRODUCTS:
                    (candidate / f'.cutting-edge-{product}').unlink(missing_ok=True)

            prior_commits = {p: commits[p] for p in installed if p in commits}
            next_commits = dict(prior_commits)
            for product in staged_products:
                next_commits[product] = revision
            # Write prior commits pre-activation; commit `next_commits` only after activation + pack sync succeed.
            write_release_metadata(candidate, {
                'schema_version': 1,
                'release_id': candidate.name,
                'created_unix_ms': int(time.time() * 1000),
                'source': 'cutting-edge',
                'previous_release_id': old.name,
                'commits': prior_commits,
                'apps': dict((old_meta or {}).get('apps') or {}),
            })

            phase = 'activating'
            restart(staged_products, old, candidate)
            if 'core' in staged_products and root.name == 'releases' and root.parent.name == 'global':
                phase = 'syncing runtime packs'
                sync_live_packs(candidate, root.parent.parent)
            phase = 'recording verified revision'
            final_meta = read_release_metadata(candidate) or {}
            final_meta['commits'] = next_commits
            write_release_metadata(candidate, final_meta)
            for product in installed:
                if product in next_commits:
                    (candidate / f'.cutting-edge-{product}').write_text(
                        next_commits[product] + '\n', encoding='utf-8'
                    )
            for product in staged_products:
                print(product, 'updated', revision[:12])
    except ERRORS as error:
        ok = False
        if candidate and candidate != current.resolve() and not isinstance(error, _RetainCandidateError):
            can_remove = phase != 'activating'
            if not can_remove:
                try:
                    can_remove = not _release_has_live_process(candidate)
                except ERRORS:
                    can_remove = False
            if can_remove:
                shutil.rmtree(candidate, ignore_errors=True)
        # Never send compiler output, git messages or environment values to Control.
        reason = str(error) if isinstance(error, RuntimeError) else type(error).__name__
        print('update', 'failed', phase, reason)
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
        with open_activate_lock(releases):
            success = update(releases)
    except ERRORS as failure:
        sys.exit(f'Check the development installation ({type(failure).__name__}).')
    sys.exit(0 if success else 1)
