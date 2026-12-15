"""Offline development installs only. No test invokes the user's services."""
import os
import shutil
import threading
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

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
