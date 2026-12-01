"""Regression tests for the demo credential's rotation."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class RotationTests(unittest.TestCase):
    def test_failed_rotation_preserves_the_last_private_token(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            mock = root / "mock"
            mock.mkdir()
            (root / ".secrets").mkdir()
            rotate = mock / "rotate.sh"
            shutil.copy2(Path(__file__).with_name("rotate.sh"), rotate)
            subprocess.run([rotate], check=True, capture_output=True)
            token = root / ".secrets" / "acme-token"
            issued = token.read_bytes()
            self.assertRegex(issued, rb"^acme_live_[0-9a-f]{32}\n$")
            self.assertEqual(token.stat().st_mode & 0o777, 0o600)

            openssl = mock / "openssl"
            openssl.write_text("#!/bin/sh\nexit 1\n")
            openssl.chmod(0o700)
            env = {**os.environ, "PATH": str(mock) + os.pathsep + os.environ["PATH"]}
            result = subprocess.run([rotate], env=env, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(token.read_bytes(), issued)


if __name__ == "__main__":
    unittest.main()
