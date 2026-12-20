"""Exercise the release archive contract, including macOS AppleDouble metadata."""
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class ReleaseMembers(unittest.TestCase):
    def test_only_updater_members(self):
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp)
            for name in ('ember', 'README.md'):
                path = stage / name
                path.write_bytes(b'archive contract fixture')
                if sys.platform == 'darwin':
                    subprocess.run(['xattr', '-w', 'org.ember.fixture', 'test', path], check=True)
            archive = stage / 'fixture.tar.gz'
            env = os.environ.copy()
            env.pop('COPYFILE_DISABLE', None)
            subprocess.run(['bash', ROOT / 'scripts/release/archive.sh', archive, stage],
                           env=env, check=True)
            with tarfile.open(archive) as tar:
                self.assertEqual(tar.getnames(), ['ember', 'README.md'])
                self.assertTrue(all(member.isfile() for member in tar))


if __name__ == '__main__':
    unittest.main()
