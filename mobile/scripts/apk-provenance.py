"""Write provenance beside an Android artifact or native build."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import zipfile


def digest(path):
    with path.open("rb") as contents:
        return hashlib.file_digest(contents, "sha256").hexdigest()


def source(root):
    def git(*args):
        return subprocess.check_output(
            ["git", "-C", root, *args], text=True, stderr=subprocess.DEVNULL
        ).strip()

    try:
        return {"commit": git("rev-parse", "HEAD"), "dirty": bool(git("status", "--porcelain"))}
    except (OSError, subprocess.CalledProcessError):
        return {"commit": None, "dirty": None}


def write_json(path, value):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as output:
        temporary = Path(output.name)
        try:
            json.dump(value, output, indent=2)
            output.write("\n")
            output.close()
            os.replace(temporary, path)
        finally:
            temporary.unlink(missing_ok=True)


def record_native(mobile, library, bindings, features, output, build_source):
    write_json(output, {
        "source": build_source,
        "abi": "arm64-v8a",
        "cargoFeatures": features.split(","),
        "defaultCargoFeatures": True,
        "cargoLockSha256": digest(mobile / "rust/Cargo.lock"),
        "librarySha256": digest(library),
        "bindingsSha256": digest(bindings),
    })


def record_apk(mobile, apk, version, code, channel, variant, signer, build_source):
    generated = mobile / "android/app/build/generated"
    bindings = generated / "uniffi/uniffi/harw_mobile_ffi/harw_mobile_ffi.kt"
    library = generated / "jniLibs/arm64-v8a/libharw_mobile_ffi.so"
    native_record = generated / "harw-native-provenance.json"
    bindings_hash = digest(bindings)
    native = json.loads(native_record.read_text()) if native_record.is_file() else None
    if native and (
        native["bindingsSha256"] != bindings_hash or native["librarySha256"] != digest(library)
    ):
        native = None
    signed = subprocess.check_output([signer, "verify", "--print-certs", apk], text=True)
    signers = re.findall(r"certificate SHA-256 digest: ([0-9a-fA-F]{64})", signed)
    if not signers:
        raise ValueError("No verified APK signing certificate found")
    with zipfile.ZipFile(apk) as archive, archive.open(
        "lib/arm64-v8a/libharw_mobile_ffi.so"
    ) as packaged:
        packaged_hash = hashlib.file_digest(packaged, "sha256").hexdigest()
    write_json(apk.with_suffix(".provenance.json"), {
        "source": build_source,
        "versionName": version,
        "versionCode": int(code),
        "channel": channel,
        "variant": variant,
        "apkSha256": digest(apk),
        "signerCertificateSha256": signers,
        "packagedArm64LibrarySha256": packaged_hash,
        "bindingsSha256": bindings_hash,
        "nativeBuild": native,
        "verification": {"apk": "passed", "tests": "not-run-by-release-script"},
    })


if __name__ == "__main__":
    mode, mobile, *args = sys.argv[1:]
    if mode == "source":
        print(json.dumps(source(Path(mobile).parent)))
    elif mode == "native":
        library, bindings, features, output, build_source = args
        record_native(Path(mobile), Path(library), Path(bindings), features, Path(output), json.loads(build_source))
    elif mode == "apk":
        apk, version, code, channel, variant, signer, build_source = args
        record_apk(Path(mobile), Path(apk), version, code, channel, variant, signer, json.loads(build_source))
    else:
        raise SystemExit("Expected native or apk")
