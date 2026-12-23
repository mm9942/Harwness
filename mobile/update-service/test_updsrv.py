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
        server.CLI_DIR = self.cli = self.root / "cli"
        self.cli.mkdir()
        self.archive = self.cli / "harw-v0.12.0-beta.1-x86_64-unknown-linux-gnu.tar.gz"
        self.archive.write_bytes(b"cli archive")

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

    def request(self, path, method="GET"):
        """Return status, the ordered headers and the body of a routed request."""
        handler = object.__new__(server.H)
        handler.path = path
        handler.command = method
        handler.wfile = io.BytesIO()
        status, headers = [], []
        handler.send_response = status.append
        handler.send_header = lambda name, value: headers.append((name, value))
        handler.end_headers = lambda: None
        (handler.do_HEAD if method == "HEAD" else handler.do_GET)()
        self.assertEqual(len(status), 1)
        return status[0], headers, handler.wfile.getvalue()

    def json_headers(self, body):
        return [("Content-Type", "application/json"), ("Content-Length", str(len(body))),
                ("Cache-Control", "no-store")]

    def assert_not_found(self, path):
        body = b"Nicht gefunden.\n"
        for method in ("GET", "HEAD"):
            with self.subTest(path=path, method=method):
                self.assertEqual(self.request(path, method), (404, [
                    ("Content-Type", "text/plain; charset=utf-8"),
                    ("Content-Length", str(len(body))), ("Cache-Control", "no-store"),
                ], body if method == "GET" else b""))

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

    def test_cli_manifest_per_channel(self):
        stable, beta = b'{"channel": "stable"}', b'{"channel":"beta", "notes":"\xc3\xa4"}'
        (self.root / "cli-latest.json").write_bytes(stable)
        (self.root / "cli-latest-beta.json").write_bytes(beta)
        for query, body in (("", stable), ("?channel=stable", stable), ("?channel=beta", beta)):
            path = "/v1/cli/latest" + query
            self.assertEqual(self.request(path), (200, self.json_headers(body), body))
            self.assertEqual(self.request(path, "HEAD"), (200, self.json_headers(body), b""))

    def test_cli_channel_must_be_known_and_single(self):
        body = b'{"error":"unknown channel"}'
        for query in ("channel=nightly", "channel=", "channel=beta&channel=beta"):
            with self.subTest(query=query):
                self.assertEqual(self.request("/v1/cli/latest?" + query),
                                 (400, self.json_headers(body), body))

    def test_unpublished_linked_or_invalid_cli_manifest_is_no_release(self):
        body = b'{"error":"no release"}'
        missing = (404, self.json_headers(body), body)
        app = self.root / "latest-beta.json"
        app.write_bytes(b'{"channel":"beta"}')
        path = self.root / "cli-latest-beta.json"
        self.assertEqual(self.request("/v1/cli/latest?channel=beta"), missing)
        path.symlink_to(app)
        self.assertEqual(self.request("/v1/cli/latest?channel=beta"), missing)
        path.unlink()
        for value in (b"incomplete", b"[]", b"{" * 1048577):
            path.write_bytes(value)
            self.assertEqual(self.request("/v1/cli/latest?channel=beta"), missing)

    def test_cli_archive_download(self):
        body = self.archive.read_bytes()
        headers = [("Content-Type", "application/gzip"), ("Content-Length", str(len(body))),
                   ("Content-Disposition", f'attachment; filename="{self.archive.name}"')]
        path = "/cli/" + self.archive.name
        self.assertEqual(self.request(path), (200, headers, body))
        self.assertEqual(self.request(path, "HEAD"), (200, headers, b""))

    def test_cli_route_serves_only_regular_archives(self):
        (self.root / "cli-previous.json").write_text("{}")
        (self.root / self.archive.name).write_bytes(b"outside")
        for name in (".upload.x.part", "SHA256SUMS", "harw-beta-80.apk", "cli-previous.json",
                     "harwness-0.12.0-source.tar.gz"):
            (self.cli / name).write_bytes(b"private")
        (self.cli / "harw-v1-linked.tar.gz").symlink_to(self.archive)
        (self.cli / "harw-v1-directory.tar.gz").mkdir()
        for path in ("/cli", "/cli/", "/cli/.upload.x.part", "/cli/SHA256SUMS",
                     "/cli/harw-beta-80.apk", "/cli/cli-previous.json", "/cli-previous.json",
                     "/cli/harwness-0.12.0-source.tar.gz", "/cli/harw-v1-linked.tar.gz",
                     "/cli/harw-v1-directory.tar.gz", "/cli/harw-v1-absent.tar.gz",
                     f"/cli/../{self.archive.name}", f"/cli/%2e%2e/{self.archive.name}",
                     f"/cli/%68{self.archive.name[1:]}", f"/cli/./{self.archive.name}"):
            self.assert_not_found(path)

    def test_app_routes_keep_their_exact_responses(self):
        body = b'{"channel":"stable", "versionCode":80}'
        (self.root / "latest.json").write_bytes(body)
        (self.root / "cli-latest-beta.json").write_bytes(b'{"channel":"beta"}')
        self.assertEqual(self.request("/v1/latest"), (200, [
            ("Content-Type", "application/json"), ("Content-Length", "38"),
            ("Cache-Control", "no-store"),
        ], body))
        none = b'{"error":"no release"}'
        # Neither product appears on the other product's route.
        self.assertEqual(self.request("/v1/latest?channel=beta"),
                         (404, self.json_headers(none), none))
        self.assertEqual(self.request("/v1/cli/latest"), (404, self.json_headers(none), none))
        self.assertEqual(self.request("/apk/harw-beta-80.apk"), (200, [
            ("Content-Type", "application/vnd.android.package-archive"),
            ("Content-Length", "15"),
            ("Content-Disposition", 'attachment; filename="harw-beta-80.apk"'),
        ], b"public artifact"))
        for path in ("/", "/healthz"):
            self.assertEqual(self.request(path), (200, [
                ("Content-Type", "text/plain; charset=utf-8"), ("Content-Length", "20"),
                ("Cache-Control", "no-store"),
            ], b"harw update service\n"))
        self.assert_not_found("/apk/" + self.archive.name)
        self.assert_not_found("/other")


if __name__ == "__main__":
    unittest.main()
