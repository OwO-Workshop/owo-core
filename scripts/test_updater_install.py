"""Exercise bootstrap and failed launchd installation without touching the desktop."""
import shutil
import plistlib
import subprocess
import tempfile
import unittest
from pathlib import Path


class Bootstrap(unittest.TestCase):
    def test_rollback_and_install(self):
        installer = Path(__file__).resolve().with_name('install-updater.sh')
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            root = home / '.owo/global/releases'
            release = root / 'prior'
            release.mkdir(parents=True)
            (release / 'owod').touch()
            (release / 'libexec').mkdir()
            current = root / 'current'
            current.symlink_to(release.name)
            tools = home / 'tools'
            tools.mkdir()
            for name in ('owo', 'owo-updater', 'codesign'):
                file = tools / name
                file.write_text('#!/bin/sh\nexit 0\n')
                file.chmod(0o700)
            launchctl = tools / 'launchctl'
            launchctl.write_text("""#!/bin/sh
case "$1" in
    print) test -f "$HOME/${2##*/}";;
    bootout) /bin/rm "$HOME/${2##*/}";;
    bootstrap)
        label=${3##*/}
        if [ -f "$HOME/fail" ] && [ "$label" = dev.owo.updater.check.plist ]; then exit 42; fi
        /usr/bin/touch "$HOME/${label%.plist}";;
    *) exit 93;;
esac
""")
            launchctl.chmod(0o700)
            # PATH deliberately excludes system directories and the real launchctl.
            for name in ('dirname','python3'):
                (tools / name).symlink_to(shutil.which(name))
            env = {'HOME': str(home), 'PATH': str(tools)}
            command = ['/bin/bash', installer, '--from', tools]
            failed = home / 'fail'
            failed.touch()
            result = subprocess.run(command, env=env, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b'Restoring previous jobs', result.stderr)
            self.assertEqual(current.resolve(), release.resolve())
            self.assertFalse((home / 'dev.owo.updater').exists())
            failed.unlink()
            subprocess.run(command, env=env, check=True)
            self.assertNotEqual(current.resolve(), release.resolve())
            self.assertTrue((current / 'owo').samefile(current / 'libexec/owo'))
            self.assertTrue((current / 'cutting_edge.py').is_file())
            self.assertFalse((release / 'owo').exists())
            plist = home / 'Library/LaunchAgents/dev.owo.updater.check.plist'
            self.assertEqual(plistlib.loads(plist.read_bytes())['StartCalendarInterval'], {'Minute': 0})


if __name__ == '__main__':
    unittest.main()
