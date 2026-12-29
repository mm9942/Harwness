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


def enabled_flag(name):
    value = os.environ.get(name, "0")
    if value not in ("0", "1"):
        raise ValueError(f"Invalid {name}")
    return value == "1"


def require_revision(*records):
    revision = os.environ.get("HARW_OWNER_REVISION", "")
    if not re.fullmatch("[a-f0-9]{40}", revision):
        raise ValueError("Missing pinned owner revision")
    for record in records:
        if (not isinstance(record, dict) or record.get("dirty") is not False
                or record.get("commit") != revision):
            raise ValueError("Owner source is unknown, dirty or stale")


def expected_features():
    features = ["local-llama", "android-vpn", "fleet-hub-publisher"]
    if enabled_flag("HARW_LOCAL_UIA"):
        features.append("vault-uia-chat")
    if enabled_flag("HARW_PAIRED_APP_OWNER"):
        features.append("paired-app-owner")
    return features


def check_owner(mobile, native, build_source, library, bindings, paired):
    if not isinstance(native, dict):
        raise ValueError("Missing native owner record")
    require_revision(native.get("source"), build_source, source(mobile.parent))
    if (native.get("abi") != "arm64-v8a" or native.get("defaultCargoFeatures") is not True
            or native.get("cargoFeatures") != expected_features()
            or native.get("cargoLockSha256") != digest(mobile / "rust/Cargo.lock")
            or native.get("librarySha256") != digest(library)):
        raise ValueError("Stale native owner inputs")
    enabled = enabled_flag("HARW_PAIRED_APP_OWNER")
    if enabled != paired.exists() or enabled != ("pairedBindingsSha256" in native):
        raise ValueError("Paired namespace mismatch")
    required = [(bindings, "bindingsSha256")]
    if enabled:
        required.append((paired, "pairedBindingsSha256"))
    for path, key in required:
        lines = [line.strip() for line in path.read_text(encoding="utf-8").splitlines()]
        if (digest(path) != native.get(key)
                or [s for s in lines if s.startswith("package ")] != ["package uniffi." + path.stem]
                or 'return "harw_mobile_ffi"' not in lines):
            raise ValueError("Generated binding owner mismatch")


def check_signer(signers):
    expected = os.environ.get("HARW_OWNER_CERT_SHA256", "").lower()
    if not re.fullmatch("[a-f0-9]{64}", expected) or [s.lower() for s in signers] != [expected]:
        raise ValueError("Expected exactly the independently pinned owner signer")


def packaged_digest(archive, required):
    path = "lib/arm64-v8a/libharw_mobile_ffi.so"
    if required:
        owners = [entry for entry in archive.infolist()
                  if entry.filename.rsplit("/", 1)[-1] in
                  ("libharw_mobile_ffi.so", "libharw_app_paired_ffi.so")]
        if (len(owners) != 1 or owners[0].filename != path
                or owners[0].compress_type != zipfile.ZIP_STORED):
            raise ValueError("Missing, ambiguous or compressed owner ELF")
    with archive.open(path) as packaged:
        return hashlib.file_digest(packaged, "sha256").hexdigest()


def record_native(mobile, library, bindings, features, output, build_source, paired=None):
    if ("paired-app-owner" in features.split(",")) != (paired is not None):
        raise ValueError("Paired owner feature and binding must agree")
    if enabled_flag("HARW_REQUIRE_OWNER"):
        require_revision(build_source, source(mobile.parent))
        if features.split(",") != expected_features():
            raise ValueError("Wrong native feature set")
    extra = {}
    if paired is not None:
        for path in (bindings, paired):
            if 'return "harw_mobile_ffi"' not in path.read_text(encoding="utf-8"):
                raise ValueError("Generated Kotlin does not load the owner library")
        extra["pairedBindingsSha256"] = digest(paired)
    write_json(output, {
        **extra,
        "source": build_source,
        "abi": "arm64-v8a",
        "cargoFeatures": features.split(","),
        "defaultCargoFeatures": True,
        "cargoLockSha256": digest(mobile / "rust/Cargo.lock"),
        "librarySha256": digest(library),
        "bindingsSha256": digest(bindings),
    })


def record_apk(mobile, apk, version, code, channel, variant, signer, build_source):
    required = enabled_flag("HARW_REQUIRE_OWNER") or variant == "release"
    initial_hash = digest(apk)
    generated = mobile / "android/app/build/generated"
    bindings = generated / "uniffi/uniffi/harw_mobile_ffi/harw_mobile_ffi.kt"
    library = generated / "jniLibs/arm64-v8a/libharw_mobile_ffi.so"
    native_record = generated / "harw-native-provenance.json"
    bindings_hash = digest(bindings)
    native = json.loads(native_record.read_text()) if native_record.is_file() else None
    paired = generated / "uniffi/uniffi/harw_app_paired_ffi/harw_app_paired_ffi.kt"
    if required:
        check_owner(mobile, native, build_source, library, bindings, paired)
    enabled = bool(native and "paired-app-owner" in native["cargoFeatures"])
    if enabled != paired.exists() or enabled != bool(native and "pairedBindingsSha256" in native):
        raise ValueError("Inconsistent paired binding evidence")
    if enabled and (digest(paired) != native["pairedBindingsSha256"]
                    or digest(mobile / "rust/Cargo.lock") != native["cargoLockSha256"]):
        raise ValueError("Stale paired generated binding or dependency lock")
    if native and (
        native["bindingsSha256"] != bindings_hash or native["librarySha256"] != digest(library)
    ):
        if enabled or required:
            raise ValueError("Stale owner library or main binding")
        native = None
    signed = subprocess.check_output([signer, "verify", "--print-certs", apk], text=True)
    signers = re.findall(r"certificate SHA-256 digest: ([0-9a-fA-F]{64})", signed)
    if not signers:
        raise ValueError("No verified APK signing certificate found")
    if required:
        check_signer(signers)
    with zipfile.ZipFile(apk) as archive:
        packaged_hash = packaged_digest(archive, required)
    if (enabled or required) and packaged_hash != native["librarySha256"]:
        raise ValueError("Packaged library differs from staged owner ELF")
    if required:
        check_owner(mobile, native, build_source, library, bindings, paired)
    if initial_hash != digest(apk):
        raise ValueError("APK changed during verification")
    write_json(apk.with_suffix(".provenance.json"), {
        **({"pairedBindingsSha256": native["pairedBindingsSha256"]} if enabled else {}),
        "source": build_source,
        "versionName": version,
        "versionCode": int(code),
        "channel": channel,
        "variant": variant,
        "apkSha256": initial_hash,
        "signerCertificateSha256": signers,
        "packagedArm64LibrarySha256": packaged_hash,
        "bindingsSha256": bindings_hash,
        "nativeBuild": native,
        "verification": {"apk": "passed", "tests": "not-run-by-release-script",
                         "ownerIdentity": "matched" if required else "unverified",
                         "offlineRelease": "unverified"},
    })


if __name__ == "__main__":
    mode, mobile, *args = sys.argv[1:]
    if mode == "source":
        print(json.dumps(source(Path(mobile).parent)))
    elif mode == "native":
        library, bindings, features, output, build_source, *extra = args
        if len(extra) > 1:
            raise ValueError("Unexpected native binding arguments")
        record_native(Path(mobile), Path(library), Path(bindings), features, Path(output),
                      json.loads(build_source), Path(extra[0]) if extra else None)
    elif mode == "apk":
        apk, version, code, channel, variant, signer, build_source = args
        record_apk(Path(mobile), Path(apk), version, code, channel, variant, signer, json.loads(build_source))
    else:
        raise SystemExit("Expected native or apk")
