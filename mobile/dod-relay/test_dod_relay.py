"""Offline relay contract. All sockets, TLS and service-account signing are fakes."""

import io
import json
import os
from pathlib import Path
import socket
import stat
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from types import SimpleNamespace

import dod_relay as relay


NOW = 1_800_000_000
PROJECT = "example-dod1"
TOKEN = "aB._-:123" * 8
HINT = "0123456789abcdef" * 4
REQUEST = {"version": 1, "token": TOKEN, "hint": HINT, "expires_unix": NOW + 25}
SUCCESS = {"name": f"projects/{PROJECT}/messages/0:123%abcd"}
UNREGISTERED = {
    "code": 404, "status": "NOT_FOUND",
    "details": [{"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError",
                 "errorCode": "UNREGISTERED"}],
}


def frame(**changes):
    return relay.compact({**REQUEST, **changes}) + b"\n"


class RelayTest(unittest.TestCase):
    def override(self, change):
        self.addCleanup(change.stop)
        return change.start()

    def setUp(self):
        self.override(patch.dict(os.environ, {
            "HARW_DOD_GATEWAY_UID": "991", "HARW_DOD_FCM_PROJECT": PROJECT,
            "HARW_FCM_KEY": "/unused", "GOOGLE_APPLICATION_CREDENTIALS": "/unused",
            "HTTPS_PROXY": "https://proxy.invalid",
        }, clear=True))
        self.clock = self.override(patch.object(relay.time, "time", return_value=NOW))
        self.uid = self.override(patch.object(relay.os, "geteuid", return_value=992))
        self.network = self.override(patch.object(socket, "create_connection", side_effect=AssertionError))
        self.https = self.override(patch.object(relay.http.client, "HTTPSConnection"))
        self.auth = self.override(patch.object(relay, "bearer", return_value="Bearer fake"))
        self.client = self.https.return_value
        self.response = self.client.getresponse.return_value.__enter__.return_value
        self.peer = Mock(spec=socket.socket)
        self.peer.family = socket.AF_UNIX
        self.peer.type = socket.SOCK_STREAM
        self.peer.getsockname.return_value = "/run/harw-dod-relay/wake.sock"
        self.peer.getsockopt.return_value = relay.PEER.pack(12, 991, 42)

    def tearDown(self):
        self.network.assert_not_called()

    def exchange(self, *chunks, status=200, response=SUCCESS, expected=b"unavailable\n"):
        self.response.status = status
        self.response.read.return_value = response if isinstance(response, bytes) else relay.compact(response)
        self.peer.recv.side_effect = [*(chunks or [frame()]), b""]
        self.peer.sendall.reset_mock()
        relay.serve(self.peer)
        self.peer.sendall.assert_called_once_with(expected)

    def test_fragmented_frame_single_token_no_evidence_or_topics(self):
        self.clock.side_effect = [NOW, NOW + 1, NOW + 2.25]
        self.exchange(frame()[:10], frame()[10:], expected=b"accepted\n")
        self.peer.getsockopt.assert_called_once_with(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        self.auth.assert_called_once_with(PROJECT)
        self.https.assert_called_once_with("fcm.googleapis.com", timeout=3)
        self.client.connect.assert_called_once()
        self.client.request.assert_called_once_with(
            "POST", f"/v1/projects/{PROJECT}/messages:send",
            body=relay.compact({"message": {
                "token": TOKEN,
                "data": {"version": "1", "type": "dod_wake", "hint": HINT},
                "android": {"priority": "HIGH", "ttl": "22s"},
            }}),
            headers={"Authorization": "Bearer fake", "Content-Type": "application/json"},
        )
        self.client.close.assert_called_once()

    def test_token_and_ttl_bounds(self):
        for size, lifetime in ((32, 1), (4096, 30)):
            self.exchange(frame(token="x" * size, expires_unix=NOW + lifetime), expected=b"accepted\n")
            body = json.loads(self.client.request.call_args.kwargs["body"])
            self.assertEqual(body["message"]["android"]["ttl"], f"{lifetime}s")

    def test_invalid_or_multiple_requests_have_no_egress(self):
        invalid = [
            b"", b"[]\n", b"{}\n", b"\xff\n", frame()[:-1], frame()[:-1] + b"\r\n",
            b" " + frame(), frame() + b"\n", frame() + frame(), b"x" * 4609,
            b'{"version":1,' + frame()[1:], frame(evidence="untrusted"), frame(topic="updates"),
            frame(version=True), frame(version=1.0), frame(version="1"), frame(version=2),
            frame(token=None), frame(token="a" * 31), frame(token="b" * 4097),
            frame(token=TOKEN + " "), frame(token=TOKEN + "/"), frame(token=TOKEN + "é"),
            frame(hint=HINT[:-1]), frame(hint=HINT.upper()), frame(hint="g" * 64),
            frame(expires_unix=True), frame(expires_unix=NOW + 0.5),
            frame(expires_unix=NOW), frame(expires_unix=NOW + 31),
        ]
        for raw in invalid:
            self.exchange(raw)
        self.exchange(frame(), b"x")
        self.exchange(frame(), frame())
        self.auth.assert_not_called()
        self.https.assert_not_called()

    def test_rejects_unpinned_peer_or_configuration_before_read(self):
        for peer, service in ((993, 992), (991, 991), (991, 0), (0, 992), (65534, 992)):
            self.uid.return_value = service
            self.peer.getsockopt.return_value = relay.PEER.pack(123, peer, 42)
            with patch.dict(os.environ, {"HARW_DOD_GATEWAY_UID": str(peer) if peer != 993 else "991"}):
                self.exchange()
        self.uid.return_value = 992
        self.peer.getsockopt.return_value = relay.PEER.pack(123, 991, 42)
        for project in ("", "a" * 31, "a/bad.project", "project\n", "project?redirect", "UPPERCASE"):
            with patch.dict(os.environ, {"HARW_DOD_FCM_PROJECT": project}):
                self.exchange()
        self.peer.getsockname.return_value = "/tmp/wake.sock"
        self.exchange()
        self.peer.recv.assert_not_called()
        self.auth.assert_not_called()
        self.https.assert_not_called()

    def test_expired_during_authentication_or_tls_never_posts(self):
        self.clock.side_effect = [NOW, NOW + 25]
        self.exchange()
        self.https.assert_not_called()
        self.clock.side_effect = [NOW, NOW + 2, NOW + 25]
        self.exchange()
        self.client.connect.assert_called_once()
        self.client.request.assert_not_called()

    def test_only_exact_unregister_invalidates_registration(self):
        self.exchange(status=404, response={"error": UNREGISTERED}, expected=b"invalid\n")
        for status in (200, 302, 400, 401, 403, 429, 500, 503):
            self.exchange(status=status, response={"error": UNREGISTERED})
        for change in (
            {"code": 400}, {"status": "INVALID_ARGUMENT"}, {"details": []},
            {"details": [{"@type": "wrong", "errorCode": "UNREGISTERED"}]},
            {"details": [{"@type": relay.FCM_ERROR, "errorCode": "INVALID_ARGUMENT"}]},
            {"details": UNREGISTERED["details"] + [{}]},
        ):
            self.exchange(status=404, response={"error": {**UNREGISTERED, **change}})
        duplicate = b'{"error":null,"error":' + relay.compact(UNREGISTERED) + b"}"
        self.exchange(status=404, response=duplicate)
        for status in (200, 404):
            self.exchange(status=status, response={**SUCCESS, "error": UNREGISTERED})

    def test_ambiguous_responses_never_claim_success_or_retry(self):
        for body in (b"", b"bad", b" " * 32769, {}, {"name": "projects/other/messages/x"}):
            self.exchange(response=body)
        self.client.request.reset_mock()
        self.exchange(status=307, response=SUCCESS)
        self.client.request.assert_called_once()
        self.client.request.reset_mock()
        self.client.request.side_effect = TimeoutError(TOKEN + HINT)
        with patch("sys.stdout", new_callable=io.StringIO) as out, patch("sys.stderr", new_callable=io.StringIO) as err:
            self.exchange()
            self.assertEqual(out.getvalue() + err.getvalue(), "")
        self.client.request.assert_called_once()

    def test_oauth_only_accepts_post_to_official_endpoint_without_redirects(self):
        for method, url in (("GET", relay.OAUTH_URL), ("POST", "https://other.invalid/token")):
            with self.assertRaises(ValueError):
                relay.oauth_request(url, method)
        self.https.assert_not_called()
        self.response.status = 302
        self.response.read.return_value = b"{}"
        with self.assertRaises(OSError):
            relay.oauth_request(relay.OAUTH_URL, "POST", b"fake", {})
        self.https.assert_called_once_with("oauth2.googleapis.com", timeout=3)
        self.client.request.assert_called_once_with("POST", "/token", body=b"fake", headers={})


class AccountTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "dod-fcm"
        env = patch.dict(os.environ, {"CREDENTIALS_DIRECTORY": directory.name}, clear=True)
        env.start()
        self.addCleanup(env.stop)
        self.document = {
            "type": "service_account", "project_id": PROJECT,
            "client_email": f"harw-dod-wake@{PROJECT}.iam.gserviceaccount.com",
            "token_uri": relay.OAUTH_URL, "private_key_id": "fake", "private_key": "fake",
        }

    def write(self, **changes):
        self.path.write_bytes(relay.compact({**self.document, **changes}))
        self.path.chmod(0o400)

    def test_pins_project_identity_token_endpoint_and_credential_file(self):
        with self.assertRaises(FileNotFoundError):
            relay.account(PROJECT)
        for changes in ({"type": "external_account"}, {"project_id": "other-project"},
                        {"client_email": f"updates@{PROJECT}.iam.gserviceaccount.com"},
                        {"token_uri": "https://other.invalid/token"}, {"universe_domain": "invalid"}):
            self.write(**changes)
            with self.assertRaises(ValueError):
                relay.account(PROJECT)
            self.path.chmod(0o600)
        self.write()
        self.path.chmod(0o644)
        with self.assertRaises(ValueError):
            relay.account(PROJECT)
        self.path.rename(self.path.with_suffix(".source"))
        self.path.symlink_to(self.path.with_suffix(".source"))
        with self.assertRaises(OSError):
            relay.account(PROJECT)

    def test_explicit_scope_and_transport_no_ambient_authentication(self):
        self.write(ignored="unused")
        module = Mock()
        factory = module.Credentials.from_service_account_info
        factory.return_value.token = "fake"
        with patch.dict(sys.modules, {"google.oauth2.service_account": module}):
            self.assertEqual(relay.bearer(PROJECT), "Bearer fake")
        factory.assert_called_once_with(self.document, scopes=["https://www.googleapis.com/auth/firebase.messaging"])
        factory.return_value.refresh.assert_called_once_with(relay.oauth_request)

    def test_manager_credential_acl_mask_requires_root_ownership(self):
        self.write()
        info = SimpleNamespace(st_mode=stat.S_IFREG | 0o440, st_uid=0, st_gid=0, st_size=1024)
        with patch.object(relay.os, "fstat", return_value=info):
            self.assertEqual(relay.account(PROJECT), self.document)
            info.st_gid = 991
            with self.assertRaises(ValueError):
                relay.account(PROJECT)


if __name__ == "__main__":
    unittest.main()
