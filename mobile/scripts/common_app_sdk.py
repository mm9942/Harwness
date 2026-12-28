"""Publish or verify an immutable Harwness common Android SDK directory.

Consumers run: python3 common_app_sdk.py verify SDK_DIR APPROVED_MANIFEST_SHA256
Obtain the pin from a trusted release channel, never from the supplied directory.
Verify in a private staging directory before making it available to Gradle.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

MANIFEST = "harw-sdk.json"
SUMS = "SHA256SUMS"
REVISION = "HARW_SOURCE_REVISION"
JNA = "jna-5.17.0.aar"
JNA_DIGEST = "4dbeffffa665d97ad5aa7eee297531d3c841a86716ab7f774fd6956422b3cf38"
SOURCES = ("AppProviderSettings", "AtomicFileStatus", "ProviderKeystore",
           "WrappedKeyDomain", "HarwLocalTranslation")
REQUIRED = {
    REVISION, JNA,
    "jni/arm64-v8a/libharw_mobile_ffi.so",
    "uniffi/uniffi/harw_mobile_ffi/harw_mobile_ffi.kt",
    *(f"source/dev/harw/mobile/{name}.kt" for name in SOURCES),
}


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(chunk)
    return result.hexdigest()


def inventory(root, published):
    expected = REQUIRED | ({MANIFEST, SUMS} if published else set())
    directories = {parent for name in expected for parent in Path(name).parents}

    def visit(folder):
        if folder.is_symlink() or not folder.is_dir():
            raise ValueError(f"invalid SDK directory: {folder}")
        for path in folder.iterdir():
            relative = path.relative_to(root)
            if path.is_symlink():
                raise ValueError(f"linked SDK entry: {relative}")
            if relative in directories:
                yield from visit(path)
            elif relative.as_posix() in expected and path.is_file():
                yield relative.as_posix()
            else:
                raise ValueError(f"unexpected SDK entry: {relative}")

    missing = expected.difference(visit(root))
    if missing:
        raise ValueError(f"missing SDK files: {sorted(missing)}")


def metadata(root):
    revision = (root / REVISION).read_bytes()
    if not re.fullmatch(rb"[0-9a-f]{40}\n", revision):
        raise ValueError("invalid source revision")
    artifacts = {name: digest(root / name) for name in sorted(REQUIRED)}
    if artifacts[JNA] != JNA_DIGEST:
        raise ValueError("JNA input digest mismatch")
    record = {
        "schemaVersion": 1,
        "contractVersion": 1,
        "sourceRevision": revision[:-1].decode("ascii"),
        "target": "arm64-v8a",
        "namespace": "harw_mobile_ffi",
        "features": ["app-provider-management"],
        "bindings": ["kotlin"],
        "artifacts": artifacts,
    }
    manifest = (json.dumps(record, sort_keys=True, indent=2) + "\n").encode()
    pin = hashlib.sha256(manifest).hexdigest()
    sums = "".join(f"{value}  ./{name}\n"
                   for name, value in sorted({**artifacts, MANIFEST: pin}.items()))
    return manifest, sums.encode(), pin


def create(root):
    inventory(root, published=False)
    manifest, sums, pin = metadata(root)
    (root / MANIFEST).write_bytes(manifest)
    (root / SUMS).write_bytes(sums)
    return pin


def verify(root, approved_pin):
    if not re.fullmatch("[0-9a-f]{64}", approved_pin):
        raise ValueError("expected an approved lowercase SHA-256 digest")
    inventory(root, published=True)
    if digest(root / MANIFEST) != approved_pin:
        raise ValueError("unapproved manifest")
    # Reconstruct the complete supported contract from local policy and the
    # actual bytes. Never use paths or feature declarations from the bundle.
    _, sums, pin = metadata(root)
    if pin != approved_pin or digest(root / SUMS) != hashlib.sha256(sums).hexdigest():
        raise ValueError("SDK contract or artifact mismatch")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("create").add_argument("root", type=Path)
    verifier = commands.add_parser("verify")
    verifier.add_argument("root", type=Path)
    verifier.add_argument("approved_pin")
    args = parser.parse_args()
    try:
        if args.command == "create":
            print(create(args.root))
        else:
            verify(args.root, args.approved_pin)
    except (OSError, ValueError) as error:
        sys.exit(f"Harwness SDK: {error}")


if __name__ == "__main__":
    main()
