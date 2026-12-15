"""Offline development installs only. No test invokes the user's services."""
import json
import os
import shutil
import threading
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, call, patch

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
                ('remote', lambda product: self.root / '.git'),
                ('stage', self.build), ('restart', self.restart)):
            mock = patch.object(edge, name, value)
            mock.start()
            self.addCleanup(mock.stop)

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.root, *args], text=True).strip()

    def commit(self):
        self.git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                 '-c', 'commit.gpgsign=false', 'commit', '-qm', 'fixture', '--allow-empty')
        self.sha = self.git('rev-parse', 'HEAD')

    def build(self, product, source, destination):
        self.builds.append(product)
        self.assertEqual(self.git('-C', source, 'rev-parse', 'HEAD'), self.sha)
        if product == self.fail:
            raise RuntimeError('injected build failure')
        (destination / ('owo' if product == 'core' else 'owo-macrosd')).write_text(self.sha)

    def restart(self, product, old, new):
        self.assertEqual(self.current.resolve(), old)
        self.restarts.append(product)
        if self.fail == 'restart' and product == 'macros':
            raise RuntimeError('injected restart failure')
        edge.switch(self.current, new)

    def test_install_noop_change_and_retry(self):
        self.fail = 'macros'
        self.assertFalse(edge.update(self.root))
        self.assertEqual(self.builds, ['core', 'macros'])
        self.assertEqual(self.restarts, ['core'])
        self.assertEqual((self.old / 'owo').read_text(), 'original')
        self.assertEqual((self.current / 'owo-macrosd').read_text(), 'original')
        self.fail = None
        self.assertTrue(edge.update(self.root))
        self.assertTrue(edge.update(self.root))
        self.assertEqual(self.builds, ['core', 'macros', 'macros'])
        self.assertEqual(self.restarts, ['core', 'macros'])
        old_sha = self.sha
        self.commit()
        self.fail = 'restart'
        self.assertFalse(edge.update(self.root))
        self.assertEqual((self.current / 'owo').read_text(), self.sha)
        self.assertEqual((self.current / 'owo-macrosd').read_text(), old_sha)
        self.fail = None
        self.assertTrue(edge.update(self.root))
        self.assertEqual((self.current / 'owo-macrosd').read_text(), self.sha)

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
        self.assertEqual(edge.resolve_identity({}), 'Apple Development')

    def test_link_binary_creates_libexec_and_rejects_symlink(self):
        dest = self.root / 'stage-link'
        dest.mkdir()
        exe = dest / 'owo-mux'
        exe.write_text('bin')
        edge.link_binary(dest, 'owo-mux', exe)
        self.assertTrue((dest / 'libexec/owo-mux').samefile(exe))

        bad = self.root / 'stage-symlink'
        bad.mkdir()
        outside = self.root / 'outside'
        outside.mkdir()
        (bad / 'libexec').symlink_to(outside)
        bad_exe = bad / 'owo-mux'
        bad_exe.write_text('bin')
        with self.assertRaises(RuntimeError):
            edge.link_binary(bad, 'owo-mux', bad_exe)

    def test_stage_core_stages_runtime_packs_without_embedded_assets_and_refreshes_manifests(self):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            source = Path(tmp) / 'source'
            release_bins = source / 'target/release'
            release_bins.mkdir(parents=True)
            for name in ('owo', 'owod', 'owo-updater', 'owo-mux', 'owo-ptyd', 'owo-buddy-app'):
                p = release_bins / name
                p.write_text(f'bin-{name}')
                p.chmod(0o755)
            scripts_dir = source / 'scripts'
            scripts_dir.mkdir()
            for helper in ('cutting-edge-worker.sh', 'cutting_edge.py'):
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
            (dest / 'OwO Buddy.app/Contents').mkdir(parents=True)
            (dest / 'OwO Buddy.app/Contents/stale').write_text('old')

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
            self.assertTrue((dest / 'libexec/owo-buddy-app').samefile(dest / 'owo-buddy-app'))
            self.assertTrue((dest / 'libexec/owo-mux').samefile(dest / 'owo-mux'))
            self.assertFalse((dest / 'OwO Buddy.app/Contents/stale').exists())

            pkg_mux = [c for c in commands if len(c) > 1 and c[1] == 'scripts/package-mux-app.sh']
            pkg_buddy = [c for c in commands if len(c) > 1 and c[1] == 'scripts/package-buddy-app.sh']
            self.assertEqual(len(pkg_mux), 1)
            self.assertEqual(len(pkg_buddy), 1)
            signed_targets = [c[-1] for c in commands if c[:2] == ('codesign', '--force')]
            self.assertIn(str(dest / 'OwO Mux.app'), signed_targets)
            self.assertIn(str(dest / 'OwO Buddy.app'), signed_targets)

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

        with patch.object(edge, 'running', return_value=active), \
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

        with patch.object(edge, 'running', return_value=active), \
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

        with patch.object(edge, 'running', return_value=active), \
                patch.object(edge, 'control', return_value={'services': [{'service_id': 'auth'}]}), \
                patch.object(edge.subprocess, 'run', side_effect=fake_launchctl_print), \
                patch.object(edge, 'stop') as stop:
            with self.assertRaisesRegex(RuntimeError, 'different launchd owo-authd'):
                edge.restart('core', self.old, self.new)
            stop.assert_not_called()
            self.assertEqual(self.current.resolve(), self.old)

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


if __name__ == '__main__':
    unittest.main()
