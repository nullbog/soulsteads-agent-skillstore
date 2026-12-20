"""Offline draft attachment tests using repositories' real asset digests."""
import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("attach_release", Path(__file__).parents[1] / "scripts/attach-release.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class Draft:
    def __init__(self):
        self.rows = []
        self.calls = []
        self.fail = {}

    def lookup(self, tag):
        return 123

    def release(self, release_id):
        assert release_id == 123
        return {"id": release_id, "tag_name": "v0.3.0", "draft": True, "prerelease": False}

    def assets(self, release_id):
        assert release_id == 123
        return self.rows.copy()

    def upload(self, release_id, path):
        assert release_id == 123
        self.calls.append(path.name)
        failure = self.fail.pop(path.name, None)
        if failure == "before":
            raise OSError("failed before side effect")
        self.rows.append({"digest": "sha256:" + release.digest(path), "name": path.name, "state": "uploaded"})
        if failure == "after":
            raise OSError("lost successful receipt")


class AttachmentTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        names = ("one.tar.gz", "two~beta.deb")
        for name in names:
            (self.directory / name).write_bytes(name.encode())
        (self.directory / "SHA256SUMS").write_text("".join(
            f"{hashlib.sha256(name.encode()).hexdigest()}  {name}\n" for name in names
        ))
        self.api = Draft()

    def attach(self):
        release.attach(self.api, self.directory, "stable", "v0.3.0")

    def test_partial_and_repeat(self):
        self.api.upload(123, self.directory / "one.tar.gz")
        self.api.calls.clear()
        self.attach()
        self.attach()
        self.assertEqual(self.api.calls, ["two~beta.deb", "SHA256SUMS"])

    def test_receipt_lost_after_upload(self):
        self.api.fail["one.tar.gz"] = "after"
        self.attach()
        self.assertEqual(self.api.calls, ["one.tar.gz", "two~beta.deb", "SHA256SUMS"])

    def test_resume_after_failed_upload(self):
        self.api.fail["two~beta.deb"] = "before"
        with self.assertRaisesRegex(RuntimeError, "not confirmed"):
            self.attach()
        self.attach()
        self.assertEqual(self.api.calls, ["one.tar.gz", "two~beta.deb", "two~beta.deb", "SHA256SUMS"])

    def test_collision_and_invalid_identity_write_nothing(self):
        self.api.rows.append({"digest": "sha256:" + "0" * 64, "name": "two~beta.deb", "state": "uploaded"})
        with self.assertRaisesRegex(RuntimeError, "conflicting"):
            self.attach()
        self.api.lookup = lambda tag: True
        with self.assertRaisesRegex(RuntimeError, "numeric"):
            self.attach()
        self.assertEqual(self.api.calls, [])

    def test_local_change_write_nothing(self):
        (self.directory / "one.tar.gz").write_text("changed")
        with self.assertRaisesRegex(RuntimeError, "checksum"):
            self.attach()
        self.assertEqual(self.api.calls, [])


if __name__ == "__main__":
    unittest.main()
