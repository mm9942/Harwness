"""Read the same regular update artifact that supplied the HTTP length."""
import importlib.util
import io
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("updsrv", Path(__file__).with_name("updsrv.py"))
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)


class DownloadTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        server.ROOT = self.root = Path(temporary.name)
        server.APK_DIR = self.apks = self.root / "apk"
        self.apks.mkdir()
        self.apk = self.apks / "harw-beta-80.apk"
        self.apk.write_bytes(b"public artifact")

    def get(self, name, method="GET"):
        handler = object.__new__(server.H)
        handler.command = method
        handler.wfile = io.BytesIO()
        headers = {}
        handler.send_response = lambda status: headers.update(status=status)
        handler.send_header = headers.__setitem__
        handler.end_headers = lambda: None
        handler._apk(name)
        return headers, handler.wfile.getvalue()

    def test_head_matches_get(self):
        headers, body = self.get(self.apk.name)
        self.assertEqual(headers["status"], 200)
        self.assertEqual(body, self.apk.read_bytes())
        self.assertEqual(int(headers["Content-Length"]), len(body))
        self.assertEqual(self.get(self.apk.name, "HEAD"), (headers, b""))

    def test_private_stage_links_and_nonfiles_unavailable(self):
        for name in (".upload.part", ".private.apk", "linked.apk", "../linked.apk"):
            (self.apks / name).symlink_to(self.apk)
            self.assertEqual(self.get(name)[0]["status"], 404)
        (self.apks / "dir.apk").mkdir()
        self.assertEqual(self.get("dir.apk")[0]["status"], 404)

    def test_invalid_or_linked_manifest_unavailable(self):
        path = self.root / "latest.json"
        path.symlink_to(self.apk)
        self.assertIsNone(server.read_latest("stable"))
        path.unlink()
        for value in (b"incomplete", b"[]", b"{" * 1048577):
            path.write_bytes(value)
            self.assertIsNone(server.read_latest("stable"))
        path.write_bytes(b'{"channel":"stable"}')
        self.assertEqual(server.read_latest("stable"), path.read_bytes())


if __name__ == "__main__":
    unittest.main()
