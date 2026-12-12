#!/usr/bin/env python3
"""Pack the fixed x86_64 Linux compile fixture and its installed toolchain.

Run as the fixture controller with a fresh root-owned output directory and
an installed b3sum. Transfer the resulting two bundles to the worker's
private bundle directory before calling provision.py with assets.json.
"""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import tempfile


TARGET = "x86_64-unknown-linux-gnu"
GNU = "x86_64-linux-gnu"
GCC_VERSION = "14"
MIB = 1024 * 1024
SOURCE_FILES = ("Cargo.lock", "Cargo.toml", "build.rs", "src/main.rs")
SYSTEM_LIB = Path("/usr/lib") / GNU
PLATFORM_FILES = (
    "Scrt1.o", "crt1.o", "crti.o", "crtn.o", "ld-linux-x86-64.so.2",
    "libbfd-2.44-system.so", "libc.so", "libc.so.6", "libc_nonshared.a",
    "libctf.so.0", "libdl.a", "libdl.so.2", "libgcc_s.so.1",
    "libjansson.so.4", "libm.so", "libm.so.6", "libmvec.so.1",
    "libpthread.a", "libpthread.so.0", "librt.a", "librt.so.1",
    "libsframe.so.1", "libutil.a", "libz.so.1", "libzstd.so.1",
)


def protected_directory(path):
    resolved = path.resolve(strict=True)
    if path != resolved:
        raise ValueError(f"expected a canonical directory: {path}")
    for ancestor in (path, *path.parents):
        meta = ancestor.stat()
        if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != 0 or meta.st_mode & 0o022:
            raise ValueError(f"unprotected directory: {ancestor}")
    return path


@contextmanager
def checked_file(path, executable=False):
    protected_directory(path.parent)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    with os.fdopen(fd, "rb", buffering=0) as stream:
        meta = os.fstat(fd)
        if (
            not stat.S_ISREG(meta.st_mode)
            or meta.st_uid != 0
            or meta.st_nlink != 1
            or meta.st_mode & 0o7022
        ):
            raise ValueError(f"unprotected input file: {path}")
        if executable and (not meta.st_mode & 0o100 or stream.read(4) != b"\x7fELF"):
            raise ValueError(f"expected an installed ELF executable: {path}")
        stream.seek(0)
        yield stream, meta
        after = os.fstat(fd)
        if signature(meta) != signature(after) or signature(meta) != signature(path.lstat()):
            raise ValueError(f"input file changed: {path}")


def signature(meta):
    return meta.st_dev, meta.st_ino, meta.st_size, meta.st_ctime_ns, meta.st_mode


def digest(b3sum, stream):
    result = subprocess.run(
        [b3sum, "-"], stdin=stream, stdout=subprocess.PIPE,
        check=True, timeout=120, env={"LANG": "C"},
    ).stdout
    match = re.fullmatch(rb"([0-9a-f]{64})[ \t]+-\n", result)
    if match is None:
        raise ValueError("unrecognized output from installed b3sum")
    return match[1].decode("ascii")


def pack(output, b3sum, role, files, budget):
    if not 0 < len(files) <= 20_000:
        raise ValueError("fixture bundle exceeds its file limit")
    rows = []
    identities = []
    size = 0
    for name, path, executable in sorted(files):
        with checked_file(path, executable) as (stream, meta):
            size += meta.st_size
            if size > budget:
                raise ValueError(f"{role} bundle exceeds its byte limit")
            rows.append({
                "path": name,
                "mode": "executable" if executable else "data",
                "bytes": meta.st_size,
                "digest": digest(b3sum, stream),
            })
            identities.append((path, executable, signature(meta)))

    manifest = json.dumps(
        {"version": 1, "role": role, "files": rows}, separators=(",", ":"), ensure_ascii=False,
    ).encode()
    header = b"HARW-COMPILE-BUNDLE\0" + struct.pack(">I", len(manifest))
    if len(header) + len(manifest) + size > budget:
        raise ValueError(f"{role} bundle header exceeds the remaining byte limit")
    with tempfile.NamedTemporaryFile(dir=output, prefix=".bundle-") as bundle:
        bundle.write(header)
        bundle.write(manifest)
        for path, executable, expected in identities:
            with checked_file(path, executable) as (stream, meta):
                if signature(meta) != expected:
                    raise ValueError(f"file changed since its manifest entry: {path}")
                shutil.copyfileobj(stream, bundle, MIB)
        bundle.flush()
        os.fsync(bundle.fileno())
        bundle.seek(0)
        pin = digest(b3sum, bundle)
        os.link(bundle.name, output / f"{role}-{pin}", follow_symlinks=False)
    return pin


def toolchain_files(rust):
    sysroot = Path("lib/rustlib") / TARGET
    rust_lld = rust / sysroot / "bin/rust-lld"
    libgcc = Path("/usr/lib/gcc") / GNU / GCC_VERSION
    libexec = Path("/usr/libexec/gcc") / GNU / GCC_VERSION
    gcc = Path("/usr/bin") / f"{GNU}-gcc-{GCC_VERSION}"
    files = [
        ("bin/cargo", rust / "bin/cargo", True),
        ("bin/rustc", rust / "bin/rustc", True),
        ("bin/cc", gcc, True),
        ("bin/as", Path("/usr/bin") / f"{GNU}-as", True),
        ("bin/ld", Path("/usr/bin") / f"{GNU}-ld.bfd", True),
        ("bin/ld.lld", rust_lld, True),
        ("bin/collect2", libexec / "collect2", True),
        ((sysroot / "bin/rust-lld").as_posix(), rust_lld, True),
    ]
    for name in ("collect2", "lto-wrapper", "liblto_plugin.so"):
        files.append((f"lib/gcc/{GNU}/{GCC_VERSION}/{name}", libexec / name, name != "liblto_plugin.so"))
    for name in ("crtbegin.o", "crtbeginS.o", "crtend.o", "crtendS.o", "libgcc.a", "libgcc_eh.a", "libgcc_s.so"):
        files.append((f"lib/gcc/{GNU}/{GCC_VERSION}/{name}", libgcc / name, False))
    libraries = rust / sysroot / "lib"
    std = [path for path in libraries.iterdir() if path.suffix in (".rlib", ".rmeta", ".so")]
    if not any(path.suffix == ".rmeta" for path in std):
        raise ValueError("the installed target sysroot lacks the required Rust metadata")
    drivers = list((rust / "lib").glob("librustc_driver-*.so"))
    llvm = list((rust / "lib").glob("libLLVM.so.*-rust-*-stable"))
    if len(drivers) != 1 or len(llvm) != 1:
        raise ValueError("expected the installed rustc driver and its pinned LLVM library")
    for path in std + drivers + llvm:
        files.append((path.relative_to(rust).as_posix(), path, False))
    return files


def pin_file(b3sum, path, executable=False):
    canonical = path.resolve(strict=True)
    with checked_file(canonical, executable) as (stream, meta):
        if not 0 < meta.st_size <= 64 * MIB:
            raise ValueError(f"fixture platform input exceeds its byte limit: {canonical}")
        return {"path": str(canonical), "digest": digest(b3sum, stream)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("rust", "b3sum", "bwrap", "trampoline", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    if os.geteuid() != 0 or os.uname().machine != "x86_64":
        raise ValueError("this fixture toolchain is installed on x86_64 Linux")
    output = protected_directory(args.output)
    if stat.S_IMODE(output.stat().st_mode) != 0o700 or any(output.iterdir()):
        raise ValueError("expected a fresh private output directory")
    rust = protected_directory(args.rust)
    b3sum = args.b3sum.resolve(strict=True)
    with checked_file(b3sum, executable=True):
        pass
    platform_paths = sorted({(SYSTEM_LIB / name).resolve(strict=True) for name in PLATFORM_FILES})
    platform = [pin_file(b3sum, path) for path in platform_paths]
    bwrap = pin_file(b3sum, args.bwrap, executable=True)
    trampoline = pin_file(b3sum, args.trampoline, executable=True)
    source = Path(__file__).resolve().parent
    assets = {
        "source": pack(output, b3sum, "source", [(name, source / name, False) for name in SOURCE_FILES], 4 * MIB),
        "toolchain": pack(output, b3sum, "toolchain", toolchain_files(rust), 1024 * MIB),
        "dependencies": None,
        "target": TARGET,
        "platform": platform,
        "bwrap": bwrap,
        "trampoline": trampoline,
    }
    with (output / "assets.json").open("x", encoding="utf-8") as file:
        json.dump(assets, file, indent=2)
        file.write("\n")
        file.flush()
        os.fchmod(file.fileno(), 0o444)
        os.fsync(file.fileno())
    directory = os.open(output, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


if __name__ == "__main__":
    main()
