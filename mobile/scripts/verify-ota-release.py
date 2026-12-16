#!/usr/bin/env python3
"""Verify one already-built signed Beta release against trusted local build evidence.

Run from the clean release checkout. Retained OTA manifests and their APKs
must be the trusted current Stable and Beta predecessors. For release evidence,
provide both version codes observed independently on the channels immediately
before publication. Omitting both runs an offline preflight against retained
files only. This cannot establish public feed freshness, delivery or device
upgrade success. It does not sign, build, install or publish.
"""
import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import struct
import subprocess
import tempfile
from urllib.parse import urlsplit
import zipfile


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
PACKAGE = "dev.harw.mobile"
ABI = "arm64-v8a"
NATIVE_ENTRY = f"lib/{ABI}/libharw_mobile_ffi.so"
JNA_ENTRY = f"lib/{ABI}/libjnidispatch.so"
BINDING = "uniffi/uniffi/harw_mobile_ffi/harw_mobile_ffi.kt"
LOCKFILE = "mobile/rust/Cargo.lock"
GRADLE = "mobile/android/app/build.gradle.kts"
MAX_JSON_BYTES = 64 * 1024
MAX_APK_BYTES = 1024 * 1024 * 1024
MAX_LIBRARY_BYTES = 512 * 1024 * 1024
PUBLIC_BETA_FLOOR = 74
EXPECTED_FEATURES = {
    "local-llama", "android-vpn", "fleet-hub-publisher", "vault-uia-chat",
}

# Share the existing release verifier's strict signer counting and badging
# parser. Loading without __main__ does not run the GitHub admission path.
inspect_apk = runpy.run_path(str(HERE / "admit-release-apk"))["inspect_apk"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def command(*args):
    try:
        result = subprocess.run(args, capture_output=True, check=False, timeout=120)
    except subprocess.TimeoutExpired as error:
        raise ValueError(f"{Path(args[0]).name} verification stopped") from error
    require(result.returncode == 0, f"{Path(args[0]).name} verification failed")
    return result.stdout


def exact_field(text, pattern, label):
    values = re.findall(pattern, text, re.M)
    require(len(values) == 1, f"cannot verify a single source {label}")
    return values[0]


def check_checkout(repo, commit):
    require(re.fullmatch(r"[a-f0-9]{40}", commit) is not None, "expected full source commit")
    require(
        command("git", "-C", repo, "rev-parse", "HEAD").strip() == commit.encode(),
        "checkout differs from the requested source commit",
    )
    require(
        not command("git", "-C", repo, "status", "--porcelain", "--untracked-files=normal"),
        "source checkout is dirty",
    )
    gradle = command("git", "-C", repo, "show", f"{commit}:{GRADLE}").decode()
    version = exact_field(gradle, r'^\s*versionName\s*=\s*"([^"]+)"\s*$', "versionName")
    code = int(exact_field(gradle, r"^\s*versionCode\s*=\s*([1-9][0-9]*)\s*$", "versionCode"))
    ndk = exact_field(gradle, r'^\s*ndkVersion\s*=\s*"([0-9.]+)"\s*$', "NDK version")
    locked = command("git", "-C", repo, "show", f"{commit}:{LOCKFILE}")
    lock_hash = hashlib.sha256(locked).hexdigest()
    require(digest(repo / LOCKFILE) == lock_hash, "worktree Cargo.lock differs from committed bytes")
    return version, code, ndk, lock_hash


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def read_json_record(path):
    require(not path.is_symlink() and path.is_file(), "missing regular verification record")
    with path.open("rb") as stream:
        data = stream.read(MAX_JSON_BYTES + 1)
    require(len(data) <= MAX_JSON_BYTES, "verification record exceeds its byte limit")

    def unique_fields(pairs):
        record = {}
        for key, value in pairs:
            require(key not in record, "duplicate verification record key")
            record[key] = value
        return record

    record = json.loads(data, object_pairs_hook=unique_fields)
    require(isinstance(record, dict), "invalid verification record")
    return record, hashlib.sha256(data).hexdigest()


def read_json(path):
    return read_json_record(path)[0]


def check_apk_file(path):
    require(not path.is_symlink() and path.is_file(), "expected a regular APK file")
    require(0 < path.stat().st_size <= MAX_APK_BYTES, "invalid staged APK size")


@dataclass(frozen=True)
class Predecessor:
    code: int
    signer: str
    manifest: Path
    manifest_sha256: str
    apk: Path
    apk_sha256: str

    def recheck(self):
        check_apk_file(self.apk)
        require(digest(self.apk) == self.apk_sha256, "predecessor APK changed during verification")
        require(
            read_json_record(self.manifest)[1] == self.manifest_sha256,
            "predecessor manifest changed during verification",
        )


def retained_predecessor(root, channel):
    manifest_name, prefix = {
        "stable": ("latest.json", "harw"),
        "beta": ("latest-beta.json", "harw-beta"),
    }[channel]
    manifest_path = root / manifest_name
    manifest, manifest_hash = read_json_record(manifest_path)
    code = manifest.get("versionCode")
    require(type(code) is int and code > 0, "invalid predecessor versionCode")
    require(manifest.get("channel") == channel, "predecessor channel mismatch")
    name = f"{prefix}-{code}.apk"
    url_text = manifest.get("apkUrl")
    require(isinstance(url_text, str), "invalid predecessor APK URL")
    url = urlsplit(url_text)
    require(
        (url.scheme, url.netloc, url.path, url.query, url.fragment)
        == ("https", "upd.harw.dev", f"/apk/{name}", "", ""),
        "unexpected predecessor APK URL",
    )
    apk = root / "apk" / name
    check_apk_file(apk)
    require(digest(apk) == manifest.get("sha256"), "predecessor APK hash differs from manifest")
    require(apk.stat().st_size == manifest.get("size"), "predecessor APK size differs from manifest")
    package, version, apk_code, signer = inspect_apk(apk)
    require(
        (package, version, apk_code) == (PACKAGE, manifest.get("versionName"), str(code)),
        "predecessor APK identity differs from manifest",
    )
    return Predecessor(code, signer, manifest_path, manifest_hash, apk, manifest["sha256"])


def check_arm64(header):
    require(
        len(header) == 64
        and header[:7] == b"\x7fELF\x02\x01\x01"
        and struct.unpack_from("<HHI", header, 16) == (3, 183, 1),
        "native library is not an ARM64 ELF shared object",
    )


def packaged_library_digest(apk):
    with zipfile.ZipFile(apk) as archive:
        entries = archive.namelist()
        require(len(entries) == len(set(entries)), "APK contains duplicate entries")
        require(NATIVE_ENTRY in entries and JNA_ENTRY in entries, "mandatory APK native bridge is missing")
        for entry in archive.infolist():
            if not entry.filename.startswith("lib/") or entry.is_dir():
                continue
            require(
                entry.filename.startswith(f"lib/{ABI}/") and entry.filename.endswith(".so"),
                "unexpected native APK architecture or entry",
            )
            require(64 <= entry.file_size <= MAX_LIBRARY_BYTES, "APK native library has invalid size")
            with archive.open(entry) as library:
                check_arm64(library.read(64))
        with archive.open(NATIVE_ENTRY) as library:
            return hashlib.file_digest(library, "sha256").hexdigest()


def android_sdk():
    return Path(
        os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT")
        or Path.home() / "Android/Sdk"
    )


def check_release_manifest(apk):
    tools = android_sdk() / "build-tools" / os.environ.get("MOBILE_BUILD_TOOLS", "37.0.0")
    badging = command(tools / "aapt", "dump", "badging", apk).decode()
    require(
        re.search(r"^application-debuggable(?: |$)", badging, re.M) is None,
        "debuggable APK cannot be admitted as a release",
    )


def stripped_digest(library, ndk_version):
    sdk = android_sdk()
    ndk = Path(os.environ.get("ANDROID_NDK_HOME") or sdk / "ndk" / ndk_version)
    properties = (ndk / "source.properties").read_text()
    actual_ndk_version = exact_field(properties, r"^\s*Pkg\.Revision\s*=\s*([0-9.]+)\s*$", "NDK")
    require(actual_ndk_version == ndk_version, "strip tool is not from the source-pinned NDK")
    strips = list(ndk.glob("toolchains/llvm/prebuilt/*/bin/llvm-strip"))
    require(len(strips) == 1 and os.access(strips[0], os.X_OK), "cannot prove a unique NDK llvm-strip")
    with tempfile.TemporaryDirectory(prefix="harw-apk-strip-") as work:
        result = Path(work) / library.name
        command(strips[0], "--strip-unneeded", "-o", result, library)
        return digest(result)


def same_clean_source(source, commit):
    return (
        isinstance(source, dict) and set(source) == {"commit", "dirty"}
        and source["commit"] == commit and source["dirty"] is False
    )


def verify_release(
    repo, apk, ota_root, commit, *, previous_stable_version_code=None, previous_beta_version_code=None,
):
    pins = (previous_stable_version_code, previous_beta_version_code)
    pinned = any(pin is not None for pin in pins)
    if pinned:
        require(
            all(type(pin) is int and pin > 0 for pin in pins),
            "provide both previous Stable and Beta version codes as positive integers",
        )
    version, code, ndk, lock_hash = check_checkout(repo, commit)
    check_apk_file(apk)
    apk_hash = digest(apk)
    package, actual_version, actual_code, signer = inspect_apk(apk)
    require((package, actual_version, actual_code) == (PACKAGE, version, str(code)), "APK differs from committed package version")
    stable = retained_predecessor(ota_root, "stable")
    beta = retained_predecessor(ota_root, "beta")
    if pinned:
        require(stable.code == previous_stable_version_code, "retained Stable differs from pre-publication versionCode")
        require(beta.code == previous_beta_version_code, "retained Beta differs from pre-publication versionCode")
    require(beta.code >= PUBLIC_BETA_FLOOR, "retained Beta predecessor is older than the public Beta floor")
    require(code > max(stable.code, beta.code), "Beta versionCode must exceed both channels")
    require(signer == stable.signer == beta.signer, "APK breaks the Stable/Beta signing chain")
    check_release_manifest(apk)

    generated = repo / "mobile/android/app/build/generated"
    library = generated / "jniLibs" / ABI / "libharw_mobile_ffi.so"
    bindings_hash = digest(generated / BINDING)
    library_hash = digest(library)
    native = read_json(generated / "harw-native-provenance.json")
    provenance = read_json(apk.with_suffix(".provenance.json"))
    require(
        same_clean_source(native.get("source"), commit)
        and same_clean_source(provenance.get("source"), commit),
        "native and APK provenance must identify the exact clean source commit",
    )
    require(native.get("abi") == ABI, "native provenance has wrong ABI")
    features = native.get("cargoFeatures")
    require(
        isinstance(features, list) and len(features) == len(EXPECTED_FEATURES)
        and all(isinstance(feature, str) for feature in features)
        and set(features) == EXPECTED_FEATURES and native.get("defaultCargoFeatures") is True,
        "native provenance lacks the full release feature set",
    )
    require(native.get("cargoLockSha256") == lock_hash, "native provenance lock hash differs from committed Cargo.lock")
    require(native.get("librarySha256") == library_hash, "generated native library differs from provenance")
    require(native.get("bindingsSha256") == bindings_hash, "generated UniFFI bindings differ from native provenance")
    require(
        provenance.get("versionName") == version
        and type(provenance.get("versionCode")) is int and provenance["versionCode"] == code
        and provenance.get("channel") == "beta" and provenance.get("variant") == "release",
        "expected Beta release provenance with exact committed version",
    )
    require(
        provenance.get("apkSha256") == apk_hash and provenance.get("nativeBuild") == native
        and provenance.get("bindingsSha256") == bindings_hash,
        "APK provenance differs from the artifact or generated native evidence",
    )
    signers = provenance.get("signerCertificateSha256")
    require(
        isinstance(signers, list) and bool(signers)
        and all(isinstance(certificate, str) and certificate.lower() == signer for certificate in signers),
        "APK signing certificate differs from provenance",
    )

    with library.open("rb") as generated_library:
        check_arm64(generated_library.read(64))
    embedded_hash = packaged_library_digest(apk)
    require(
        provenance.get("packagedArm64LibrarySha256") == embedded_hash,
        "embedded ARM64 library differs from APK provenance",
    )
    packaging = "identical"
    if embedded_hash != library_hash:
        require(
            embedded_hash == stripped_digest(library, ndk),
            "packaged library differs from the exact NDK strip-unneeded result",
        )
        packaging = "ndk-strip-unneeded"

    # Existing packaging gate checks 16 KiB ZIP/ELF alignment and the Local
    # Assistant, Library, and PIN bridge in the packaged library itself.
    command("bash", repo / "mobile/scripts/verify-apk", "--require-local-uia", apk)
    require(digest(apk) == apk_hash, "APK changed during verification")
    require(
        digest(library) == library_hash and digest(generated / BINDING) == bindings_hash,
        "generated bridge changed during verification",
    )
    require(check_checkout(repo, commit) == (version, code, ndk, lock_hash), "source changed during verification")
    stable.recheck()
    beta.recheck()
    return {
        "sourceCommit": commit,
        "versionName": version,
        "versionCode": code,
        "apkSha256": apk_hash,
        "abi": ABI,
        "nativePackaging": packaging,
        "predecessorEvidence": "matched-prepublication-codes" if pinned else "retained-only",
        "previousStableVersionCode": stable.code,
        "previousBetaVersionCode": beta.code,
        "previousStableManifestSha256": stable.manifest_sha256,
        "previousBetaManifestSha256": beta.manifest_sha256,
        "previousStableApkSha256": stable.apk_sha256,
        "previousBetaApkSha256": beta.apk_sha256,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apk", type=Path, required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--ota-root", type=Path, default=Path(os.environ.get("HARW_UPD_ROOT") or Path.home() / "harw-updates"))
    parser.add_argument(
        "--previous-stable-version-code", type=int,
        help="Stable versionCode observed before publication, required with the Beta pin",
    )
    parser.add_argument(
        "--previous-beta-version-code", type=int,
        help="Beta versionCode observed before publication, required with the Stable pin",
    )
    args = parser.parse_args()
    try:
        evidence = verify_release(
            REPO, args.apk.absolute(), args.ota_root.absolute(), args.commit,
            previous_stable_version_code=args.previous_stable_version_code,
            previous_beta_version_code=args.previous_beta_version_code,
        )
    except (OSError, ValueError, zipfile.BadZipFile) as error:
        # Filesystem exception text can include private local paths; avoid
        # printing it. Deliberate validation errors carry safe field labels.
        message = str(error) if isinstance(error, ValueError) and not isinstance(error, UnicodeError) else "unreadable verification input"
        parser.exit(1, f"OTA APK refused: {message}\n")
    print(json.dumps(evidence, sort_keys=True))


if __name__ == "__main__":
    main()
