"""Deterministic Linux installer boundary checks without release network access."""
import hashlib
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

INSTALLER = Path(__file__).parents[1] / "scripts/install-release.sh"
BUNDLE = "soulsteads-agent-skillstore-rust-0.2.0-beta.1-linux-amd64"


class InstallerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.shims = self.root / "bin"
        self.shims.mkdir()
        self.prefix = self.root / "install"
        self.env = dict(os.environ, PATH=f"{self.shims}:/usr/bin:/bin", TMPDIR=tmp.name, FIXTURE=tmp.name)
        self.script(self.shims / "uname", '[[ "$1" == -s ]] && echo Linux || echo x86_64')
        self.script(self.shims / "getconf", 'printf "%s\\n" "${FIXTURE_GLIBC?}"; exit "${FIXTURE_GLIBC_STATUS:-0}"')
        self.script(self.shims / "curl", """
touch "$FIXTURE/fetched"
while [[ "$1" != https://* ]]; do shift; done
asset=${1##*/}
test "$2" = -o
cp "$FIXTURE/$asset" "$3"
""")
        self.archive('echo "skillstore-rust 0.2.0-beta.1"')

    @staticmethod
    def script(path, text):
        path.write_text("#!/bin/bash\nset -eu\n" + text + "\n")
        path.chmod(0o700)

    def archive(self, action):
        executable = self.root / BUNDLE / "bin" / "soulsteads-skillstore-rust"
        executable.parent.mkdir(parents=True, exist_ok=True)
        self.script(executable, action)
        archive = self.root / (BUNDLE + ".tar.gz")
        with tarfile.open(archive, "w:gz") as bundle:
            bundle.add(self.root / BUNDLE, arcname=BUNDLE)
        (self.root / "SHA256SUMS").write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")

    def install(self, glibc, status="0"):
        return subprocess.run(["/bin/bash", INSTALLER, "rust", self.prefix], check=False,
                              env=dict(self.env, FIXTURE_GLIBC=glibc, FIXTURE_GLIBC_STATUS=status),
                              capture_output=True)

    def test_old_unsupported_and_absent_glibc_stop_before_fetch(self):
        for glibc, status in (("glibc 2.35", "0"), ("musl 1.2.5", "0"), ("glibc 2.39", "1"), ("", "127")):
            with self.subTest(glibc=glibc, status=status):
                self.assertEqual(self.install(glibc, status).returncode, 2)
                self.assertFalse((self.root / "fetched").exists())
                self.assertFalse(self.prefix.exists())

    def test_bad_smoke_leaves_prefix_available_for_retry(self):
        self.archive("exit 1")
        self.assertNotEqual(self.install("glibc 2.39").returncode, 0)
        self.assertFalse(self.prefix.exists())
        self.archive('echo "skillstore-rust 0.2.0-beta.1"')
        self.assertEqual(self.install("glibc 2.39").returncode, 0)
        self.assertTrue((self.prefix / "bin" / "soulsteads-skillstore-rust").is_file())

    def test_failed_copy_removes_new_prefix_and_retry_preserves_existing(self):
        self.script(self.shims / "cp", 'if [[ "$1" == -R ]]; then touch "$3/partial"; exit 1; fi; exec /usr/bin/cp "$@"')
        self.assertNotEqual(self.install("glibc 2.39").returncode, 0)
        self.assertFalse(self.prefix.exists())
        (self.shims / "cp").unlink()
        self.assertEqual(self.install("glibc 2.39").returncode, 0)
        existing = self.prefix / "user-data"
        existing.write_text("untouched")
        self.assertNotEqual(self.install("glibc 2.39").returncode, 0)
        self.assertEqual(existing.read_text(), "untouched")


if __name__ == "__main__":
    unittest.main()
