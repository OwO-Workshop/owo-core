"""Offline development installs only. No test invokes the user's services."""
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, call, patch

SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

import cutting_edge as edge


class Worker(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name).resolve()
        self.old = self.root / 'before'
        self.old.mkdir()
        self.current = self.root / 'current'
        self.current.symlink_to('before')
        for binary in ['owod', 'owo', 'owo-mux', 'owo-macrosd']:
            (self.old / binary).write_text('original')
        self.builds = []
        self.restarts = []
        self.fail = None
        self.git('init', '-q')
        self.commit()
        for name, value in (
                ('remote', lambda: str(self.root / '.git')),
                ('stage', self.build), ('restart', self.restart)):
            mock = patch.object(edge, name, value)
            mock.start()
            self.addCleanup(mock.stop)
        env_patch = patch.dict(os.environ, {'OWO_APP_BUNDLE_DIRS': '', 'OWO_LAUNCHCTL': 'forbid'})
        env_patch.start()
        self.addCleanup(env_patch.stop)

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.root, *args], text=True).strip()

    def commit(self):
        self.git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                 '-c', 'commit.gpgsign=false', 'commit', '-qm', 'fixture', '--allow-empty')
        self.sha = self.git('rev-parse', 'HEAD')

    def build(self, products, source, destination):
        self.builds.append(list(products))
        self.assertEqual(self.git('-C', source, 'rev-parse', 'HEAD'), self.sha)
        if self.fail in products:
            raise RuntimeError('injected build failure')
        for product in products:
            (destination / ('owo' if product == 'core' else edge.PRODUCTS[product])).write_text(self.sha)
        return list(products)

    def restart(self, products, old, new):
        self.assertEqual(self.current.resolve(), old)
        self.restarts.append(list(products))
        if self.fail == 'restart':
            raise RuntimeError('injected restart failure')
        edge.switch(self.current, new)

    def test_install_noop_change_and_retry(self):
        # Build failure aborts the entire atomic pass: neither core nor macros mutates current.
        self.fail = 'macros'
        self.assertFalse(edge.update(self.root))
        self.assertEqual(self.builds, [['core', 'macros']])
        self.assertEqual(self.restarts, [])
        self.assertEqual((self.current / 'owo').read_text(), 'original')
        self.assertEqual((self.current / 'owo-macrosd').read_text(), 'original')

        # Retrying cleanly updates both atomically in 1 candidate, then subsequent check is a no-op.
        self.fail = None
        self.assertTrue(edge.update(self.root))
        self.assertTrue(edge.update(self.root))
        self.assertEqual(self.builds, [['core', 'macros'], ['core', 'macros']])
        self.assertEqual(self.restarts, [['core', 'macros']])
        meta = edge.read_release_metadata(self.current.resolve())
        self.assertEqual(meta['commits'], {'core': self.sha, 'macros': self.sha})

        # Activation failure leaves both products at previous atomic SHA until retry succeeds.
        old_sha = self.sha
        self.commit()
        self.fail = 'restart'
        self.assertFalse(edge.update(self.root))
        self.assertEqual((self.current / 'owo').read_text(), old_sha)
        self.assertEqual((self.current / 'owo-macrosd').read_text(), old_sha)
        self.fail = None
        self.assertTrue(edge.update(self.root))
        self.assertEqual((self.current / 'owo').read_text(), self.sha)
        self.assertEqual((self.current / 'owo-macrosd').read_text(), self.sha)
        meta = edge.read_release_metadata(self.current.resolve())
        self.assertEqual(meta['commits'], {'core': self.sha, 'macros': self.sha})

    def test_single_ls_remote_single_fetch_and_single_candidate_across_all_products(self):
        for binary in ('owo-speak', 'owo-printd', 'owo-osrsd', 'owo-frame'):
            (self.old / binary).write_text('original')
        orig_query = edge.query
        ls_remotes = []
        fetches = []

        def spy_query(*args, **kwargs):
            if args[:2] == ('git', 'ls-remote'):
                ls_remotes.append(args)
            elif args[:2] == ('git', 'fetch'):
                fetches.append((args, kwargs.get('cwd')))
            return orig_query(*args, **kwargs)

        with patch.object(edge, 'query', side_effect=spy_query):
            self.assertTrue(edge.update(self.root))

        self.assertEqual(len(ls_remotes), 1)
        self.assertEqual(len(fetches), 1)
        self.assertIn('--depth=1', fetches[0][0])
        self.assertEqual(self.builds, [['core', 'speak', 'macros', 'print', 'osrs', 'frame']])
        self.assertEqual(self.restarts, [['core', 'speak', 'macros', 'print', 'osrs', 'frame']])
        meta = edge.read_release_metadata(self.current.resolve())
        self.assertEqual(
            meta['commits'],
            {prod: self.sha for prod in ('core', 'speak', 'macros', 'print', 'osrs', 'frame')},
        )

    def test_legacy_pre_monorepo_receipt_upgrades_atomically(self):
        for binary in ('owo-osrsd', 'owo-frame'):
            (self.old / binary).write_text('original')
        # Simulate pre-monorepo release with divergent per-repo .cutting-edge-* receipts and no release.json.
        (self.old / '.cutting-edge-core').write_text('1' * 40 + '\n')
        (self.old / '.cutting-edge-macros').write_text('2' * 40 + '\n')
        (self.old / '.cutting-edge-osrs').write_text('3' * 40 + '\n')
        (self.old / '.cutting-edge-frame').write_text('4' * 40 + '\n')
        self.assertIsNone(edge.read_release_metadata(self.old))

        self.assertTrue(edge.update(self.root))
        upgraded = self.current.resolve()
        self.assertNotEqual(upgraded, self.old)
        meta = edge.read_release_metadata(upgraded)
        self.assertIsNotNone(meta)
        self.assertEqual(meta['source'], 'cutting-edge')
        self.assertEqual(meta['previous_release_id'], self.old.name)
        expected = {p: self.sha for p in ('core', 'macros', 'osrs', 'frame')}
        self.assertEqual(meta['commits'], expected)
        for prod in expected:
            self.assertEqual((upgraded / f'.cutting-edge-{prod}').read_text().strip(), self.sha)

        # Also verify legacy release.json with divergent multi-repo SHAs upgrades cleanly on next commit.
        self.commit()
        edge.write_release_metadata(upgraded, {
            'schema_version': 1,
            'release_id': upgraded.name,
            'created_unix_ms': 1_700_000_000_000,
            'source': 'cutting-edge',
            'previous_release_id': self.old.name,
            'commits': {'core': 'a' * 40, 'macros': 'b' * 40, 'osrs': 'c' * 40, 'frame': 'd' * 40},
            'apps': {},
        })
        self.assertTrue(edge.update(self.root))
        second = self.current.resolve()
        self.assertEqual(
            edge.read_release_metadata(second)['commits'],
            {p: self.sha for p in ('core', 'macros', 'osrs', 'frame')},
        )

    def test_speak_system_extension_skips_speak_with_log_and_updates_remaining_products(self):
        apps_dir = self.root / 'Applications'
        sys_ext = apps_dir / 'OwO Speak.app/Contents/Library/SystemExtensions/dev.owo.cam.systemextension'
        sys_ext.mkdir(parents=True)
        for binary in ('owo-osrsd', 'owo-frame'):
            (self.old / binary).write_text('original')
        prior_speak_sha = '9' * 40
        (self.old / '.cutting-edge-speak').write_text(prior_speak_sha + '\n')

        buf = io.StringIO()
        with patch.dict(os.environ, {'OWO_APP_BUNDLE_DIRS': str(apps_dir)}), redirect_stdout(buf):
            self.assertTrue(edge.update(self.root))
        output = buf.getvalue()
        self.assertIn('speak skipped', output)
        self.assertIn('SystemExtensions', output)
        self.assertEqual(self.builds, [['core', 'macros', 'osrs', 'frame']])
        self.assertEqual(self.restarts, [['core', 'macros', 'osrs', 'frame']])
        self.assertTrue(sys_ext.exists())
        meta = edge.read_release_metadata(self.current.resolve())
        self.assertEqual(meta['commits']['core'], self.sha)
        self.assertEqual(meta['commits']['macros'], self.sha)
        self.assertEqual(meta['commits']['osrs'], self.sha)
        self.assertEqual(meta['commits']['frame'], self.sha)
        self.assertEqual(meta['commits']['speak'], prior_speak_sha)

        # Next check at the same SHA must be a no-op (no rebuild loop because speak was skipped).
        buf2 = io.StringIO()
        with patch.dict(os.environ, {'OWO_APP_BUNDLE_DIRS': str(apps_dir)}), redirect_stdout(buf2):
            self.assertTrue(edge.update(self.root))
        self.assertEqual(len(self.builds), 1)
        self.assertIn('speak skipped', buf2.getvalue())

    def test_unsafe_head_never_builds(self):
        for output in ['', 'a'*40, 'zz\tHEAD', 'f'*39+'\tHEAD', '0'*40+'\trefs/pull/1/head']:
            with patch.object(edge, 'query', return_value=output):
                self.assertFalse(edge.update(self.root))
        self.assertEqual(self.builds, [])

    def test_reject_escaping_pointer(self):
        self.current.unlink()
        self.current.symlink_to('..')
        with self.assertRaises(RuntimeError):
            edge.update(self.root)
        self.assertEqual(self.builds, [])


class Activation(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(dir='/tmp')
        self.addCleanup(scratch.cleanup)
        self.home = Path(scratch.name).resolve()
        self.root = self.home / 'global/releases'
        self.old = self.root / 'before'
        self.new = self.root / 'after'
        self.current = self.root / 'current'
        self.old.mkdir(parents=True)
        self.current.symlink_to('before')
        env_patch = patch.dict(os.environ, {'OWO_APP_BUNDLE_DIRS': '', 'OWO_LAUNCHCTL': 'forbid'})
        env_patch.start()
        self.addCleanup(env_patch.stop)

    def test_reject_direct_worker(self):
        environment = dict(os.environ, HOME=str(self.home), OWO_HOME=str(self.home))
        environment.pop('OWO_UPDATE_MANAGED', None)
        worker = Path(__file__).with_name('cutting-edge-worker.sh')
        result = subprocess.run([worker], env=environment, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('owo updater check', result.stderr)

    def test_busy_services_deferred_before_swap(self):
        for product, response in (('speak', {'state': 'recording'}),
                                  ('speak', {'state': 'idle', 'active_meeting_id': 'A'}),
                                  ('macros', {'capturing': True})):
            with patch.object(edge, 'running', return_value={edge.PRODUCTS[product]: None}), \
                    patch.object(edge, 'control', return_value=response), \
                    patch.object(edge, 'stop') as stop:
                with self.assertRaises(RuntimeError):
                    edge.restart(product, self.old, self.new)
                stop.assert_not_called()
                self.assertEqual(self.current.resolve(), self.old)

    def test_failure_restores_previous_binary_and_arguments(self):
        previous = self.old / 'OwO Speak.app/Contents/MacOS/owo-speak'
        active = {'owo-speak': (21, previous, previous.relative_to(self.old), ['--window', '--live-audio'])}
        with patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'state': 'idle'}), \
                patch.object(edge, 'start') as start, patch.object(edge, 'stop') as stop, \
                patch.object(edge, 'ready', side_effect=[RuntimeError('offline'), None]):
            start.return_value.poll.return_value = None
            with self.assertRaisesRegex(RuntimeError, 'offline'):
                edge.restart('speak', self.old, self.new)
            self.assertEqual(self.current.resolve(), self.old)
            stop.assert_called_once_with(21, previous)
            start.return_value.terminate.assert_called_once()
            self.assertEqual(start.call_count, 2)
            start.assert_called_with(previous, ['--window', '--live-audio'])

    def test_prune_only_our_old_idle_versions(self):
        releases = []
        for i in range(6):
            directory = self.root / f'edge-core-aaaaaaaaaaaa-{i:08d}'
            directory.mkdir()
            (directory / '.cutting-edge-core').write_text('a'*40)
            os.utime(directory, (i, i))
            releases.append(directory)
        unrelated = self.root / 'edge-core-aaaaaaaaaaaa-abcdefgh'
        unrelated.mkdir()
        with patch.object(edge, 'query', return_value=str(releases[0] / 'owod')):
            edge.prune(self.root)
        self.assertEqual([p.exists() for p in releases], [True, False, False, True, True, True])
        self.assertTrue(unrelated.exists())
        self.assertTrue(self.current.exists())

    def test_codesign_identity_resolution(self):
        self.assertEqual(
            edge.resolve_identity({'OWO_CODESIGN_IDENTITY': 'Custom ID', 'OWO_DEV_CERT': 'OwO Dev'}),
            'Custom ID',
        )
        self.assertEqual(
            edge.resolve_identity({'OWO_CODESIGN_IDENTITY': '', 'OWO_DEV_CERT': 'OwO Dev'}),
            'OwO Dev',
        )
        # Empty lets scripts/codesign-owo.sh auto-detect Developer ID Application -> Apple Development.
        self.assertEqual(edge.resolve_identity({}), '')

    def test_stage_core_stages_runtime_packs_without_embedded_assets_and_refreshes_manifests(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            release_bins = source / 'target/release'
            release_bins.mkdir(parents=True)
            for name in ('owo', 'owod', 'owo-updater', 'owo-mux', 'owo-ptyd', 'owo-buddy-app', 'owo-authd'):
                p = release_bins / name
                p.write_text(f'bin-{name}')
                p.chmod(0o755)
            scripts_dir = source / 'scripts'
            scripts_dir.mkdir()
            for helper in ('cutting-edge-worker.sh', 'cutting_edge.py', 'codesign-owo.sh'):
                h = scripts_dir / helper
                h.write_text('#!/bin/sh\n')
                h.chmod(0o755)
            for crate, sid, ver in (('owo-mux', 'mux', '2.1.0'), ('owo-authd', 'auth', '2.1.0')):
                cdir = source / 'crates' / crate
                cdir.mkdir(parents=True)
                (cdir / 'owo-component.json').write_text(json.dumps({
                    'schema_version': 2,
                    'service_id': sid,
                    'version': ver,
                }))

            dest = self.root / 'staged-core'
            dest.mkdir()
            comps = dest / 'share/owo/components'
            comps.mkdir(parents=True)
            (comps / 'mux.json').write_text(json.dumps({'schema_version': 2, 'service_id': 'mux', 'version': '1.0.0'}))
            (comps / 'speak.json').write_text(json.dumps({'schema_version': 2, 'service_id': 'speak', 'version': '2.0.0'}))
            # Simulate legacy stale copies inherited from an older release.
            (dest / 'OwO Buddy.app/Contents').mkdir(parents=True)
            (dest / 'OwO Buddy.app/Contents/stale').write_text('old')
            (dest / 'libexec').mkdir(parents=True)
            (dest / 'libexec/owo-mux').write_text('stale-gui')
            (dest / 'owo-authd').write_text('stale-root-dupe')

            for biome_id in ('ancient-temple', 'space'):
                bdir = source / 'spec/packs/biomes' / biome_id
                (bdir / 'assets').mkdir(parents=True)
                (bdir / 'biome.json').write_text(json.dumps({'schema': 'owo.biome-pack.v2', 'id': biome_id}))
                (bdir / 'assets/ground.png').write_bytes(b'\x89PNG\r\n\x1a\n')
            live_home = self.root / 'owo-home'
            live_home.mkdir()

            commands = []

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                return MagicMock(returncode=0)

            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                edge.stage('core', source, dest)

            cargo_cmds = [c for c in commands if c[0] == 'cargo']
            self.assertEqual(len(cargo_cmds), 1)
            self.assertNotIn('owo-mux/embedded-fun-assets', cargo_cmds[0])
            self.assertTrue((dest / 'share/owo/packs/biomes/ancient-temple/biome.json').is_file())
            edge.sync_live_packs(dest, live_home)
            self.assertTrue((live_home / 'packs/biomes/ancient-temple/biome.json').is_file())
            self.assertTrue((live_home / 'packs/biomes/space/assets/ground.png').is_file())
            # Reject symlinked parent packs directory fail-closed without leaving temp dirs.
            bad_home = self.root / 'bad-owo-home'
            bad_home.mkdir()
            outside = self.root / 'outside-packs'
            outside.mkdir()
            (bad_home / 'packs').symlink_to(outside)
            with self.assertRaises(RuntimeError):
                edge.sync_live_packs(dest, bad_home)
            self.assertFalse(any(outside.iterdir()))

            # Canonical layout: bin/{owo,owod} + libexec/<daemon>; zero GUI binaries in libexec/ or root;
            # zero root-level daemon dupes.
            self.assertTrue((dest / 'bin/owo').is_file())
            self.assertTrue((dest / 'bin/owod').is_file())
            self.assertTrue((dest / 'libexec/owo-ptyd').is_file())
            self.assertTrue((dest / 'libexec/owo-authd').is_file())
            self.assertTrue((dest / 'libexec/owo-updater').is_file())
            self.assertTrue((dest / 'libexec/cutting_edge.py').is_file())
            self.assertFalse((dest / 'libexec/owo-mux').exists())
            self.assertFalse((dest / 'libexec/owo-buddy-app').exists())
            self.assertFalse((dest / 'owo-authd').exists())
            self.assertFalse((dest / 'OwO Buddy.app/Contents/stale').exists())

            pkg_mux = [c for c in commands if len(c) > 1 and c[1] == 'scripts/package-mux-app.sh']
            pkg_buddy = [c for c in commands if len(c) > 1 and c[1] == 'scripts/package-buddy-app.sh']
            self.assertEqual(len(pkg_mux), 1)
            self.assertEqual(len(pkg_buddy), 1)
            self.assertIn('--sign', pkg_mux[0])
            self.assertIn('--bundle-version', pkg_mux[0])
            self.assertIn('--sign', pkg_buddy[0])
            self.assertIn('--bundle-version', pkg_buddy[0])
            self.assertEqual(pkg_mux[0][-1], str(dest / edge.STAGED_APPS_DIRNAME))
            self.assertEqual(pkg_buddy[0][-1], str(dest / edge.STAGED_APPS_DIRNAME))

            codesign_helper_cmds = [c for c in commands if len(c) > 1 and c[1].endswith('scripts/codesign-owo.sh')]
            signed_targets = [c[-1] for c in codesign_helper_cmds]
            self.assertIn(str(dest / 'bin/owod'), signed_targets)
            self.assertIn(str(dest / 'libexec/owo-authd'), signed_targets)

            self.assertEqual(json.loads((comps / 'mux.json').read_text())['version'], '2.1.0')
            self.assertEqual(json.loads((comps / 'auth.json').read_text())['version'], '2.1.0')
            self.assertEqual(json.loads((comps / 'speak.json').read_text())['version'], '2.0.0')

            (release_bins / 'owo-buddy-app').unlink()
            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                with self.assertRaisesRegex(RuntimeError, 'missing core executable'):
                    edge.stage('core', source, dest)

    def test_running_tracks_buddy_app_bundle(self):
        owod_path = str(self.old / 'owod')
        buddy_path = str(self.old / 'OwO Buddy.app/Contents/MacOS/owo-buddy-app')

        def fake_query(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'101 {owod_path}\n202 {buddy_path}\n'
            if '-p' in args and '101' in args:
                return f'{owod_path} serve'
            if '-p' in args and '202' in args:
                return f'{buddy_path} --window'
            raise AssertionError(f'unexpected query: {args}')

        with patch.object(edge, 'query', side_effect=fake_query):
            found = edge.running(self.root, edge.CORE_SERVICES)
        self.assertIn('owod', found)
        self.assertIn('owo-buddy-app', found)
        self.assertEqual(found['owo-buddy-app'][0], 202)
        self.assertEqual(found['owo-buddy-app'][2], 'OwO Buddy.app/Contents/MacOS/owo-buddy-app')
        self.assertEqual(found['owo-buddy-app'][3], ['--window'])

    def test_restart_kickstarts_launchd_managed_authd_without_sigterm_or_popen(self):
        uid = os.getuid()
        owod_exe = self.old / 'owod'
        auth_exe = self.old / 'libexec/owo-authd'
        stats_exe = self.old / 'libexec/owo-stats'
        buddy_exe = self.old / 'OwO Buddy.app/Contents/MacOS/owo-buddy-app'
        active = {
            'owod': (100, owod_exe, 'owod', ['serve']),
            'owo-authd': (200, auth_exe, 'libexec/owo-authd', ['--serve']),
            'owo-stats': (300, stats_exe, 'libexec/owo-stats', []),
            'owo-buddy-app': (400, buddy_exe, 'OwO Buddy.app/Contents/MacOS/owo-buddy-app', ['--window']),
        }

        def fake_launchctl_print(cmd, **kwargs):
            target = cmd[2]
            if target.endswith('/dev.owo.owod'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/owod\n\tpid = 100\n')
            if target.endswith('/dev.owo.authd'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/libexec/owo-authd\n\tpid = 200\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'services': [
                    {'service_id': 'auth'}, {'service_id': 'stats'}, {'service_id': 'buddy'}
                ]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'query') as query, \
                patch.object(edge, 'stop') as stop, \
                patch.object(edge, 'start') as start, \
                patch.object(edge, 'ready') as ready:
            start.return_value.poll.return_value = None
            edge.restart('core', self.old, self.new)

            self.assertEqual(self.current.resolve(), self.new)
            stop.assert_has_calls([call(400, buddy_exe), call(300, stats_exe)])
            self.assertEqual(stop.call_count, 2)
            query.assert_has_calls([
                call('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.owod'),
                call('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.authd'),
            ])
            start.assert_has_calls([
                call(self.new / 'libexec/owo-stats', []),
                call(self.new / 'OwO Buddy.app/Contents/MacOS/owo-buddy-app', ['--window']),
            ])
            self.assertEqual(start.call_count, 2)
            self.assertIn(call(self.new, {'buddy'}), ready.call_args_list)
            self.assertEqual(ready.call_args_list[-1], call(self.new, {'auth', 'stats', 'buddy'}))

    def test_restart_rollback_kickstarts_launchd_managed_authd_back_to_old(self):
        uid = os.getuid()
        owod_exe = self.old / 'owod'
        auth_exe = self.old / 'libexec/owo-authd'
        stats_exe = self.old / 'libexec/owo-stats'
        active = {
            'owod': (100, owod_exe, 'owod', ['serve']),
            'owo-authd': (200, auth_exe, 'libexec/owo-authd', ['--serve']),
            'owo-stats': (300, stats_exe, 'libexec/owo-stats', []),
        }

        def fake_launchctl_print(cmd, **kwargs):
            target = cmd[2]
            if target.endswith('/dev.owo.owod'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/owod\n\tpid = 100\n')
            if target.endswith('/dev.owo.authd'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/libexec/owo-authd\n\tpid = 200\n')
            return MagicMock(returncode=113, stdout='')

        kick_targets_seen = []

        def fake_query(*args, **kwargs):
            kick_targets_seen.append((self.current.resolve(), args))
            return ''

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'services': [
                    {'service_id': 'auth'}, {'service_id': 'stats'}
                ]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, 'stop'), \
                patch.object(edge, 'start') as start, \
                patch.object(edge, 'ready', side_effect=[None, RuntimeError('auth offline'), None]):
            start.return_value.poll.return_value = None
            with self.assertRaisesRegex(RuntimeError, 'auth offline'):
                edge.restart('core', self.old, self.new)

            self.assertEqual(self.current.resolve(), self.old)
            self.assertEqual(kick_targets_seen, [
                (self.new, ('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.owod')),
                (self.new, ('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.authd')),
                (self.old, ('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.owod')),
                (self.old, ('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.authd')),
            ])
            start.return_value.terminate.assert_called_once()
            self.assertEqual(start.call_args_list[-1], call(stats_exe, []))

    def test_restart_rejects_mismatched_launchd_authd_pid(self):
        owod_exe = self.old / 'owod'
        auth_exe = self.old / 'libexec/owo-authd'
        active = {
            'owod': (100, owod_exe, 'owod', ['serve']),
            'owo-authd': (200, auth_exe, 'libexec/owo-authd', ['--serve']),
        }

        def fake_launchctl_print(cmd, **kwargs):
            target = cmd[2]
            if target.endswith('/dev.owo.owod'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/owod\n\tpid = 100\n')
            if target.endswith('/dev.owo.authd'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {self.root}/current/libexec/owo-authd\n\tpid = 999\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'services': [{'service_id': 'auth'}]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'stop') as stop:
            with self.assertRaisesRegex(RuntimeError, 'different launchd owo-authd'):
                edge.restart('core', self.old, self.new)
            stop.assert_not_called()
            self.assertEqual(self.current.resolve(), self.old)

    def _make_app_bundle(self, release_dir, app_name, binary_name, with_plist=True):
        bundle = release_dir / app_name
        exe = bundle / 'Contents' / 'MacOS' / binary_name
        exe.parent.mkdir(parents=True, exist_ok=True)
        exe.write_text('#!/bin/sh\n')
        exe.chmod(0o700)
        if with_plist:
            (bundle / 'Contents' / 'Info.plist').write_text('<plist/>')
        return bundle, exe

    def _fake_ps(self, alive_pids, uid=None):
        owner = os.getuid() if uid is None else uid

        def fake_query(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return '\n'.join(f'{pid} {path}' for pid, path in alive_pids.items())
            if '-p' in args and '-o' in args and 'uid=,comm=' in args:
                pid = int(args[args.index('-p') + 1])
                if pid in alive_pids:
                    return f'{owner} {alive_pids[pid]}'
                raise subprocess.CalledProcessError(1, args)
            raise AssertionError(f'unexpected query: {args}')

        return fake_query

    def test_start_app_bundle_uses_launchservices_open_with_env_and_args(self):
        bundle, exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        uid = os.getuid()
        ps_calls = []

        def fake_query(*args, **kwargs):
            ps_calls.append(args)
            if '-o' in args and 'pid=,comm=' in args:
                if len(ps_calls) == 1:
                    return f'111 {exe}\n'
                return f'111 {exe}\n222 {exe}\n'
            if '-p' in args and '222' in args:
                return f'{uid} {exe}'
            raise AssertionError(f'unexpected query: {args}')

        env = {'PATH': os.environ.get('PATH', ''), 'OWO_HOME': str(self.home),
               'OWO_CTL_SOCK': str(self.home / 'global/run/owod.sock')}
        with patch.object(edge.sys, 'platform', 'darwin'), \
                patch.dict(os.environ, env, clear=True), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge.subprocess, 'run') as run_mock, \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            handle = edge.start(exe, ['--window', '--live-audio'])
            self.assertIsNone(handle.poll())

        popen_mock.assert_not_called()
        run_mock.assert_called_once()
        cmd = run_mock.call_args[0][0]
        self.assertEqual(cmd, [
            '/usr/bin/open', '-n', '-g',
            '--env', f'OWO_HOME={self.home}',
            '--env', f'OWO_CTL_SOCK={self.home / "global/run/owod.sock"}',
            str(bundle),
            '--args', '--window', '--live-audio',
        ])
        self.assertNotIn('-a', cmd)
        self.assertNotIn('-W', cmd)
        self.assertEqual(run_mock.call_args.kwargs['timeout'], 15)
        self.assertTrue(run_mock.call_args.kwargs['check'])

    def test_start_app_bundle_omits_empty_env_and_flags(self):
        bundle, exe = self._make_app_bundle(self.new, 'OwO Speak.app', 'owo-speak')
        uid = os.getuid()
        ps_calls = []

        def fake_query(*args, **kwargs):
            ps_calls.append(args)
            if '-o' in args and 'pid=,comm=' in args:
                # Simulate brief LaunchServices spawn lag: empty on pre-snapshot and first poll, alive on second.
                if len(ps_calls) < 3:
                    return ''
                return f'303 {exe}\n'
            if '-p' in args and '303' in args:
                return f'{uid} {exe}'
            raise AssertionError(f'unexpected query: {args}')

        with patch.object(edge.sys, 'platform', 'darwin'), \
                patch.dict(os.environ, {'PATH': '/usr/bin'}, clear=True), \
                patch.object(edge.time, 'sleep'), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge.subprocess, 'run') as run_mock, \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            handle = edge.start(exe, [])
            self.assertIsNone(handle.poll())

        popen_mock.assert_not_called()
        self.assertEqual(run_mock.call_args[0][0], ['/usr/bin/open', '-n', '-g', str(bundle)])

    def test_start_non_bundle_missing_plist_symlink_and_non_darwin_use_direct_popen(self):
        self.new.mkdir(parents=True, exist_ok=True)
        bare = self.new / 'owod'
        bare.write_text('#!/bin/sh\n')
        _, no_plist_exe = self._make_app_bundle(self.new, 'OwO Mux.app', 'owo-mux', with_plist=False)
        valid_bundle, valid_exe = self._make_app_bundle(self.new, 'OwO Buddy.app', 'owo-buddy-app', with_plist=True)
        linked_bundle = self.new / 'Linked.app'
        linked_bundle.symlink_to(valid_bundle)
        linked_exe = linked_bundle / 'Contents' / 'MacOS' / 'owo-buddy-app'

        with patch.object(edge.subprocess, 'run') as run_mock, \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            with patch.object(edge.sys, 'platform', 'darwin'):
                edge.start(bare, ['serve'])
                edge.start(no_plist_exe, ['--headless'])
                edge.start(linked_exe, ['--window'])
            with patch.object(edge.sys, 'platform', 'linux'):
                edge.start(valid_exe, ['--window'])

        run_mock.assert_not_called()
        self.assertEqual(popen_mock.call_count, 4)
        self.assertEqual(popen_mock.call_args_list[0][0][0], [bare, 'serve'])
        self.assertEqual(popen_mock.call_args_list[1][0][0], [no_plist_exe, '--headless'])
        self.assertEqual(popen_mock.call_args_list[2][0][0], [linked_exe, '--window'])
        self.assertEqual(popen_mock.call_args_list[3][0][0], [valid_exe, '--window'])

    def test_restart_app_bundle_liveness_detects_early_exit_and_rolls_back(self):
        old_bundle, old_exe = self._make_app_bundle(self.old, 'OwO Macros.app', 'owo-macrosd')
        new_bundle, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        active = {
            'owo-macrosd': (50, old_exe, 'OwO Macros.app/Contents/MacOS/owo-macrosd', ['--daemon']),
        }
        launched_bundles = []
        alive_pids = {}

        def fake_open(cmd, **kwargs):
            launched_bundles.append(cmd)
            if str(new_bundle) in cmd:
                alive_pids[600] = str(new_exe)
            elif str(old_bundle) in cmd:
                alive_pids[601] = str(old_exe)
            return MagicMock(returncode=0)

        def fake_ready(release, required):
            if release == self.new:
                alive_pids.pop(600, None)

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge.time, 'sleep'), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'capturing': False}), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'ready', side_effect=fake_ready), \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids)), \
                patch.object(edge.subprocess, 'run', side_effect=fake_open), \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            with self.assertRaisesRegex(RuntimeError, 'updated service exited'):
                edge.restart('macros', self.old, self.new)

        popen_mock.assert_not_called()
        stop_mock.assert_called_once_with(50, old_exe)
        self.assertEqual(self.current.resolve(), self.old)
        self.assertEqual(len(launched_bundles), 2)
        self.assertIn(str(new_bundle), launched_bundles[0])
        self.assertIn(str(old_bundle), launched_bundles[1])

    def test_restart_app_bundle_rollback_terminates_launched_pid_safely(self):
        old_bundle, old_exe = self._make_app_bundle(self.old, 'OwO Speak.app', 'owo-speak')
        new_bundle, new_exe = self._make_app_bundle(self.new, 'OwO Speak.app', 'owo-speak')
        active = {
            'owo-speak': (70, old_exe, 'OwO Speak.app/Contents/MacOS/owo-speak', ['--live-audio']),
        }
        alive_pids = {}
        killed = []

        def fake_open(cmd, **kwargs):
            if str(new_bundle) in cmd:
                alive_pids[700] = str(new_exe)
            elif str(old_bundle) in cmd:
                alive_pids[701] = str(old_exe)
            return MagicMock(returncode=0)

        def fake_kill(pid, sig):
            killed.append((pid, sig))
            if sig == signal.SIGTERM:
                alive_pids.pop(pid, None)

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge.time, 'sleep'), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'state': 'idle'}), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'ready', side_effect=[RuntimeError('speak offline'), None]), \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids)), \
                patch.object(edge.subprocess, 'run', side_effect=fake_open), \
                patch.object(edge.subprocess, 'Popen') as popen_mock, \
                patch.object(edge.os, 'kill', side_effect=fake_kill):
            with self.assertRaisesRegex(RuntimeError, 'speak offline'):
                edge.restart('speak', self.old, self.new)

        popen_mock.assert_not_called()
        stop_mock.assert_called_once_with(70, old_exe)
        self.assertEqual(killed, [(700, signal.SIGTERM)])
        self.assertEqual(self.current.resolve(), self.old)
        self.assertNotIn(700, alive_pids)
        self.assertIn(701, alive_pids)

    def test_restart_app_bundle_stays_alive_succeeds(self):
        old_bundle, old_exe = self._make_app_bundle(self.old, 'OwO Macros.app', 'owo-macrosd')
        new_bundle, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        active = {
            'owo-macrosd': (50, old_exe, 'OwO Macros.app/Contents/MacOS/owo-macrosd', ['--daemon']),
        }
        launched = []
        alive_pids = {}

        def fake_open(cmd, **kwargs):
            launched.append(cmd)
            if str(new_bundle) in cmd:
                alive_pids[610] = str(new_exe)
            return MagicMock(returncode=0)

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'capturing': False}), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'ready') as ready_mock, \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids)), \
                patch.object(edge.subprocess, 'run', side_effect=fake_open), \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            edge.restart('macros', self.old, self.new)

        popen_mock.assert_not_called()
        stop_mock.assert_called_once_with(50, old_exe)
        ready_mock.assert_called_once_with(self.new, {'macros'})
        self.assertEqual(self.current.resolve(), self.new)
        self.assertEqual(len(launched), 1)
        self.assertIn(str(new_bundle), launched[0])
        self.assertNotIn(str(old_bundle), launched[0])

    def test_restart_app_bundle_rolls_back_when_open_fails(self):
        old_bundle, old_exe = self._make_app_bundle(self.old, 'OwO Macros.app', 'owo-macrosd')
        new_bundle, _ = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        active = {
            'owo-macrosd': (50, old_exe, 'OwO Macros.app/Contents/MacOS/owo-macrosd', []),
        }
        alive_pids = {}

        def fake_open(cmd, **kwargs):
            if str(new_bundle) in cmd:
                raise subprocess.CalledProcessError(1, cmd)
            alive_pids[612] = str(old_exe)
            return MagicMock(returncode=0)

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'capturing': False}), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'ready') as ready_mock, \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids)), \
                patch.object(edge.subprocess, 'run', side_effect=fake_open), \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            with self.assertRaises(subprocess.CalledProcessError):
                edge.restart('macros', self.old, self.new)

        popen_mock.assert_not_called()
        stop_mock.assert_called_once_with(50, old_exe)
        ready_mock.assert_called_once_with(self.old, {'macros'})
        self.assertEqual(self.current.resolve(), self.old)
        self.assertIn(612, alive_pids)

    def test_launched_app_late_discovery_symlink_matching_and_idempotent_exit(self):
        _, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        alias_root = self.root / 'alias-after'
        alias_root.symlink_to(self.new)
        alias_exe = alias_root / 'OwO Macros.app/Contents/MacOS/owo-macrosd'
        uid = os.getuid()
        alive = False

        def fake_query(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                lines = ['10 zsh', '11 /nonexistent/broken/other']
                if alive:
                    lines.append(f'809 {alias_exe}')
                return '\n'.join(lines)
            if '-p' in args and '809' in args:
                if alive:
                    return f'{uid} {alias_exe}'
                raise subprocess.CalledProcessError(1, args)
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'LAUNCH_DISCOVER_ATTEMPTS', 2), \
                patch.object(edge.time, 'sleep'), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge.subprocess, 'run'), \
                patch.object(edge.subprocess, 'Popen') as popen_mock:
            handle = edge.start(new_exe, [])
            # Still spawning: poll() returns non-None until PID appears.
            self.assertEqual(handle.poll(), 1)
            # Late LaunchServices spawn via symlinked path resolves cleanly.
            alive = True
            self.assertIsNone(handle.poll())
            # Once exited, repeated poll() calls return the same exit code.
            alive = False
            self.assertEqual(handle.poll(), 0)
            self.assertEqual(handle.poll(), 0)

        popen_mock.assert_not_called()

    def test_same_exe_ignores_unresolvable_unrelated_paths(self):
        _, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        loop_dir = self.root / 'loop'
        loop_dir.symlink_to(loop_dir)
        bad_same_name = str(loop_dir / 'owo-macrosd')
        self.assertFalse(edge._same_exe(bad_same_name, new_exe))
        self.assertFalse(edge._same_exe('owo-macrosd', new_exe))
        self.assertTrue(edge._same_exe(str(new_exe), new_exe))

    def test_launched_app_refuses_to_signal_recycled_or_foreign_pid_and_handles_timeout(self):
        _, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        uid = os.getuid()
        ps_calls = []

        def fake_query(*args, **kwargs):
            ps_calls.append(args)
            if '-o' in args and 'pid=,comm=' in args:
                if len(ps_calls) == 1:
                    return ''
                return f'808 {new_exe}\n'
            if '-p' in args and '808' in args:
                return f'{uid} /usr/bin/unrelated'
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge.subprocess, 'run'), \
                patch.object(edge.subprocess, 'Popen') as popen_mock, \
                patch.object(edge.os, 'kill') as kill_mock:
            handle = edge.start(new_exe, [])
            handle.terminate()
            self.assertEqual(handle.poll(), 0)

        popen_mock.assert_not_called()
        kill_mock.assert_not_called()

        # Foreign UID owning same comm must also be rejected.
        alive_pids = {810: str(new_exe)}
        with patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids, uid=uid + 1)), \
                patch.object(edge.os, 'kill') as kill_mock:
            foreign = edge._LaunchedApp(new_exe, set())
            foreign._pid = 810
            foreign.terminate()
            self.assertEqual(foreign.poll(), 0)
        kill_mock.assert_not_called()

        # wait(timeout=0) raises TimeoutExpired while process remains alive; PermissionError is handled.
        with patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids, uid=uid)), \
                patch.object(edge.os, 'kill', side_effect=PermissionError):
            stuck = edge._LaunchedApp(new_exe, set())
            stuck._pid = 810
            with self.assertRaises(subprocess.TimeoutExpired):
                stuck.wait(timeout=0)
            stuck.terminate()
            self.assertEqual(stuck.poll(), 0)

    def test_running_accepts_canonical_socket_and_rejects_custom_socket(self):
        sock = self.home / 'global/run/owod.sock'
        buddyd = self.old / 'libexec/owo-buddyd'
        hw = self.old / 'libexec/owo-hw-broker'
        stats = self.old / 'libexec/owo-stats'

        def fake_query_canonical(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'101 {buddyd}\n102 {hw}\n103 {stats}\n'
            if '-p' in args and '101' in args:
                return f'{buddyd} --socket {sock}'
            if '-p' in args and '102' in args:
                return f'{hw} --socket={sock}'
            if '-p' in args and '103' in args:
                return f'{stats} --socket {sock}'
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_HOME': str(self.home), 'OWO_CTL_SOCK': ''}), \
                patch.object(edge, 'query', side_effect=fake_query_canonical):
            found = edge.running(self.root, edge.CORE_SERVICES, app_dirs=())
        self.assertEqual(set(found.keys()), {'owo-buddyd', 'owo-hw-broker', 'owo-stats'})

        def fake_query_custom(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'101 {buddyd}\n'
            if '-p' in args and '101' in args:
                return f'{buddyd} --socket /tmp/non-canonical.sock'
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_HOME': str(self.home), 'OWO_CTL_SOCK': ''}), \
                patch.object(edge, 'query', side_effect=fake_query_custom):
            with self.assertRaisesRegex(RuntimeError, 'custom socket in use'):
                edge.running(self.root, edge.CORE_SERVICES, app_dirs=())

    def test_running_tracks_processes_across_applications_and_releases(self):
        apps_dir = self.home / 'Applications'
        _, mux_exe = self._make_app_bundle(apps_dir, 'OwO Mux.app', 'owo-mux')
        owod_exe = self.old / 'bin/owod'
        owod_exe.parent.mkdir(parents=True, exist_ok=True)
        owod_exe.write_text('#!/bin/sh\n')

        def fake_query(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'10 {owod_exe}\n20 {mux_exe}\n'
            if '-p' in args and '10' in args:
                return f'{owod_exe} serve'
            if '-p' in args and '20' in args:
                return f'{mux_exe} --window'
            raise AssertionError(f'unexpected query: {args}')

        with patch.object(edge, 'query', side_effect=fake_query):
            found = edge.running(self.root, edge.CORE_SERVICES, app_dirs=(apps_dir,))
        self.assertEqual(found['owod'][2], 'bin/owod')
        self.assertEqual(found['owo-mux'][0], 20)
        self.assertEqual(found['owo-mux'][2], str(mux_exe))

    def test_speak_error_state_is_safe_to_restart(self):
        old_bundle, old_exe = self._make_app_bundle(self.old, 'OwO Speak.app', 'owo-speak')
        new_bundle, new_exe = self._make_app_bundle(self.new, 'OwO Speak.app', 'owo-speak')
        active = {'owo-speak': (55, old_exe, 'OwO Speak.app/Contents/MacOS/owo-speak', [])}
        alive_pids = {}

        def fake_open(cmd, **kwargs):
            if str(new_bundle) in cmd:
                alive_pids[555] = str(new_exe)
            return MagicMock(returncode=0)

        with patch.dict(os.environ, {'OWO_APP_LAUNCH': ''}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'state': 'error'}), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'ready') as ready_mock, \
                patch.object(edge, 'query', side_effect=self._fake_ps(alive_pids)), \
                patch.object(edge.subprocess, 'run', side_effect=fake_open):
            edge.restart('speak', self.old, self.new)
        stop_mock.assert_called_once_with(55, old_exe)
        ready_mock.assert_called_once_with(self.new, {'speak'})

    def test_forbid_env_guards_block_launchctl_and_app_launch(self):
        _, new_exe = self._make_app_bundle(self.new, 'OwO Macros.app', 'owo-macrosd')
        with patch.dict(os.environ, {'OWO_APP_LAUNCH': 'forbid'}), \
                patch.object(edge.sys, 'platform', 'darwin'), \
                patch.object(edge.subprocess, 'run') as run_mock:
            with self.assertRaisesRegex(RuntimeError, 'OWO_APP_LAUNCH=forbid'):
                edge.start(new_exe, [])
            run_mock.assert_not_called()

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge.subprocess, 'run') as run_mock:
            with self.assertRaisesRegex(RuntimeError, 'OWO_LAUNCHCTL=forbid'):
                edge.query('launchctl', 'kickstart', '-k', 'gui/501/dev.owo.owod')
            run_mock.assert_not_called()

    def test_restart_verifies_new_hub_pid_and_epoch(self):
        # Same (hub_pid, hub_epoch) must NOT pass verification; new identity passes.
        self.assertFalse(edge._hub_identity_changed((100, 1), (100, 1)))
        self.assertFalse(edge._hub_identity_changed((100, 1), (101, 1)))
        self.assertFalse(edge._hub_identity_changed((100, 1), (100, 2)))
        self.assertFalse(edge._hub_identity_changed((100, 1), None))
        self.assertTrue(edge._hub_identity_changed((100, 1), (101, 2)))

        probes = [(100, 1), (101, 2)]
        with patch.object(edge, 'probe_hub_identity', side_effect=probes), \
                patch.object(edge, 'control', return_value={'services': []}), \
                patch.object(edge.time, 'sleep'):
            edge.ready(self.new, set(), previous_hub_identity=(100, 1))

    def test_restart_auto_restarts_ptyd_only_when_zero_live_sessions(self):
        owod_exe = self.old / 'bin/owod'
        ptyd_exe = self.old / 'libexec/owo-ptyd'
        core_active = {'owod': (100, owod_exe, 'bin/owod', ['serve'])}
        ptyd_active = {'owo-ptyd': (200, ptyd_exe, 'libexec/owo-ptyd', ['serve'])}

        def fake_running(root, services, app_dirs=None):
            return ptyd_active if 'owo-ptyd' in services else dict(core_active)

        # Case 1: 0 live PTYs -> owo-ptyd is stopped and restarted.
        def fake_control_zero(release, *args):
            if args == ('--discover',):
                return {'services': [{'service_id': 'ptyd'}]}
            if args == ('ptyd', 'session_list'):
                return {'sessions': [{'live': False}]}
            return {}

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', side_effect=fake_running), \
                patch.object(edge, 'control', side_effect=fake_control_zero), \
                patch.object(edge, 'probe_hub_identity', return_value=None), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'start') as start_mock, \
                patch.object(edge, 'ready'):
            start_mock.return_value.poll.return_value = None
            edge.restart('core', self.old, self.new)
        stop_mock.assert_any_call(200, ptyd_exe)

        # Reset pointer for Case 2: 1 live PTY -> owo-ptyd MUST NOT be stopped.
        edge.switch(self.current, self.old)

        def fake_control_live(release, *args):
            if args == ('--discover',):
                return {'services': [{'service_id': 'ptyd'}]}
            if args == ('ptyd', 'session_list'):
                return {'sessions': [{'live': True}]}
            return {}

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', side_effect=fake_running), \
                patch.object(edge, 'control', side_effect=fake_control_live), \
                patch.object(edge, 'probe_hub_identity', return_value=None), \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'start') as start_mock, \
                patch.object(edge, 'ready'):
            start_mock.return_value.poll.return_value = None
            edge.restart('core', self.old, self.new)
        for c in stop_mock.call_args_list:
            self.assertNotEqual(c, call(200, ptyd_exe))

    def test_restart_waits_for_buddy_before_opening_buddy_app(self):
        owod_exe = self.old / 'bin/owod'
        buddyd_exe = self.old / 'libexec/owo-buddyd'
        buddy_app_exe = self.old / 'OwO Buddy.app/Contents/MacOS/owo-buddy-app'
        active = {
            'owod': (100, owod_exe, 'bin/owod', ['serve']),
            'owo-buddyd': (150, buddyd_exe, 'libexec/owo-buddyd', []),
            'owo-buddy-app': (200, buddy_app_exe, 'OwO Buddy.app/Contents/MacOS/owo-buddy-app', []),
        }
        events = []

        def fake_start(exe, flags):
            events.append(('start', Path(exe).name))
            m = MagicMock()
            m.poll.return_value = None
            return m

        def fake_ready(release, required, previous_hub_identity=None):
            events.append(('ready', sorted(required)))

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'services': [{'service_id': 'buddy'}]}), \
                patch.object(edge, 'probe_hub_identity', return_value=None), \
                patch.object(edge, 'stop'), \
                patch.object(edge, 'start', side_effect=fake_start), \
                patch.object(edge, 'ready', side_effect=fake_ready):
            edge.restart('core', self.old, self.new)

        self.assertLess(events.index(('start', 'owo-buddyd')), events.index(('ready', ['buddy'])))
        self.assertLess(events.index(('ready', ['buddy'])), events.index(('start', 'owo-buddy-app')))

    def test_stage_macros_preserves_bundle_app_signature_without_resigning(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            pkg = source / 'swift/owo-macros'
            (pkg / '.build/release').mkdir(parents=True)
            (pkg / '.build/release/owo-macrosd').write_text('bin')
            dest = self.root / 'staged-macros'
            dest.mkdir()
            (dest / 'libexec').mkdir()
            (dest / 'libexec/owo-macrosd').write_text('stale-gui')

            commands = []
            cwds = []

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                cwds.append(kwargs.get('cwd'))
                return MagicMock(returncode=0)

            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                edge.stage('macros', source, dest)

            self.assertEqual(commands[0], ('swift', 'build', '-c', 'release', '--product', 'owo-macrosd'))
            self.assertEqual(cwds[0], pkg)
            # Must NOT re-sign OwO Macros.app (bundle-app.sh already signs with runtime + DR + entitlements).
            self.assertFalse(any(c[:2] == ('codesign', '--force') for c in commands))
            verify_cmds = [c for c in commands if c[:4] == ('codesign', '--verify', '--deep', '--strict')]
            self.assertEqual(len(verify_cmds), 1)
            self.assertTrue(verify_cmds[0][-1].endswith(f'{edge.STAGED_APPS_DIRNAME}/OwO Macros.app'))
            self.assertFalse((dest / 'libexec/owo-macrosd').exists())

    def test_monorepo_product_registration_and_single_remote(self):
        self.assertEqual(edge.MONOREPO_REPO, 'OwO-Workshop/owo-core.git')
        self.assertEqual(edge.remote(), 'https://github.com/OwO-Workshop/owo-core.git')
        self.assertFalse(hasattr(edge, 'PRODUCT_REPOS'))
        self.assertEqual(edge.PRODUCT_SUBDIRS['print'], 'apps/owo-print')
        self.assertEqual(edge.PRODUCT_SUBDIRS['osrs'], 'apps/owo-osrs')
        self.assertEqual(edge.PRODUCT_SUBDIRS['speak'], 'swift/owo-speak')
        self.assertEqual(edge.PRODUCT_SUBDIRS['macros'], 'swift/owo-macros')
        self.assertEqual(edge.PRODUCT_SUBDIRS['frame'], 'swift/owo-frame')
        self.assertEqual(edge.PRODUCTS['osrs'], 'owo-osrsd')
        self.assertEqual(edge.APPS['osrs'], 'OwO OSRS.app')
        self.assertEqual(edge.BINARY_APPS['owo-osrsd'], 'OwO OSRS.app')
        self.assertEqual(edge.LAUNCHD_LABELS['owo-osrsd'], 'dev.owo.osrsd')

    def test_stage_osrs_builds_rust_binary_packages_and_verifies_without_resigning(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            release_bins = source / 'target/release'
            release_bins.mkdir(parents=True)
            osrsd = release_bins / 'owo-osrsd'
            osrsd.write_text('bin-osrsd')
            osrsd.chmod(0o755)
            plugin_dir = source / 'apps/owo-osrs/runelite-plugin'
            plugin_jar = plugin_dir / 'build/libs/owo-osrs-bridge.jar'
            plugin_jar.parent.mkdir(parents=True)
            plugin_jar.write_bytes(b'PK\x03\x04fake-jar')

            dest = self.root / 'staged-osrs'
            dest.mkdir()
            (dest / 'owo-osrsd').write_text('stale-root')
            (dest / 'libexec').mkdir()
            (dest / 'libexec/owo-osrsd').write_text('stale-libexec')

            commands = []
            cwds = []

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                cwds.append(kwargs.get('cwd'))
                return MagicMock(returncode=0)

            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                edge.stage('osrs', source, dest)

            self.assertEqual(commands[0], ('cargo', 'build', '--locked', '--release', '--bin', 'owo-osrsd'))
            self.assertEqual(commands[1], ('./gradlew', '--no-daemon', 'jar'))
            self.assertEqual(cwds[1], plugin_dir)
            self.assertFalse(any(c[0] == 'swift' for c in commands))
            pkg_cmds = [c for c in commands if len(c) > 1 and c[1] == 'apps/owo-osrs/scripts/package-app.sh']
            self.assertEqual(len(pkg_cmds), 1)
            self.assertIn('--sign', pkg_cmds[0])
            self.assertIn('--bundle-version', pkg_cmds[0])
            self.assertIn(str(osrsd), pkg_cmds[0])
            self.assertIn('--plugin-jar', pkg_cmds[0])
            self.assertIn(str(plugin_jar), pkg_cmds[0])
            self.assertEqual(pkg_cmds[0][-1], str(dest / edge.STAGED_APPS_DIRNAME))
            self.assertFalse(any(c[:2] == ('codesign', '--force') for c in commands))
            verify_cmds = [c for c in commands if c[:6] == ('codesign', '--verify', '--deep', '--strict', '-v', '--')]
            self.assertEqual(len(verify_cmds), 1)
            self.assertTrue(verify_cmds[0][-1].endswith(f'{edge.STAGED_APPS_DIRNAME}/OwO OSRS.app'))
            self.assertFalse((dest / 'owo-osrsd').exists())
            self.assertFalse((dest / 'libexec/owo-osrsd').exists())

            plugin_jar.unlink()
            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                with self.assertRaisesRegex(RuntimeError, 'missing osrs plugin jar'):
                    edge.stage('osrs', source, dest)

            plugin_jar.write_bytes(b'PK\x03\x04fake-jar')
            osrsd.unlink()
            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                with self.assertRaisesRegex(RuntimeError, 'missing osrs executable'):
                    edge.stage('osrs', source, dest)

    def test_busy_osrs_service_deferred_before_stop_or_swap(self):
        staged = self.new / edge.STAGED_APPS_DIRNAME / 'OwO OSRS.app'
        staged.mkdir(parents=True)
        for status in (
            {'running': True, 'state': 'running'},
            {'running': False, 'state': 'launching'},
            {'running': False, 'state': 'stopping'},
        ):
            with patch.object(edge, 'running', return_value={'owo-osrsd': (99, self.old / 'owo-osrsd', 'owo-osrsd', [])}), \
                    patch.object(edge, 'control', return_value=status), \
                    patch.object(edge, 'stop') as stop_mock, \
                    patch.object(edge, 'swap_staged_apps') as swap_mock:
                with self.assertRaisesRegex(RuntimeError, 'OSRS is busy'):
                    edge.restart('osrs', self.old, self.new)
                stop_mock.assert_not_called()
                swap_mock.assert_not_called()
                self.assertEqual(self.current.resolve(), self.old)

    def test_stage_print_builds_rust_binary_packages_and_verifies_without_resigning(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            release_bins = source / 'target/release'
            release_bins.mkdir(parents=True)
            printd = release_bins / 'owo-printd'
            printd.write_text('bin-printd')
            printd.chmod(0o755)

            dest = self.root / 'staged-print'
            dest.mkdir()
            (dest / 'owo-printd').write_text('stale-root')
            (dest / 'libexec').mkdir()
            (dest / 'libexec/owo-printd').write_text('stale-libexec')

            commands = []

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                return MagicMock(returncode=0)

            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                edge.stage('print', source, dest)

            self.assertEqual(commands[0], ('cargo', 'build', '--locked', '--release', '--bin', 'owo-printd'))
            self.assertFalse(any(c[0] == 'swift' for c in commands))
            pkg_cmds = [c for c in commands if len(c) > 1 and c[1] == 'apps/owo-print/scripts/package-app.sh']
            self.assertEqual(len(pkg_cmds), 1)
            self.assertIn('--sign', pkg_cmds[0])
            self.assertIn('--bundle-version', pkg_cmds[0])
            self.assertIn(str(printd), pkg_cmds[0])
            self.assertEqual(pkg_cmds[0][-1], str(dest / edge.STAGED_APPS_DIRNAME))
            self.assertFalse(any(c[:2] == ('codesign', '--force') for c in commands))
            verify_cmds = [c for c in commands if c[:6] == ('codesign', '--verify', '--deep', '--strict', '-v', '--')]
            self.assertEqual(len(verify_cmds), 1)
            self.assertTrue(verify_cmds[0][-1].endswith(f'{edge.STAGED_APPS_DIRNAME}/OwO Print.app'))
            self.assertFalse((dest / 'owo-printd').exists())
            self.assertFalse((dest / 'libexec/owo-printd').exists())

            printd.unlink()
            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                with self.assertRaisesRegex(RuntimeError, 'missing print executable'):
                    edge.stage('print', source, dest)

    def test_running_tracks_print_app_bundle_and_restart_kickstarts_launchd(self):
        apps_dir = self.home / 'Applications'
        _, print_exe = self._make_app_bundle(apps_dir, 'OwO Print.app', 'owo-printd')
        uid = os.getuid()

        def fake_ps(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'410 {print_exe}\n'
            if '-p' in args and '410' in args:
                return f'{print_exe} --socket {self.home}/global/run/owod.sock'
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_HOME': str(self.home), 'OWO_CTL_SOCK': ''}), \
                patch.object(edge, 'query', side_effect=fake_ps):
            found = edge.running(self.root, {'owo-printd': 'print'}, app_dirs=(apps_dir,))
        self.assertEqual(found['owo-printd'][0], 410)
        self.assertEqual(found['owo-printd'][2], str(print_exe))

        def fake_launchctl_print(cmd, **kwargs):
            if cmd[2].endswith('/dev.owo.printd'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {print_exe}\n\tpid = 410\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=found), \
                patch.object(edge, 'control', return_value={'printers': []}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'query') as query_mock, \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'start') as start_mock, \
                patch.object(edge, 'ready') as ready_mock:
            edge.restart('print', self.old, self.new)

        self.assertEqual(self.current.resolve(), self.new)
        stop_mock.assert_not_called()
        start_mock.assert_not_called()
        query_mock.assert_called_once_with('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.printd')
        ready_mock.assert_called_once_with(self.new, {'print'})

        # Mismatched launchd PID on bundle-hosted owo-printd must fail closed (never silently continue).
        edge.switch(self.current, self.old)

        def fake_launchctl_mismatch(cmd, **kwargs):
            if cmd[2].endswith('/dev.owo.printd'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {print_exe}\n\tpid = 999\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=found), \
                patch.object(edge, 'control', return_value={'printers': [{'id': 'h2c', 'state': 'idle'}]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_mismatch), \
                patch.object(edge, 'stop') as stop_mock:
            with self.assertRaisesRegex(RuntimeError, 'different launchd owo-printd'):
                edge.restart('print', self.old, self.new)
            stop_mock.assert_not_called()
            self.assertEqual(self.current.resolve(), self.old)

    def test_busy_print_service_deferred_before_stop_or_swap(self):
        staged = self.new / edge.STAGED_APPS_DIRNAME / 'OwO Print.app'
        staged.mkdir(parents=True)
        for state in ('running', 'prepare', 'pause'):
            with patch.object(edge, 'running', return_value={'owo-printd': (88, self.old / 'owo-printd', 'owo-printd', [])}), \
                    patch.object(edge, 'control', return_value={'printers': [{'id': 'h2c', 'state': state}]}), \
                    patch.object(edge, 'stop') as stop_mock, \
                    patch.object(edge, 'swap_staged_apps') as swap_mock:
                with self.assertRaisesRegex(RuntimeError, 'Print is busy'):
                    edge.restart('print', self.old, self.new)
            stop_mock.assert_not_called()
            swap_mock.assert_not_called()
            self.assertEqual(self.current.resolve(), self.old)

    def test_chronological_release_ids_release_json_and_prune(self):
        releases = []
        for i in range(5):
            rel_id = edge.next_chronological_release_id(self.root, f'{i:012x}')
            d = self.root / rel_id
            d.mkdir()
            edge.write_release_metadata(d, {
                'schema_version': 1,
                'release_id': rel_id,
                'created_unix_ms': 1_700_000_000_000 + i * 1000,
                'source': 'cutting-edge',
                'previous_release_id': None,
                'commits': {'core': f'{i:040x}'},
                'apps': {},
            })
            os.utime(d, (1000 + i, 1000 + i))
            releases.append(d)
        self.assertEqual([d.name for d in releases], sorted(d.name for d in releases))
        with patch.object(edge, 'query', return_value=''):
            edge.prune(self.root)
        self.assertEqual([d.exists() for d in releases], [False, False, True, True, True])

    def test_dev_swap_uses_owo_home_and_acquires_activate_lock(self):
        import fcntl
        script = Path(__file__).resolve().with_name('dev-swap.sh')
        releases = self.home / 'global/releases'
        releases.mkdir(parents=True, exist_ok=True)
        lock_file = (releases / '.activate.lock').open('a')
        self.addCleanup(lock_file.close)
        fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        # Exercise BOTH flagged AND zero-argument invocation under /bin/bash (macOS Bash 3.2 set -u).
        for extra_args in (['--no-sign', '--no-app-swap'], []):
            res = subprocess.run(
                ['/bin/bash', str(script), *extra_args],
                env=dict(os.environ, HOME=str(self.home), OWO_HOME=str(self.home), OWO_DEV_SWAP_LOCKED='0'),
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn('unbound variable', res.stderr)
            self.assertIn('.activate.lock', res.stderr)

    def test_busy_service_never_calls_swap_staged_apps(self):
        staged = self.new / edge.STAGED_APPS_DIRNAME / 'OwO Speak.app'
        staged.mkdir(parents=True)
        with patch.object(edge, 'running', return_value={'owo-speak': (55, self.old / 'owo-speak', 'owo-speak', [])}), \
                patch.object(edge, 'control', return_value={'state': 'recording'}), \
                patch.object(edge, 'swap_staged_apps') as swap_mock:
            with self.assertRaisesRegex(RuntimeError, 'Speak is busy'):
                edge.restart('speak', self.old, self.new)
        swap_mock.assert_not_called()

    def test_swap_staged_apps_rolls_back_first_app_on_second_failure(self):
        staged_dir = self.new / edge.STAGED_APPS_DIRNAME
        (staged_dir / 'OwO Buddy.app').mkdir(parents=True)
        (staged_dir / 'OwO Mux.app').mkdir(parents=True)
        archive_buddy = self.new / edge.APPS_ARCHIVE_DIRNAME / 'OwO Buddy.archive'
        archive_buddy.mkdir(parents=True)

        calls = []

        def fake_query(*args, **kwargs):
            calls.append(args)
            if '--name' in args and args[args.index('--name') + 1] == 'OwO Buddy.app':
                return json.dumps({
                    'swapped_apps': [{
                        'bundle_name': 'OwO Buddy.app',
                        'canonical_path': str(self.home / 'Applications/OwO Buddy.app'),
                        'archive_path': str(archive_buddy),
                        'swapped_existing': True,
                    }]
                })
            raise RuntimeError('DR continuity mismatch on OwO Mux.app')

        with patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, 'restore_archived_apps') as restore_mock:
            with self.assertRaisesRegex(RuntimeError, 'DR continuity'):
                edge.swap_staged_apps(self.new)
        restore_mock.assert_called_once()
        restored_map = restore_mock.call_args[0][1]
        self.assertIn('OwO Buddy.app', restored_map)

    def test_restart_failure_restores_archived_app_before_relaunching_old_app(self):
        apps_dir = self.home / 'Applications'
        _, canon_exe = self._make_app_bundle(apps_dir, 'OwO Speak.app', 'owo-speak')
        staged_dir = self.new / edge.STAGED_APPS_DIRNAME
        self._make_app_bundle(staged_dir, 'OwO Speak.app', 'owo-speak')
        active = {'owo-speak': (77, canon_exe, str(canon_exe), [])}
        events = []

        def fake_swap(release, old_release=None, apps_dir=None):
            events.append('swap')
            return {'OwO Speak.app': {
                'bundle_name': 'OwO Speak.app',
                'canonical_path': str(apps_dir or self.home / 'Applications/OwO Speak.app'),
                'archive_path': str(self.new / 'apps-archive/OwO Speak.archive'),
                'swapped_existing': True,
            }}

        def fake_restore(release, swapped):
            events.append('restore')

        def fake_start(exe, flags):
            events.append(('start', Path(exe).name))
            m = MagicMock()
            m.poll.return_value = None
            return m

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'state': 'idle'}), \
                patch.object(edge, 'stop'), \
                patch.object(edge, 'swap_staged_apps', side_effect=fake_swap), \
                patch.object(edge, 'restore_archived_apps', side_effect=fake_restore), \
                patch.object(edge, 'start', side_effect=fake_start), \
                patch.object(edge, 'ready', side_effect=[RuntimeError('new app crashed'), None]):
            with self.assertRaisesRegex(RuntimeError, 'new app crashed'):
                edge.restart('speak', self.old, self.new)

        # Must restore archived `.app` STRICTLY BEFORE the rollback start of the old app.
        self.assertEqual(events, ['swap', ('start', 'owo-speak'), 'restore', ('start', 'owo-speak')])

    def test_open_activate_lock_rejects_symlink(self):
        outside = self.home / 'outside-lock'
        outside.write_text('x')
        (self.root / edge.ACTIVATE_LOCK_FILENAME).symlink_to(outside)
        with self.assertRaises(OSError):
            edge.open_activate_lock(self.root)

    def test_install_updater_canonical_release_updates_bin_and_libexec_and_persists_env(self):
        installer = Path(__file__).resolve().with_name('install-updater.sh')
        home = self.home / 'canon-inst'
        root = home / '.owo/global/releases'
        rel = root / '20261217T160000Z-0001-aaaaaaaaaaaa'
        (rel / 'bin').mkdir(parents=True)
        (rel / 'libexec').mkdir(parents=True)
        (rel / 'bin/owod').write_text('#!/bin/sh\n')
        (rel / 'bin/owo').write_text('#!/bin/sh\necho old-owo\n')
        (rel / 'libexec/owo-updater').write_text('#!/bin/sh\necho old-upd\n')
        (rel / 'libexec/cutting_edge.py').write_text('# old\n')
        (rel / 'libexec/cutting-edge-worker.sh').write_text('#!/bin/sh\n')
        current = root / 'current'
        current.symlink_to(rel.name)
        tools = home / 'tools'
        tools.mkdir()
        (tools / 'owo').write_text('#!/bin/sh\necho fresh-owo\n')
        (tools / 'owo-updater').write_text('#!/bin/sh\necho fresh-upd\n')
        (tools / 'codesign').write_text('#!/bin/sh\nexit 0\n')
        (tools / 'launchctl').write_text('#!/bin/sh\nexit 0\n')
        for f in ('owo', 'owo-updater', 'codesign', 'launchctl'):
            (tools / f).chmod(0o700)
        for name in ('dirname', 'python3'):
            (tools / name).symlink_to(shutil.which(name))
        env = {'HOME': str(home), 'PATH': str(tools)}
        subprocess.run(['/bin/bash', str(installer), '--from', str(tools)], env=env, check=True)
        new_rel = current.resolve()
        self.assertIn('fresh-owo', (new_rel / 'bin/owo').read_text())
        self.assertIn('fresh-upd', (new_rel / 'libexec/owo-updater').read_text())
        self.assertNotIn('# old', (new_rel / 'libexec/cutting_edge.py').read_text())
        self.assertFalse((new_rel / 'owo').exists())
        self.assertFalse((new_rel / 'libexec/owo').exists())
        self.assertTrue((new_rel / 'release.json').is_file())
        self.assertTrue((home / '.owo/global/updater-env.json').is_file())

    @unittest.skipUnless(os.environ.get('OWO_TEST_BIN_DIR'), 'optional isolated local hub smoke')
    def test_real_hub_restart_preserves_pty_host(self):
        binaries = Path(os.environ['OWO_TEST_BIN_DIR'])
        for exe in ['owod', 'owo', 'owo-ptyd', 'owo-stats', 'owo-authd']:
            shutil.copy2(binaries / exe, self.old / exe)
        shutil.copytree(self.old, self.new)
        sock = self.home / 'global/run/owod.sock'
        original_start = edge.start

        def spawn(exe, args):
            child = original_start(exe, args)
            threading.Thread(target=child.wait, daemon=True).start()

            def cleanup():
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=10)
            self.addCleanup(cleanup)
            return child

        with patch.dict(os.environ, HOME=str(self.home), OWO_HOME=str(self.home),
                        OWO_CTL_SOCK=str(sock)), patch.object(edge, 'start', spawn):
            hub = spawn(self.old / 'owod', ['serve'])
            edge.ready(self.old, set())
            self.assertTrue(sock.is_socket())
            self.assertEqual(sock.stat().st_uid, os.getuid())
            pty = spawn(self.old / 'owo-ptyd', ['serve'])
            stats = spawn(self.old / 'owo-stats', [])
            auth = spawn(self.old / 'owo-authd', ['--serve'])
            required = {'ptyd', 'stats', 'auth'}
            edge.ready(self.old, required)
            edge.restart('core', self.old, self.new)
            edge.ready(self.new, required)
            self.assertIsNone(pty.poll())
            self.assertTrue(all(c.poll() is not None for c in [hub, stats, auth]))
            self.assertEqual(self.current.resolve(), self.new)

    def test_running_tracks_nested_ptyd_helper_bundle_without_open_app_launch(self):
        apps_dir = self.home / 'Applications'
        ptyd_exe = apps_dir / 'OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd'
        ptyd_exe.parent.mkdir(parents=True)
        (ptyd_exe.parent.parent / 'Info.plist').write_text('<plist/>', encoding='utf-8')
        ptyd_exe.write_text('#!/bin/sh\n', encoding='utf-8')

        def fake_query(*args):
            if args[:4] == ('ps', '-ww', '-U', str(os.getuid())):
                return f'777 {ptyd_exe}\n'
            if args == ('ps', '-ww', '-p', '777', '-o', 'args='):
                return f'{ptyd_exe} serve\n'
            raise AssertionError(f'unexpected query {args}')

        with patch.object(edge, 'query', side_effect=fake_query):
            found = edge.running(self.root, {'owo-ptyd': 'ptyd'}, app_dirs=[apps_dir])
        self.assertIn('owo-ptyd', found)
        self.assertEqual(found['owo-ptyd'][0], 777)
        self.assertEqual(found['owo-ptyd'][1], ptyd_exe)
        self.assertEqual(found['owo-ptyd'][3], ['serve'])
        self.assertIsNone(edge.app_bundle(ptyd_exe))

    def test_frame_product_registration_and_subdir(self):
        self.assertEqual(edge.PRODUCTS['frame'], 'owo-frame')
        self.assertEqual(edge.APPS['frame'], 'OwO Frame.app')
        self.assertEqual(edge.BINARY_APPS['owo-frame'], 'OwO Frame.app')
        self.assertIn('owo-frame', edge.GUI_BINARIES)
        self.assertEqual(edge.PRODUCT_SUBDIRS['frame'], 'swift/owo-frame')
        self.assertEqual(edge.remote(), 'https://github.com/OwO-Workshop/owo-core.git')
        self.assertEqual(edge.LAUNCHD_LABELS['owo-frame'], 'dev.owo.frame')

    def test_stage_frame_builds_swift_passes_bundle_version_and_verifies_without_resigning(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            pkg = source / 'swift/owo-frame'
            (pkg / '.build/release').mkdir(parents=True)
            (pkg / '.build/release/owo-frame').write_text('bin-frame')
            (pkg / 'scripts').mkdir()
            (pkg / 'scripts/bundle-app.sh').write_text('#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n')

            dest = self.root / 'staged-frame'
            dest.mkdir()
            (dest / 'owo-frame').write_text('stale-root')
            (dest / 'libexec').mkdir()
            (dest / 'libexec/owo-frame').write_text('stale-libexec')

            commands = []
            cwds = []

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                cwds.append(kwargs.get('cwd'))
                return MagicMock(returncode=0)

            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                edge.stage('frame', source, dest)

            self.assertEqual(commands[0], ('swift', 'build', '-c', 'release', '--product', 'owo-frame'))
            self.assertEqual(cwds[0], pkg)
            bundle_cmds = [c for c in commands if len(c) > 1 and c[1] == 'scripts/bundle-app.sh']
            self.assertEqual(len(bundle_cmds), 1)
            self.assertEqual(bundle_cmds[0][:3], ('bash', 'scripts/bundle-app.sh', '--bundle-version'))
            self.assertTrue(bundle_cmds[0][3].startswith('2.0.0.'))
            self.assertEqual(bundle_cmds[0][4], str(pkg / '.build/release/owo-frame'))
            self.assertEqual(bundle_cmds[0][5], str(dest / edge.STAGED_APPS_DIRNAME))
            self.assertFalse(any(c[:2] == ('codesign', '--force') for c in commands))
            verify_cmds = [c for c in commands if c[:6] == ('codesign', '--verify', '--deep', '--strict', '-v', '--')]
            self.assertEqual(len(verify_cmds), 1)
            self.assertTrue(verify_cmds[0][-1].endswith(f'{edge.STAGED_APPS_DIRNAME}/OwO Frame.app'))
            self.assertFalse((dest / 'owo-frame').exists())
            self.assertFalse((dest / 'libexec/owo-frame').exists())

    def test_stage_swift_bundle_version_gating_for_macros_and_speak(self):
        # Macros receives --bundle-version when declared, and fails closed on symlinked bundle-app.sh.
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'monorepo-src'
            pkg = source / 'swift/owo-macros'
            (pkg / '.build/release').mkdir(parents=True)
            (pkg / '.build/release/owo-macrosd').write_text('bin')
            (pkg / 'scripts').mkdir()
            (pkg / 'scripts/bundle-app.sh').write_text('#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n')
            dest = self.root / 'staged-macros-bv'
            dest.mkdir()
            commands = []
            with patch.object(edge.subprocess, 'run', side_effect=lambda args, **kw: commands.append(tuple(str(a) for a in args)) or MagicMock(returncode=0)):
                edge.stage('macros', source, dest)
            bundle_cmd = [c for c in commands if len(c) > 1 and c[1] == 'scripts/bundle-app.sh'][0]
            self.assertEqual(bundle_cmd[:3], ('bash', 'scripts/bundle-app.sh', '--bundle-version'))

            real_script = Path(tmp) / 'outside-bundle.sh'
            real_script.write_text('#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n')
            (pkg / 'scripts/bundle-app.sh').unlink()
            (pkg / 'scripts/bundle-app.sh').symlink_to(real_script)
            commands.clear()
            with patch.object(edge.subprocess, 'run', side_effect=lambda args, **kw: commands.append(tuple(str(a) for a in args)) or MagicMock(returncode=0)):
                edge.stage('macros', source, dest)
            bundle_cmd = [c for c in commands if len(c) > 1 and c[1] == 'scripts/bundle-app.sh'][0]
            self.assertNotIn('--bundle-version', bundle_cmd)

        # Speak omits --bundle-version when only mentioned in comments or absent, and passes it when a case branch declares it.
        cases = [
            ('absent', '#!/usr/bin/env bash\ncase "$1" in\n  --version) ;;\nesac\n', False),
            ('comment_only', '#!/usr/bin/env bash\n# TODO: add --bundle-version\ncase "$1" in\n  --version) ;;\nesac\n', False),
            ('case_branch', '#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n', True),
        ]
        for label, script_body, supports_bv in cases:
            with self.subTest(speak_case=label), tempfile.TemporaryDirectory(dir=self.root) as tmp:
                source = Path(tmp) / 'monorepo-speak-src'
                pkg = source / 'swift/owo-speak'
                (pkg / '.build/release').mkdir(parents=True)
                (pkg / '.build/release/owo-speak').write_text('bin')
                (pkg / '.build/release/owo-core-xpc').write_text('xpc')
                (pkg / 'scripts').mkdir()
                (pkg / 'scripts/bundle-app.sh').write_text(script_body)
                dest = self.root / f'staged-speak-{label}'
                dest.mkdir()
                commands = []
                with patch.object(edge.subprocess, 'run', side_effect=lambda args, **kw: commands.append(tuple(str(a) for a in args)) or MagicMock(returncode=0)):
                    edge.stage('speak', source, dest)
                bundle_cmd = [c for c in commands if len(c) > 1 and c[1] == 'scripts/bundle-app.sh'][0]
                if supports_bv:
                    self.assertEqual(bundle_cmd[:3], ('bash', 'scripts/bundle-app.sh', '--bundle-version'))
                    self.assertEqual(bundle_cmd[4], str(pkg / '.build/release/owo-speak'))
                    self.assertEqual(bundle_cmd[5], str(pkg / '.build/release/owo-core-xpc'))
                else:
                    self.assertNotIn('--bundle-version', bundle_cmd)
                    self.assertEqual(bundle_cmd[2], str(pkg / '.build/release/owo-speak'))
                    self.assertEqual(bundle_cmd[3], str(pkg / '.build/release/owo-core-xpc'))

    def test_stage_all_products_shares_one_cargo_target_and_one_bundle_version(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'monorepo'
            release_bins = source / 'target/release'
            release_bins.mkdir(parents=True)
            for name in ('owo', 'owod', 'owo-updater', 'owo-mux', 'owo-ptyd', 'owo-buddy-app',
                         'owo-authd', 'owo-printd', 'owo-osrsd'):
                p = release_bins / name
                p.write_text(f'bin-{name}')
                p.chmod(0o755)
            scripts_dir = source / 'scripts'
            scripts_dir.mkdir()
            for helper in ('cutting-edge-worker.sh', 'cutting_edge.py', 'codesign-owo.sh'):
                h = scripts_dir / helper
                h.write_text('#!/bin/sh\n')
                h.chmod(0o755)
            cdir = source / 'crates/owo-mux'
            cdir.mkdir(parents=True)
            (cdir / 'owo-component.json').write_text(json.dumps({'schema_version': 2, 'service_id': 'mux', 'version': '2.0.0'}))
            jar = source / 'apps/owo-osrs/runelite-plugin/build/libs/owo-osrs-bridge.jar'
            jar.parent.mkdir(parents=True)
            jar.write_bytes(b'PK\x03\x04jar')
            for subdir, bins in (
                ('swift/owo-speak', ('owo-speak', 'owo-core-xpc')),
                ('swift/owo-macros', ('owo-macrosd',)),
                ('swift/owo-frame', ('owo-frame',)),
            ):
                pkg = source / subdir
                (pkg / '.build/release').mkdir(parents=True)
                for b in bins:
                    (pkg / '.build/release' / b).write_text('bin')
                (pkg / 'scripts').mkdir()
                (pkg / 'scripts/bundle-app.sh').write_text('#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n')

            dest = self.root / 'staged-all'
            dest.mkdir()
            commands = []
            cargo_targets = set()

            def fake_run(args, **kwargs):
                commands.append(tuple(str(a) for a in args))
                cargo_targets.add(kwargs['env']['CARGO_TARGET_DIR'])
                return MagicMock(returncode=0)

            all_prods = ['core', 'speak', 'macros', 'print', 'osrs', 'frame']
            with patch.object(edge.subprocess, 'run', side_effect=fake_run):
                staged = edge.stage(all_prods, source, dest)

            self.assertEqual(staged, all_prods)
            self.assertEqual(cargo_targets, {str(source / 'target')})
            # Exactly ONE cargo build invocation builds core + print + osrs together.
            cargo_cmds = [c for c in commands if c[0] == 'cargo']
            self.assertEqual(cargo_cmds, [('cargo', 'build', '--workspace', '--locked', '--release', '--bins')])
            # Every packaged app uses the exact same single bundle_version.
            bundle_versions = set()
            for cmd in commands:
                if '--bundle-version' in cmd:
                    bundle_versions.add(cmd[cmd.index('--bundle-version') + 1])
            self.assertEqual(len(bundle_versions), 1)
            self.assertTrue(next(iter(bundle_versions)).startswith('2.0.0.'))
            # GUI binaries from workspace cargo build stay out of libexec/ and root.
            self.assertFalse((dest / 'libexec/owo-printd').exists())
            self.assertFalse((dest / 'libexec/owo-osrsd').exists())

    def test_atomic_restart_aborts_before_any_mutation_when_any_service_is_busy(self):
        staged = self.new / edge.STAGED_APPS_DIRNAME
        for app_name in ('OwO Mux.app', 'OwO Speak.app', 'OwO Macros.app', 'OwO Print.app', 'OwO OSRS.app', 'OwO Frame.app'):
            (staged / app_name).mkdir(parents=True)
        owod_exe = self.old / 'bin/owod'
        active = {
            'owod': (100, owod_exe, 'bin/owod', ['serve']),
            'owo-speak': (101, self.old / 'owo-speak', 'owo-speak', []),
            'owo-macrosd': (102, self.old / 'owo-macrosd', 'owo-macrosd', []),
            'owo-printd': (103, self.old / 'owo-printd', 'owo-printd', []),
            'owo-osrsd': (104, self.old / 'owo-osrsd', 'owo-osrsd', []),
            'owo-frame': (105, self.old / 'owo-frame', 'owo-frame', []),
        }
        all_prods = ['core', 'speak', 'macros', 'print', 'osrs', 'frame']
        busy_cases = [
            ('speak', {'speak': {'state': 'recording'}}, 'Speak is busy'),
            ('macros', {'macros': {'capturing': True}}, 'Macros is capturing'),
            ('print', {'print': {'printers': [{'id': 'h2c', 'state': 'running'}]}}, 'Print is busy'),
            ('osrs', {'osrs': {'running': True, 'state': 'running'}}, 'OSRS is busy'),
        ]
        for label, overrides, expected_err in busy_cases:
            with self.subTest(busy=label):
                def fake_control(release, *args):
                    if args == ('--discover',):
                        return {'services': [
                            {'service_id': 'speak'}, {'service_id': 'macros'},
                            {'service_id': 'print'}, {'service_id': 'osrs'},
                            {'service_id': 'frame'}, {'service_id': 'ptyd'},
                        ]}
                    if args == ('speak', 'status'):
                        return overrides.get('speak', {'state': 'idle'})
                    if args == ('macros', 'status'):
                        return overrides.get('macros', {'capturing': False})
                    if args == ('print', 'list_printers'):
                        return overrides.get('print', {'printers': [{'id': 'h2c', 'state': 'idle'}]})
                    if args == ('osrs', 'status'):
                        return overrides.get('osrs', {'running': False, 'state': 'stopped'})
                    if args == ('ptyd', 'session_list'):
                        return {'sessions': [{'live': True}]}
                    return {}

                with patch.object(edge, 'running', return_value=dict(active)), \
                        patch.object(edge, 'control', side_effect=fake_control), \
                        patch.object(edge, 'stop') as stop_mock, \
                        patch.object(edge, 'swap_staged_apps') as swap_mock:
                    with self.assertRaisesRegex(RuntimeError, expected_err):
                        edge.restart(all_prods, self.old, self.new)
                stop_mock.assert_not_called()
                swap_mock.assert_not_called()
                self.assertEqual(self.current.resolve(), self.old)

    def test_stage_skips_speak_on_system_extension_without_failing_other_products(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'monorepo'
            pkg = source / 'swift/owo-frame'
            (pkg / '.build/release').mkdir(parents=True)
            (pkg / '.build/release/owo-frame').write_text('bin-frame')
            (pkg / 'scripts').mkdir()
            (pkg / 'scripts/bundle-app.sh').write_text('#!/usr/bin/env bash\ncase "$1" in\n  --bundle-version) ;;\nesac\n')

            apps_dir = self.root / 'Applications'
            sys_ext = apps_dir / 'OwO Speak.app/Contents/Library/SystemExtensions/dev.owo.cam.systemextension'
            sys_ext.mkdir(parents=True)
            dest = self.root / 'staged-sysext'
            dest.mkdir()

            commands = []
            buf = io.StringIO()
            with patch.dict(os.environ, {'OWO_APP_BUNDLE_DIRS': str(apps_dir)}), \
                    patch.object(edge.subprocess, 'run', side_effect=lambda args, **kw: commands.append(tuple(str(a) for a in args)) or MagicMock(returncode=0)), \
                    redirect_stdout(buf):
                staged = edge.stage(['speak', 'frame'], source, dest)

            self.assertEqual(staged, ['frame'])
            self.assertIn('speak skipped', buf.getvalue())
            self.assertTrue(sys_ext.exists())
            self.assertFalse(any('owo-speak' in c for c in commands))
            self.assertTrue(any('owo-frame' in c for c in commands))

    def test_atomic_multi_product_restart_waits_only_for_preserved_online_then_all_required(self):
        owod_exe = self.old / 'bin/owod'
        auth_exe = self.old / 'libexec/owo-authd'
        speak_exe = self.old / 'OwO Speak.app/Contents/MacOS/owo-speak'
        osrs_exe = self.old / 'OwO OSRS.app/Contents/MacOS/owo-osrsd'
        frame_exe = self.old / 'OwO Frame.app/Contents/MacOS/owo-frame'
        active = {
            'owod': (100, owod_exe, 'bin/owod', ['serve']),
            'owo-authd': (101, auth_exe, 'libexec/owo-authd', []),
            'owo-speak': (102, speak_exe, 'OwO Speak.app/Contents/MacOS/owo-speak', []),
            'owo-osrsd': (103, osrs_exe, 'OwO OSRS.app/Contents/MacOS/owo-osrsd', []),
            'owo-frame': (104, frame_exe, 'OwO Frame.app/Contents/MacOS/owo-frame', []),
        }
        ready_calls = []
        stopped = []
        started = []

        def fake_control(release, *args):
            if args == ('--discover',):
                return {'services': [
                    {'service_id': 'auth'}, {'service_id': 'speak'},
                    {'service_id': 'osrs'}, {'service_id': 'frame'},
                    {'service_id': 'ptyd'},
                ]}
            if args == ('speak', 'status'):
                return {'state': 'idle'}
            if args == ('osrs', 'status'):
                return {'running': False, 'state': 'stopped'}
            if args == ('ptyd', 'session_list'):
                return {'sessions': [{'live': True}]}
            return {}

        def fake_start(exe, flags):
            started.append(Path(exe).name)
            m = MagicMock()
            m.poll.return_value = None
            return m

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', side_effect=fake_control), \
                patch.object(edge, 'probe_hub_identity', return_value=(100, 1)), \
                patch.object(edge, 'stop', side_effect=lambda pid, exe: stopped.append(Path(exe).name)), \
                patch.object(edge, 'start', side_effect=fake_start), \
                patch.object(edge, 'ready', side_effect=lambda rel, req, **kw: ready_calls.append((set(req), kw.get('previous_hub_identity')))):
            edge.restart(['core', 'speak', 'osrs', 'frame'], self.old, self.new)

        self.assertEqual(self.current.resolve(), self.new)
        self.assertEqual(stopped[-1], 'owod')
        self.assertEqual(started[0], 'owod')
        # First ready waits ONLY for preserved ptyd (not stopped speak/osrs/frame) + hub identity.
        self.assertEqual(ready_calls[0], ({'ptyd'}, (100, 1)))
        # Final ready waits for all restarted + preserved services.
        self.assertEqual(ready_calls[-1], ({'auth', 'speak', 'osrs', 'frame', 'ptyd'}, None))

    def test_restore_archived_apps_continues_on_error_and_update_retains_candidate(self):
        archive_a = self.new / edge.APPS_ARCHIVE_DIRNAME / 'OwO Buddy.archive'
        archive_b = self.new / edge.APPS_ARCHIVE_DIRNAME / 'OwO Mux.archive'
        archive_a.mkdir(parents=True)
        archive_b.mkdir(parents=True)
        swapped = {
            'OwO Buddy.app': {
                'bundle_name': 'OwO Buddy.app',
                'canonical_path': str(self.home / 'Applications/OwO Buddy.app'),
                'archive_path': str(archive_a),
                'swapped_existing': True,
            },
            'OwO Mux.app': {
                'bundle_name': 'OwO Mux.app',
                'canonical_path': str(self.home / 'Applications/OwO Mux.app'),
                'archive_path': str(archive_b),
                'swapped_existing': True,
            },
        }
        restored = []

        def fake_query(*args, **kwargs):
            name = args[args.index('--name') + 1]
            restored.append(name)
            if name == 'OwO Mux.app':
                raise RuntimeError('injected restore failure')
            return '{}'

        with patch.object(edge, 'query', side_effect=fake_query):
            with self.assertRaisesRegex(RuntimeError, 'injected restore failure'):
                edge.restore_archived_apps(self.new, swapped)
        # Even though the first reversed restore (OwO Mux.app) failed, OwO Buddy.app was still restored.
        self.assertEqual(restored, ['OwO Mux.app', 'OwO Buddy.app'])

        # Rollback with a timed-out child still restores apps and retains candidate on incomplete restore.
        (self.old / 'bin').mkdir(parents=True, exist_ok=True)
        (self.old / 'bin/owod').write_text('#!/bin/sh\n')
        (self.old / 'bin/owo').write_text('#!/bin/sh\n')
        created = []

        def fake_stage(products, source, destination):
            created.append(destination)
            (destination / edge.STAGED_APPS_DIRNAME / 'OwO Mux.app').mkdir(parents=True)
            return list(products)

        wedged = MagicMock()
        wedged.poll.return_value = None
        wedged.wait.side_effect = subprocess.TimeoutExpired(cmd=['owod'], timeout=10)
        relaunch_order = []

        def fake_start(exe, flags):
            relaunch_order.append(Path(exe).name)
            return wedged if len(relaunch_order) == 1 else MagicMock(poll=MagicMock(return_value=None))

        active = {
            'owod': (100, self.old / 'bin/owod', 'bin/owod', ['serve']),
            'owo-mux': (101, self.old / 'OwO Mux.app/Contents/MacOS/owo-mux', 'OwO Mux.app/Contents/MacOS/owo-mux', []),
            'owo-ptyd': (102, self.old / 'libexec/owo-ptyd', 'libexec/owo-ptyd', ['serve']),
        }

        def fake_control(release, *args):
            if args == ('--discover',):
                return {'services': [{'service_id': 'ptyd'}, {'service_id': 'mux'}]}
            if args == ('ptyd', 'session_list'):
                return {'sessions': []}
            return {}

        def fake_running(root, services, app_dirs=None):
            return {k: v for k, v in active.items() if k in services}

        with patch.object(edge, 'head', return_value='d' * 40), \
                patch.object(edge, 'fetch'), \
                patch.object(edge, 'stage', side_effect=fake_stage), \
                patch.object(edge, 'running', side_effect=fake_running), \
                patch.object(edge, 'control', side_effect=fake_control), \
                patch.object(edge, 'probe_hub_identity', return_value=None), \
                patch.object(edge, 'stop'), \
                patch.object(edge, 'swap_staged_apps', return_value=swapped), \
                patch.object(edge, 'restore_archived_apps', side_effect=RuntimeError('restore failed')), \
                patch.object(edge, 'start', side_effect=fake_start), \
                patch.object(edge, 'ready', side_effect=[RuntimeError('boot failed'), None]):
            self.assertFalse(edge.update(self.root))

        # Candidate is retained because archived app restore failed; rollback launched non-GUI owo-ptyd before GUI owo-mux.
        self.assertEqual(len(created), 1)
        self.assertTrue(created[0].exists())
        rollback_starts = relaunch_order[1:]
        self.assertLess(rollback_starts.index('owo-ptyd'), rollback_starts.index('owo-mux'))

    def test_failed_pack_sync_keeps_prior_commits_so_next_update_retries(self):
        sha = 'e' * 40
        (self.old / 'bin').mkdir(parents=True, exist_ok=True)
        (self.old / 'bin/owod').write_text('#!/bin/sh\n')
        (self.old / 'bin/owo').write_text('#!/bin/sh\n')
        edge.write_release_metadata(self.old, {
            'schema_version': 1,
            'release_id': self.old.name,
            'created_unix_ms': 1_700_000_000_000,
            'source': 'cutting-edge',
            'previous_release_id': None,
            'commits': {'core': '1' * 40},
            'apps': {},
        })

        def fake_stage(products, source, destination):
            return list(products)

        def fake_restart(products, old, new):
            edge.switch(self.current, new)

        with patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'fetch'), \
                patch.object(edge, 'stage', side_effect=fake_stage), \
                patch.object(edge, 'restart', side_effect=fake_restart), \
                patch.object(edge, 'sync_live_packs', side_effect=RuntimeError('disk full')):
            self.assertFalse(edge.update(self.root))

        # Current switched to candidate, but release.json still holds prior commit so retry isn't suppressed.
        activated = self.current.resolve()
        self.assertNotEqual(activated, self.old)
        self.assertEqual(edge.read_release_metadata(activated)['commits'], {'core': '1' * 40})
        self.assertFalse((activated / '.cutting-edge-core').exists())

        # Next update retries and commits the verified revision cleanly.
        with patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'fetch'), \
                patch.object(edge, 'stage', side_effect=fake_stage), \
                patch.object(edge, 'restart', side_effect=fake_restart), \
                patch.object(edge, 'sync_live_packs'):
            self.assertTrue(edge.update(self.root))
        final_rel = self.current.resolve()
        self.assertEqual(edge.read_release_metadata(final_rel)['commits'], {'core': sha})
        self.assertEqual((final_rel / '.cutting-edge-core').read_text().strip(), sha)

    def test_running_tracks_frame_app_bundle_and_restart_kickstarts_launchd(self):
        apps_dir = self.home / 'Applications'
        _, frame_exe = self._make_app_bundle(apps_dir, 'OwO Frame.app', 'owo-frame')
        uid = os.getuid()

        def fake_ps(*args, **kwargs):
            if '-o' in args and 'pid=,comm=' in args:
                return f'510 {frame_exe}\n'
            if '-p' in args and '510' in args:
                return f'{frame_exe} --socket {self.home}/global/run/owod.sock'
            raise AssertionError(f'unexpected query: {args}')

        with patch.dict(os.environ, {'OWO_HOME': str(self.home), 'OWO_CTL_SOCK': ''}), \
                patch.object(edge, 'query', side_effect=fake_ps):
            found = edge.running(self.root, {'owo-frame': 'frame'}, app_dirs=(apps_dir,))
        self.assertEqual(found['owo-frame'][0], 510)
        self.assertEqual(found['owo-frame'][2], str(frame_exe))

        def fake_launchctl_print(cmd, **kwargs):
            if cmd[2].endswith('/dev.owo.frame'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {frame_exe}\n\tpid = 510\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=found), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'query') as query_mock, \
                patch.object(edge, 'stop') as stop_mock, \
                patch.object(edge, 'start') as start_mock, \
                patch.object(edge, 'ready') as ready_mock:
            edge.restart('frame', self.old, self.new)

        self.assertEqual(self.current.resolve(), self.new)
        stop_mock.assert_not_called()
        start_mock.assert_not_called()
        query_mock.assert_called_once_with('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.frame')
        ready_mock.assert_called_once_with(self.new, {'frame'})

        # Mismatched launchd PID on bundle-hosted owo-frame must fail closed.
        edge.switch(self.current, self.old)

        def fake_launchctl_mismatch(cmd, **kwargs):
            if cmd[2].endswith('/dev.owo.frame'):
                return MagicMock(returncode=0, stdout=f'\tprogram = {frame_exe}\n\tpid = 999\n')
            return MagicMock(returncode=113, stdout='')

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_LAUNCH': ''}), \
                patch.object(edge, 'running', return_value=found), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_mismatch), \
                patch.object(edge, 'stop') as stop_mock:
            with self.assertRaisesRegex(RuntimeError, 'different launchd owo-frame'):
                edge.restart('frame', self.old, self.new)
            stop_mock.assert_not_called()
            self.assertEqual(self.current.resolve(), self.old)

        # Core restart preserves online `frame` service readiness, and prune recognizes legacy edge-frame dirs.
        owod_exe = self.old / 'bin/owod'
        ready_sets = []
        with patch.dict(os.environ, {'OWO_LAUNCHCTL': 'forbid'}), \
                patch.object(edge, 'running', return_value={'owod': (100, owod_exe, 'bin/owod', ['serve'])}), \
                patch.object(edge, 'control', return_value={'services': [{'service_id': 'frame'}]}), \
                patch.object(edge, 'probe_hub_identity', return_value=None), \
                patch.object(edge, 'stop'), \
                patch.object(edge, 'start') as start_mock, \
                patch.object(edge, 'ready', side_effect=lambda rel, req, **kw: ready_sets.append(set(req))):
            start_mock.return_value.poll.return_value = None
            edge.restart('core', self.old, self.new)
        self.assertEqual(ready_sets, [{'frame'}, {'frame'}])

        self.new.mkdir(exist_ok=True)
        legacy_frames = []
        for i in range(4):
            d = self.root / f'edge-frame-bbbbbbbbbbbb-{i:08d}'
            d.mkdir()
            (d / '.cutting-edge-frame').write_text('b' * 40)
            os.utime(d, (2000 + i, 2000 + i))
            legacy_frames.append(d)
        with patch.object(edge, 'query', return_value=''):
            edge.prune(self.root)
        self.assertEqual([d.exists() for d in legacy_frames], [False, True, True, True])

    def test_prune_retains_release_hosting_live_archived_ptyd_and_symlink_libexec(self):
        releases = []
        for i in range(5):
            rel_id = edge.next_chronological_release_id(self.root, f'{i + 10:012x}')
            d = self.root / rel_id
            d.mkdir()
            edge.write_release_metadata(d, {
                'schema_version': 1,
                'release_id': rel_id,
                'created_unix_ms': 1_700_000_000_000 + i * 1000,
                'source': 'cutting-edge',
                'previous_release_id': None,
                'commits': {'core': f'{i + 10:040x}'},
                'apps': {},
            })
            os.utime(d, (3000 + i, 3000 + i))
            releases.append(d)

        # releases[0] holds an archived OwO Mux.archive whose owo-ptyd is still live (ps comm still shows /Applications/...).
        # releases[1] holds a live owo-authd originally launched via releases/current/libexec/owo-authd.
        archived_ptyd = (
            releases[0]
            / 'apps-archive/OwO Mux.archive/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd'
        )
        stale_authd = releases[1] / 'libexec/owo-authd'
        fake_ps = (
            '401 /Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd\n'
            f'402 {self.root}/current/libexec/owo-authd\n'
        )
        pid_map = {
            401: (str(archived_ptyd), False),
            402: (str(stale_authd), False),
        }

        with patch.object(edge, 'query', return_value=fake_ps), \
                patch.object(edge, '_proc_pidpath', side_effect=lambda pid: pid_map.get(pid, (None, False))):
            edge.prune(self.root)

        self.assertEqual([d.exists() for d in releases], [True, True, True, True, True])

        # Once owo-ptyd restarts out of apps-archive/, releases[0] is pruned while releases[1] stays.
        pid_map[401] = ('/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd', False)
        with patch.object(edge, 'query', return_value=fake_ps), \
                patch.object(edge, '_proc_pidpath', side_effect=lambda pid: pid_map.get(pid, (None, False))):
            edge.prune(self.root)

        self.assertEqual([d.exists() for d in releases], [False, True, True, True, True])

    def test_update_completes_deferred_ptyd_restart_when_core_unchanged_and_zero_sessions(self):
        uid = os.getuid()
        sha = 'a' * 40
        (self.old / 'bin').mkdir(parents=True, exist_ok=True)
        (self.old / 'bin/owod').write_text('#!/bin/sh\n')
        (self.old / 'bin/owo').write_text('#!/bin/sh\n')
        edge.write_release_metadata(self.old, {
            'schema_version': 1,
            'release_id': self.old.name,
            'created_unix_ms': 1_700_000_000_000,
            'source': 'cutting-edge',
            'previous_release_id': None,
            'commits': {'core': sha},
            'apps': {},
        })

        archived_ptyd = (
            self.old
            / 'apps-archive/OwO Mux.archive/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd'
        )
        fake_ps = '555 /Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd\n'
        kickstarts = []

        def fake_query(*args, **kwargs):
            if args[:2] == ('ps', '-ww'):
                return fake_ps
            if args[:3] == ('launchctl', 'kickstart', '-k'):
                kickstarts.append(args)
                return ''
            raise AssertionError(f'unexpected query: {args}')

        def fake_launchctl_print(cmd, **kwargs):
            if cmd == ['launchctl', 'print', f'gui/{uid}/dev.owo.ptyd']:
                return MagicMock(returncode=0, stdout='\tpid = 555\n')
            return MagicMock(returncode=113, stdout='')

        # Case 1: Live PTY session exists -> MUST NOT kickstart dev.owo.ptyd.
        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_BUNDLE_DIRS': ''}), \
                patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, '_proc_pidpath', return_value=(str(archived_ptyd), False)), \
                patch.object(edge, 'control', return_value={'sessions': [{'live': True}]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'ready') as ready_mock:
            self.assertTrue(edge.update(self.root))
        self.assertEqual(kickstarts, [])
        ready_mock.assert_not_called()

        # Case 2: Zero live PTY sessions + archived owo-ptyd -> kickstarts dev.owo.ptyd even when core unchanged.
        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_BUNDLE_DIRS': ''}), \
                patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, '_proc_pidpath', return_value=(str(archived_ptyd), False)), \
                patch.object(edge, 'control', return_value={'sessions': [{'live': False}]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'ready') as ready_mock:
            self.assertTrue(edge.update(self.root))
        self.assertEqual(kickstarts, [('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.ptyd')])
        ready_mock.assert_called_once_with(self.old, {'ptyd'})

        # Case 3: Zero live PTY sessions + unlinked owo-ptyd -> also kickstarts dev.owo.ptyd.
        kickstarts.clear()
        apps_dir = self.home / 'Applications'
        ptyd_app_exe = apps_dir / 'OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd'
        ptyd_app_exe.parent.mkdir(parents=True, exist_ok=True)
        fake_ps = f'555 {ptyd_app_exe}\n'

        with patch.dict(os.environ, {'OWO_LAUNCHCTL': '', 'OWO_APP_BUNDLE_DIRS': str(apps_dir)}), \
                patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, '_proc_pidpath', return_value=(None, True)), \
                patch.object(edge, 'control', return_value={'sessions': []}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'ready') as ready_mock:
            self.assertTrue(edge.update(self.root))
        self.assertEqual(kickstarts, [('launchctl', 'kickstart', '-k', f'gui/{uid}/dev.owo.ptyd')])
        ready_mock.assert_called_once_with(self.old, {'ptyd'})

    def test_update_error_cleanup_retains_candidate_with_live_archived_ptyd_and_darwin_proc_pidpath(self):
        sha = 'c' * 40
        (self.old / 'bin').mkdir(parents=True, exist_ok=True)
        (self.old / 'bin/owod').write_text('#!/bin/sh\n')
        (self.old / 'bin/owo').write_text('#!/bin/sh\n')
        created = []

        def fake_stage(products, source, destination):
            created.append(destination)
            return list(products)

        def fake_restart(products, old, new):
            raise RuntimeError('injected activation failure')

        def fake_query(*args, **kwargs):
            if args[:2] == ('ps', '-ww'):
                return '601 /Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd\n'
            raise AssertionError(f'unexpected query: {args}')

        def fake_pidpath(pid):
            if pid == 601 and created:
                return (
                    str(created[0] / 'apps-archive/OwO Mux.archive/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd'),
                    False,
                )
            return (None, False)

        with patch.object(edge, 'head', return_value=sha), \
                patch.object(edge, 'fetch'), \
                patch.object(edge, 'stage', side_effect=fake_stage), \
                patch.object(edge, 'restart', side_effect=fake_restart), \
                patch.object(edge, 'query', side_effect=fake_query), \
                patch.object(edge, '_proc_pidpath', side_effect=fake_pidpath):
            self.assertFalse(edge.update(self.root))

        self.assertEqual(len(created), 1)
        self.assertTrue(created[0].exists(), 'candidate release hosting live archived owo-ptyd must not be rmtreed')

        if sys.platform == 'darwin':
            live_self, unlinked_self = edge._proc_pidpath(os.getpid())
            self.assertIsNotNone(live_self)
            self.assertFalse(unlinked_self)
            live_missing, unlinked_missing = edge._proc_pidpath(2_147_483_647)
            self.assertIsNone(live_missing)
            self.assertFalse(unlinked_missing)


if __name__ == '__main__':
    unittest.main()
