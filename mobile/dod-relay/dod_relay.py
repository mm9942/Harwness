#!/usr/bin/env python3
"""One systemd-accepted, authenticated Unix stream per optional DoD wake."""

import http.client
import json
import logging
import os
import re
import signal
import socket
import stat
import struct
import time
from contextlib import closing
from dataclasses import dataclass


SOCKET_PATH = "/run/harw-dod-relay/wake.sock"
PEER = struct.Struct("=iII")  # Linux struct ucred
MAX_FRAME = 4608  # includes the terminating LF
MAX_RESPONSE = 32768
OAUTH_URL = "https://oauth2.googleapis.com/token"
SCOPE = "https://www.googleapis.com/auth/firebase.messaging"
FCM_ERROR = "type.googleapis.com/google.firebase.fcm.v1.FcmError"
UNAVAILABLE = b"unavailable\n"


def compact(value):
    return json.dumps(value, separators=(",", ":"), allow_nan=False).encode("ascii")


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError
    return result


@dataclass(frozen=True, repr=False)
class Wake:
    token: str
    hint: str
    expires_unix: int

    def ttl(self):
        remaining = self.expires_unix - time.time()
        if not 0 < remaining <= 30:
            raise ValueError
        # Round down. A sub-second window permits immediate delivery only.
        return f"{int(remaining)}s"


def read_wake(connection):
    # Require the gateway's write half-close. A second frame, even in a
    # subsequent recv, must be rejected before accessing credentials.
    connection.settimeout(1)
    frame = bytearray()
    while chunk := connection.recv(MAX_FRAME + 1 - len(frame)):
        frame.extend(chunk)
        if len(frame) > MAX_FRAME:
            raise ValueError
    obj = json.loads(frame.decode("ascii"), object_pairs_hook=unique_object)
    if (type(obj) is not dict or set(obj) != {"version", "token", "hint", "expires_unix"}
            or frame != compact(obj) + b"\n"
            or type(obj["version"]) is not int or obj["version"] != 1
            or type(obj["token"]) is not str
            or not re.fullmatch(r"[a-zA-Z0-9._:-]{32,4096}", obj["token"])
            or type(obj["hint"]) is not str or not re.fullmatch(r"[a-f0-9]{64}", obj["hint"])
            or type(obj["expires_unix"]) is not int):
        raise ValueError
    wake = Wake(obj["token"], obj["hint"], obj["expires_unix"])
    wake.ttl()
    return wake


def authorized_project(connection):
    if (connection.family != socket.AF_UNIX or connection.type != socket.SOCK_STREAM
            or connection.getsockname() != SOCKET_PATH):
        raise ValueError
    uid = os.environ["HARW_DOD_GATEWAY_UID"]
    project = os.environ["HARW_DOD_FCM_PROJECT"]
    _, peer, _ = PEER.unpack(connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEER.size))
    if (not re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
            or uid != str(peer) or peer in (0, 65534, 0xFFFFFFFF, os.geteuid())
            or os.geteuid() == 0):
        raise ValueError
    return project


def account(project):
    # systemd's service-specific, read-only credential. No default credential
    # discovery, update-service fallback, or endpoints from the key file.
    path = os.path.join(os.environ["CREDENTIALS_DIRECTORY"], "dod-fcm")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        # systemd either gives the service ownership or grants it a read
        # ACL on a root-owned credential. stat reports that ACL mask as 0440.
        mode = stat.S_IMODE(info.st_mode)
        private = mode == 0o400 and info.st_uid in (0, os.geteuid())
        manager_acl = mode == 0o440 and info.st_uid == info.st_gid == 0
        if (not stat.S_ISREG(info.st_mode) or not (private or manager_acl)
                or not 0 < info.st_size <= 16384):
            raise ValueError
        data = json.loads(source.read(16384).decode("utf-8"), object_pairs_hook=unique_object)
    if (data["type"] != "service_account" or data["project_id"] != project
            or data["client_email"] != f"harw-dod-wake@{project}.iam.gserviceaccount.com"
            or data["token_uri"] != OAUTH_URL
            or data.get("universe_domain", "googleapis.com") != "googleapis.com"):
        raise ValueError
    return {key: data[key] for key in (
        "type", "project_id", "client_email", "token_uri", "private_key_id", "private_key"
    )}


@dataclass(frozen=True, repr=False)
class Response:
    status: int
    data: bytes
    headers: http.client.HTTPMessage


def post(client, path, body, headers):
    # HTTPSConnection uses direct, certificate-verified TLS. It neither
    # consults HTTP proxy settings nor follows redirects.
    client.request("POST", path, body=body, headers=headers)
    with client.getresponse() as response:
        data = response.read(MAX_RESPONSE + 1)
        if len(data) > MAX_RESPONSE:
            raise ValueError
        return Response(response.status, data, response.headers)


def oauth_request(url, method="GET", body=None, headers=None, **_):
    """Minimal google.auth.transport.Request adapter for service-account refresh."""
    if url != OAUTH_URL or method != "POST":
        raise ValueError
    with closing(http.client.HTTPSConnection("oauth2.googleapis.com", timeout=3)) as client:
        result = post(client, "/token", body, headers)
    if result.status != 200:
        raise OSError
    return result


def bearer(project):
    from google.oauth2.service_account import Credentials

    credentials = Credentials.from_service_account_info(account(project), scopes=[SCOPE])
    credentials.refresh(oauth_request)
    token = credentials.token
    if type(token) is not str or not re.fullmatch(r"[A-Za-z0-9._~+/-]+=*", token):
        raise ValueError
    return "Bearer " + token


def provider_reply(project, response):
    if response.status not in (200, 404):
        return UNAVAILABLE
    obj = json.loads(response.data.decode("utf-8"), object_pairs_hook=unique_object)
    if not isinstance(obj, dict):
        return UNAVAILABLE
    if response.status == 200:
        name = obj.get("name")
        prefix = f"projects/{project}/messages/"
        if ("error" not in obj and isinstance(name, str) and name.startswith(prefix)
                and re.fullmatch(r"[a-zA-Z0-9_.:%-]+", name[len(prefix):])):
            return b"accepted\n"
    else:
        error = obj.get("error")
        if (set(obj) == {"error"} and isinstance(error, dict) and type(error.get("code")) is int
                and error["code"] == 404 and error.get("status") == "NOT_FOUND"
                and error.get("details") == [{"@type": FCM_ERROR, "errorCode": "UNREGISTERED"}]):
            return b"invalid\n"
    return UNAVAILABLE


def send(project, wake):
    authorization = bearer(project)
    wake.ttl()  # Refresh may have consumed the entire lifetime.
    with closing(http.client.HTTPSConnection("fcm.googleapis.com", timeout=3)) as client:
        client.connect()
        # Compute the outgoing TTL after DNS and TLS. No reconnect or retry.
        client.auto_open = False
        body = compact({"message": {
            "token": wake.token,
            "data": {"version": "1", "type": "dod_wake", "hint": wake.hint},
            "android": {"priority": "HIGH", "ttl": wake.ttl()},
        }})
        response = post(client, f"/v1/projects/{project}/messages:send", body, {
            "Content-Type": "application/json", "Authorization": authorization,
        })
    return provider_reply(project, response)


def serve(connection):
    try:
        project = authorized_project(connection)
        wake = read_wake(connection)
        reply = send(project, wake)
    except Exception:
        # Neither provider bodies nor authentication, socket or parsing errors
        # are safe to log or return. Only FCM can mark a registration invalid.
        reply = UNAVAILABLE
    connection.settimeout(0.25)
    connection.sendall(reply)


def deadline_expired(*_):
    raise TimeoutError


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    try:
        # Overall deadline also covers trickling input, resolver and OAuth.
        # The service manager enforces a second independent hard deadline.
        signal.signal(signal.SIGALRM, deadline_expired)
        signal.alarm(8)
        with socket.socket(fileno=0) as stream:
            serve(stream)
    except Exception:
        raise SystemExit(1) from None
