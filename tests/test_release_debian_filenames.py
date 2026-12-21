"""Verify release Debian filenames and the version used for Debian ordering."""
import hashlib
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
STABLE = "soulsteads-agent-skillstore"
RUST = f"{STABLE}-rust"
PLATFORMS = ("linux-amd64", "linux-arm64", "macos-arm64", "macos-x86_64")


class ReleaseDebianFilenameTests(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))

    @unittest.skipUnless(
        platform.system() == "Linux"
        and platform.machine() in {"x86_64", "aarch64", "arm64"}
        and all(shutil.which(tool) for tool in ("cc", "dpkg", "dpkg-deb", "readelf")),
        "requires a supported Linux build host and Debian tools",
    )
    def test_rust_package_has_portable_filename_and_prerelease_control_version(self):
        fixture = self.work / "fixture"
        scripts = fixture / "scripts"
        scripts.mkdir(parents=True)
        shutil.copy2(ROOT / "scripts/package-release.sh", scripts)
        shutil.copy2(ROOT / "scripts/rust-release-notices.py", scripts)
        for name in ("LICENSE", "NOTICE"):
            shutil.copy2(ROOT / name, fixture)
        for directory in ("plugins", "integrations", "rust"):
            (fixture / directory).mkdir()
        (fixture / "rust/Cargo.toml").write_text('[package]\nversion = "0.2.0-beta.1"\n')

        # Supply a tiny ELF executable and an empty dependency graph. The
        # actual release script and dpkg-deb write the package.
        target = fixture / "target"
        (target / "release").mkdir(parents=True)
        binary = target / "release/skillstore-rust"
        subprocess.run(
            ["cc", "-x", "c", "-o", binary, "-"],
            input='#include <stdio.h>\nint main(void) { puts("skillstore-rust 0.2.0-beta.1"); }\n',
            text=True, check=True, timeout=30,
        )
        tools = self.work / "bin"
        tools.mkdir()
        cargo = tools / "cargo"
        cargo.write_text("""#!/bin/sh
case "$1" in
    build) exit 0 ;;
    metadata) echo '{"resolve":{"root":"fixture","nodes":[{"id":"fixture","deps":[]}]},"packages":[]}' ;;
    *) exit 1 ;;
esac
""")
        rustc = tools / "rustc"
        rustc.write_text("#!/bin/sh\nprintf '%s\\n' 'host: linux-fixture'\n")
        for tool in (cargo, rustc):
            tool.chmod(0o700)
        output = self.work / "output"
        subprocess.run(
            ["bash", scripts / "package-release.sh", "rust", output],
            env={**os.environ, "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}",
                 "PYTHON": sys.executable, "CARGO_TARGET_DIR": str(target)},
            check=True, timeout=45,
        )

        arch = "amd64" if platform.machine() == "x86_64" else "arm64"
        deb = output / f"{RUST}_0.2.0.beta.1_{arch}.deb"
        self.assertEqual(list(output.glob("*.deb")), [deb])
        self.assertTrue((output / f"{RUST}-0.2.0-beta.1-linux-{arch}.tar.gz").is_file())
        control = subprocess.check_output(["dpkg-deb", "-f", deb, "Version"], text=True, timeout=15).strip()
        self.assertEqual(control, "0.2.0~beta.1")
        subprocess.run(["dpkg", "--compare-versions", "0.1.9", "lt", control], check=True, timeout=15)
        subprocess.run(["dpkg", "--compare-versions", control, "lt", "0.2.0"], check=True, timeout=15)

    def test_collector_manifest_uses_portable_debian_names(self):
        channels = (
            ("stable", "v0.3.0", STABLE, "0.3.0", {
                f"{STABLE}_0.3.0_all.deb", "soulsteads_agent_skillstore-0.3.0.tar.gz",
                "soulsteads_agent_skillstore-0.3.0-py3-none-any.whl",
            }),
            ("rust", "rust-v0.2.0-beta.1", RUST, "0.2.0-beta.1", {
                f"{RUST}_0.2.0.beta.1_amd64.deb", f"{RUST}_0.2.0.beta.1_arm64.deb",
            }),
        )
        for channel, tag, name, version, extras in channels:
            with self.subTest(channel=channel):
                staging = self.work / channel / "native"
                staging.mkdir(parents=True)
                names = extras | {f"{name}-{version}-{target}.tar.gz" for target in PLATFORMS}
                for filename in names:
                    (staging / filename).write_text(f"Fixture payload for {filename}\n")
                output = self.work / f"{channel}-collected"
                command = [sys.executable, ROOT / "scripts/collect-release.py", channel, tag, staging.parent]
                subprocess.run([*command, output], check=True, timeout=15)

                manifest = {filename: digest for digest, filename in (
                    line.split() for line in (output / "SHA256SUMS").read_text().splitlines()
                )}
                self.assertEqual(set(manifest), names | {f"{name}.rb"})
                for filename, digest in manifest.items():
                    data = (output / filename).read_bytes()
                    self.assertEqual(hashlib.sha256(data).hexdigest(), digest)
                    if filename in names:
                        self.assertEqual(data, (staging / filename).read_bytes())

                if channel == "rust":
                    deb = staging / f"{RUST}_0.2.0.beta.1_amd64.deb"
                    deb.rename(staging / f"{RUST}_0.2.0~beta.1_amd64.deb")
                    rejected = self.work / "rust-obsolete"
                    result = subprocess.run([*command, rejected], capture_output=True, timeout=15)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(rejected.exists())


if __name__ == "__main__":
    unittest.main()
