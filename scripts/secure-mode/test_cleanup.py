"""Test container ownership without starting Docker: python3 scripts/secure-mode/test_cleanup.py."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

RUN = Path(__file__).with_name("run.sh").resolve()


class CleanupTest(unittest.TestCase):
    def check_case(self, *, binary_exists, collision, status, removed):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            docker = root / "docker"
            docker.write_text(
                '#!/bin/sh\n'
                'case "$1 $2" in\n'
                '  "run -d") [ "$COLLISION" = 0 ] || { echo name taken >&2; exit 125; }; echo owned-id ;;\n'
                '  "rm -f") echo "$3" >> "$LOG" ;;\n'
                'esac\n'
            )
            python = root / "python3"
            python.write_text("#!/bin/sh\nexit 0\n")
            docker.chmod(0o700)
            python.chmod(0o700)
            log = root / "remove"
            env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", LOG=str(log),
                       TMPDIR=tmp, COLLISION=str(int(collision)),
                       PLUGIN_BIN=str(python if binary_exists else root / "missing-plugin"))
            result = subprocess.run(["bash", str(RUN)], env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, status, result.stderr)
            self.assertEqual(log.read_text().splitlines() if log.exists() else [], removed)
            self.assertFalse(any(p.is_dir() for p in root.iterdir()), "temporary certs leaked")

    def test_missing_binary(self):
        self.check_case(binary_exists=False, collision=False, status=2, removed=[])

    def test_name_collision(self):
        self.check_case(binary_exists=True, collision=True, status=1, removed=[])

    def test_success_cleans_up_using_id(self):
        self.check_case(binary_exists=True, collision=False, status=0, removed=["owned-id"])


if __name__ == "__main__":
    unittest.main()
