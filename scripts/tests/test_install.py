"""End-to-end checks for the public installer (mirror binary and ZIP-to-source), without a Rust build."""

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
import zipfile


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"
MANIFEST = Path(__file__).resolve().parents[1] / "release-manifest.sh"


class SourceInstallTests(unittest.TestCase):
    def test_source_install_selects_only_requested_linux_onion_launchers(self):
        terminal = "harw-terminal-launcher"
        command = "harw-operator-command-launcher"
        cases = (
            ("Linux", "GNU/Linux", "onion", ()),
            ("Linux", "GNU/Linux", "onion-terminal", (terminal,)),
            ("Linux", "GNU/Linux", "onion-operator-command", (command,)),
            ("Linux", "GNU/Linux", "onion-terminal onion-operator-command", (terminal, command)),
            ("Linux", "GNU/Linux", "onion-terminal,onion-operator-command", (terminal, command)),
            ("Linux", "Android", "onion-terminal onion-operator-command", ()),
            ("Darwin", "Darwin", "onion-terminal onion-operator-command", ()),
        )
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.executable(root / "uname", """#!/bin/sh
case "$1" in
  -s) printf '%s\\n' "$HARW_TEST_SYSTEM" ;;
  -o) printf '%s\\n' "$HARW_TEST_OS" ;;
  *) exit 1 ;;
esac
""")
            for system, os_name, features, expected in cases:
                with self.subTest(system=system, os_name=os_name, features=features):
                    result = subprocess.run(
                        [
                            "make", "--dry-run", "install", "CARGO=false",
                            f"HARW_FEATURES={features}", "HARW_HOST_TARGET=fixture-target",
                            "HARW_VERSION=0.0.0", f"BINDIR={root}/bin",
                        ],
                        cwd=INSTALLER.parent.parent,
                        env=dict(os.environ, PATH=f"{root}:/usr/bin:/bin",
                                 HARW_TEST_SYSTEM=system, HARW_TEST_OS=os_name),
                        capture_output=True, text=True, timeout=15,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    for binary in (terminal, command):
                        self.assertEqual(f"--bin {binary}" in result.stdout, binary in expected)
                        self.assertEqual(f"target/release/{binary}" in result.stdout, binary in expected)
                    if expected:
                        launchers = " ".join(f"target/release/{binary}" for binary in expected)
                        self.assertIn(f'install -m 755 {launchers} "{root}/bin/"', result.stdout)
                    self.assertNotIn("systemctl", result.stdout)

            uninstall = subprocess.run(
                ["make", "--dry-run", "uninstall", f"BINDIR={root}/bin"],
                cwd=INSTALLER.parent.parent,
                env=dict(os.environ, PATH=f"{root}:/usr/bin:/bin",
                         HARW_TEST_SYSTEM="Linux", HARW_TEST_OS="GNU/Linux"),
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(uninstall.returncode, 0, uninstall.stderr)
            self.assertIn(f'rm -f "{root}/bin/{terminal}" "{root}/bin/{command}"', uninstall.stdout)

    def test_make_install_uses_native_cargo_only_on_termux(self):
        installer = INSTALLER.read_text()
        self.assertIn(
            'make install CARGO="${PREFIX}/bin/cargo" BINDIR="$install_dir"',
            installer,
        )
        self.assertIn(
            'make install BINDIR="$install_dir"',
            installer,
        )
        self.assertIn('export PATH="$termux_bin:$HOME/.cargo/bin:$PATH"', installer)

    def test_piped_install_downloads_zip_and_keeps_source_for_make(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            home, mocks = root / "home", root / "mocks"
            home.mkdir()
            mocks.mkdir()
            (home / ".bashrc").write_text("# existing config\n")
            archive = root / "Harwness-main.zip"
            with zipfile.ZipFile(archive, "w") as z:
                z.writestr("Harwness-main/Cargo.toml", '[workspace]\n')
                z.writestr("Harwness-main/Makefile", 'install:\n\t@true\n')

            self.executable(mocks / "curl", """#!/bin/sh
printf '%s\\n' "$*" >> "$HARW_TEST_URLS"
for arg do
  if [ "$prev" = -o ]; then output=$arg; fi
  prev=$arg
done
case "$*" in
  *Harwness-main.zip*) printf 'zip\\n' >> "$HARW_TEST_EVENTS"; cp "$HARW_TEST_ARCHIVE" "$output" ;;
  *sh.rustup.rs*) cat > "$output" <<'RUSTUP'
#!/bin/sh
printf 'rustup\\n' >> "$HARW_TEST_EVENTS"
printf '%s\\n' "$*" >> "$HARW_TEST_RUSTUP"
mkdir -p "$HOME/.cargo/bin"
for name in cargo rustc rustup; do
  printf '#!/bin/sh\\nexit 0\\n' > "$HOME/.cargo/bin/$name"
  chmod +x "$HOME/.cargo/bin/$name"
done
RUSTUP
    ;;
  *) exit 1 ;;
esac
""")
            self.executable(mocks / "pkg-config", "#!/bin/sh\nexit 0\n")
            self.executable(mocks / "cmake", "#!/bin/sh\nexit 0\n")
            self.executable(mocks / "git", "#!/bin/sh\nexit 0\n")
            self.executable(mocks / "cc", "#!/bin/sh\nexit 0\n")
            self.executable(mocks / "bwrap", "#!/bin/sh\nexit 0\n")
            self.executable(mocks / "prlimit", "#!/bin/sh\nexit 0\n")
            self.executable(
                mocks / "unzip",
                '#!/bin/sh\nprintf "unzip\\n" >> "$HARW_TEST_EVENTS"\n'
                f'exec "{shutil.which("unzip")}" "$@"\n',
            )
            self.executable(mocks / "make", """#!/bin/sh
printf 'make\\n' >> "$HARW_TEST_EVENTS"
printf '%s|%s\\n' "$PWD" "$*" >> "$HARW_TEST_MAKE"
mkdir -p "$HARW_INSTALL_DIR"
printf '#!/bin/sh\\necho harw-test\\n' > "$HARW_INSTALL_DIR/harw"
chmod +x "$HARW_INSTALL_DIR/harw"
""")
            env = dict(
                os.environ,
                HOME=str(home),
                PATH=f"{mocks}:/usr/bin:/bin",
                HARW_INSTALL_DIR=str(home / ".local/bin"),
                HARW_SOURCES_DIR=str(home / "sources"),
                HARW_TEST_ARCHIVE=str(archive),
                HARW_TEST_URLS=str(root / "urls"),
                HARW_TEST_EVENTS=str(root / "events"),
                HARW_TEST_RUSTUP=str(root / "rustup"),
                HARW_TEST_MAKE=str(root / "make"),
                HARW_BASE_URL="https://mirror.example/harw",
            )
            result = subprocess.run(
                ["bash"], input=INSTALLER.read_text(), env=env,
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("https://mirror.example/harw/Harwness-main.zip", (root / "urls").read_text())
            self.assertIn("-y --default-toolchain stable --profile default", (root / "rustup").read_text())
            self.assertEqual((root / "events").read_text().splitlines(), ["zip", "unzip", "rustup", "make"])
            source, args = (root / "make").read_text().strip().split("|")
            self.assertEqual(args, f"install BINDIR={home / '.local/bin'}")
            self.assertTrue((Path(source) / "Cargo.toml").is_file())
            self.assertTrue((Path(source) / "Makefile").is_file())
            self.assertIn("added by harw installer", (home / ".bashrc").read_text())

    @staticmethod
    def executable(path, content):
        path.write_text(content)
        path.chmod(0o755)


# Serves files below $HARW_TEST_MIRROR for URLs under https://mirror.example/harw/
# and fails like `curl -f` on a 404 for everything else.
MIRROR_CURL = """#!/bin/sh
printf '%s\\n' "$*" >> "$HARW_TEST_URLS"
for arg do
  if [ "$prev" = -o ]; then output=$arg; fi
  case "$arg" in https://*) url=$arg ;; esac
  prev=$arg
done
case "$url" in
  https://mirror.example/harw/*)
    file="$HARW_TEST_MIRROR/${url#https://mirror.example/harw/}"
    [ -f "$file" ] || exit 22
    cp "$file" "$output" ;;
  *) exit 22 ;;
esac
"""


class MirrorBinaryInstallTests(unittest.TestCase):
    TAG = "v0.10.0"
    # Release layout of scripts/package-release.sh; the first three entries
    # also model older releases without either optional Linux helper.
    BINARIES = ("harw", "killer", "harw-agent-runner", "harw-job-exec", "harw-cloud-files")
    LAUNCHERS = ("harw-terminal-launcher", "harw-operator-command-launcher")

    def test_binary_flag_installs_mirror_release_on_x86_64(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"])
            result, urls = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"{self.TAG}/harw-{self.TAG}-x86_64-unknown-linux-gnu.tar.gz", urls)
            self.assertNotIn("Harwness-main.zip", urls)
            self.assertNotIn("github.com", urls)
            for binary in self.BINARIES:
                self.assertTrue((root / "home/.local/bin" / binary).is_file(), binary)
            self.assertIn("harw-test x86_64-unknown-linux-gnu", result.stdout)

    def test_binary_flag_installs_an_older_release_without_the_trampoline(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], with_trampoline=False)
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            for binary in self.BINARIES[:3]:
                self.assertTrue((root / "home/.local/bin" / binary).is_file(), binary)
            self.assertFalse((root / "home/.local/bin/harw-job-exec").exists())
            self.assertIn("has no harw-job-exec", result.stdout + result.stderr)

    def test_binary_flag_accepts_older_release_without_cloud_files_helper(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], with_cloud_files=False)
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((root / "home/.local/bin/harw-job-exec").is_file())
            self.assertFalse((root / "home/.local/bin/harw-cloud-files").exists())
            self.assertIn("has no harw-cloud-files", result.stdout + result.stderr)

    def test_product_installs_both_launchers(self):
        self.TAG = "v0.11.0"
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], layout="1 linux-product")
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            for name in self.LAUNCHERS:
                self.assertEqual((root / "home/.local/bin" / name).stat().st_mode & 0o7777, 0o755)

    def test_cutover_does_not_accept_missing_or_damaged_product_layout(self):
        self.TAG = "v0.11.0"
        for layout, missing in [
            (None, None),
            ("2 linux-product", None),
            ("1 linux-product", self.LAUNCHERS[0]),
            ("1 linux-product", self.LAUNCHERS[1]),
            ("1 linux-minimal", "harw-cloud-files"),
        ]:
            with self.subTest(layout=layout, missing=missing), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                self.publish(root, ["x86_64-unknown-linux-gnu"], layout=layout, missing=missing)
                dest = root / "home/.local/bin"
                dest.mkdir(parents=True)
                (dest / "harw").write_bytes(b"previous")
                result, _ = self.run_installer(root, "x86_64", "--binary")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(missing or "release-layout", result.stderr)
                self.assertEqual((dest / "harw").read_bytes(), b"previous")
                self.assertEqual({p.name for p in dest.iterdir()}, {"harw"})

    def test_new_minimal_layout_and_existing_0_10_layout(self):
        for tag, layout in [("v0.11.0", "1 linux-minimal"), ("v0.10.0", None)]:
            with self.subTest(tag=tag), tempfile.TemporaryDirectory() as temp:
                self.TAG = tag
                root = Path(temp)
                self.publish(root, ["x86_64-unknown-linux-gnu"], layout=layout)
                result, _ = self.run_installer(root, "x86_64", "--binary")
                self.assertEqual(result.returncode, 0, result.stderr)
                for name in self.LAUNCHERS:
                    self.assertFalse((root / "home/.local/bin" / name).exists())

    def test_binary_flag_selects_the_aarch64_tarball(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"])
            result, urls = self.run_installer(root, "aarch64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"harw-{self.TAG}-aarch64-unknown-linux-gnu.tar.gz", urls)
            self.assertNotIn("x86_64-unknown-linux-gnu.tar.gz", urls)
            self.assertIn("harw-test aarch64-unknown-linux-gnu", result.stdout)

    def test_default_builds_from_source_even_when_a_release_exists(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], source=True)
            result, urls = self.run_installer(root, "x86_64")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"{self.TAG}/harwness-0.10.0-source.tar.gz", urls)
            self.assertNotIn("x86_64-unknown-linux-gnu.tar.gz", urls)
            self.assertTrue((root / "make").exists())
            self.assertIn("harw-test source", result.stdout)

    def test_default_without_any_source_archive_fails_clearly(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"])
            result, urls = self.run_installer(root, "x86_64")
            # Neither a source tarball nor the zip is published: a clear
            # message, not a bare curl error, and no binary fallback.
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Harwness-main.zip", urls)
            self.assertNotIn("x86_64-unknown-linux-gnu.tar.gz", urls)
            self.assertIn("no source archive published there", result.stderr)

    def test_binary_flag_refuses_a_system_without_glibc(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"])
            result, urls = self.run_installer(root, "x86_64", "--binary", glibc=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("without glibc", result.stderr)
            self.assertNotIn(".tar.gz", urls)
            self.assertFalse((root / "home/.local/bin/harw").exists())

    def test_release_that_cannot_run_keeps_the_old_installation(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], runnable=False)
            old = root / "home/.local/bin/harw"
            old.parent.mkdir(parents=True)
            old.write_text("#!/bin/sh\necho harw-old\n")
            old.chmod(0o755)
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not run on this system; nothing installed", result.stderr)
            self.assertEqual(old.read_text(), "#!/bin/sh\necho harw-old\n")
            self.assertFalse((root / "home/.local/bin/killer").exists())

    def test_binary_install_on_a_fresh_home_sets_up_path(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"])
            (root / "home").mkdir()
            (root / "home/.bashrc").write_text("# existing config\n")
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("added by harw installer", (root / "home/.bashrc").read_text())

    def test_source_path_prefers_the_versioned_source_tarball(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], source=True)
            (root / "mirror/Harwness-main.zip").write_bytes(b"not used")
            result, urls = self.run_installer(root, "aarch64")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"{self.TAG}/harwness-0.10.0-source.tar.gz", urls)
            self.assertNotIn("Harwness-main.zip", urls)
            source, args = (root / "make").read_text().strip().split("|")
            self.assertEqual(args, f"install BINDIR={root / 'home/.local/bin'}")
            self.assertTrue((Path(source) / "Cargo.toml").is_file())
            self.assertIn("harw-test source", result.stdout)

    def test_tampered_source_tarball_installs_nothing(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], source=True)
            tarball = root / "mirror" / self.TAG / "harwness-0.10.0-source.tar.gz"
            tarball.write_bytes(tarball.read_bytes() + b"tampered")
            result, _ = self.run_installer(root, "aarch64")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("checksum of harwness-0.10.0-source.tar.gz", result.stderr)
            self.assertFalse((root / "make").exists())

    def test_mirror_version_json_names_the_tag_without_latest(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"], source=True, manifest=True)
            manifest = json.loads((root / "mirror/version.json").read_text())
            self.assertEqual(manifest["tag"], self.TAG)
            self.assertEqual(manifest["version"], "0.10.0")
            self.assertEqual(
                manifest["targets"]["x86_64-unknown-linux-gnu"]["file"],
                f"{self.TAG}/harw-{self.TAG}-x86_64-unknown-linux-gnu.tar.gz",
            )
            self.assertEqual(manifest["source"]["file"], f"{self.TAG}/harwness-0.10.0-source.tar.gz")
            result, urls = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("mirror.example/harw/version.json", urls)
            self.assertNotIn("mirror.example/harw/latest", urls)
            self.assertIn("harw-test x86_64-unknown-linux-gnu", result.stdout)

    def test_install_seeds_local_version_json_once(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"])
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            record = root / "home/.harw/version.json"
            info = json.loads(record.read_text())
            self.assertEqual(info["latest_version"], "0.10.0")
            self.assertIsNone(info["dismissed_version"])
            self.assertRegex(info["last_checked_at"], r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
            # A later install keeps an existing record (it may hold a dismissal).
            record.write_text('{"latest_version":"0.10.0","last_checked_at":"2026-01-01T00:00:00Z","dismissed_version":"0.10.0"}\n')
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(record.read_text())["dismissed_version"], "0.10.0")

    def test_binary_flag_without_latest_fails_clearly(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "mirror").mkdir()
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("missing https://mirror.example/harw/latest", result.stderr)

    def test_checksum_mismatch_installs_nothing(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.publish(root, ["x86_64-unknown-linux-gnu"])
            tarball = root / "mirror" / self.TAG / f"harw-{self.TAG}-x86_64-unknown-linux-gnu.tar.gz"
            tarball.write_bytes(tarball.read_bytes() + b"tampered")
            result, _ = self.run_installer(root, "x86_64", "--binary")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("checksum", result.stderr)
            self.assertFalse((root / "home/.local/bin/harw").exists())

    def publish(self, root, targets, source=False, manifest=False, runnable=True,
                with_trampoline=True, with_cloud_files=True, layout=None, missing=None):
        """Writes the release.yml `mirror` layout for self.TAG below root/mirror.

        With manifest, the mirror names the tag only in version.json (written by
        scripts/release-manifest.sh), not in `latest`.
        """
        release = root / "mirror" / self.TAG
        release.mkdir(parents=True)
        if not manifest:
            (root / "mirror" / "latest").write_text(self.TAG + "\n")
        sums = []
        for target in targets:
            name = f"harw-{self.TAG}-{target}"
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode="w:gz") as tar:
                directory = tarfile.TarInfo(name)
                directory.type, directory.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(directory)
                binaries = self.BINARIES if with_trampoline else self.BINARIES[:3]
                if layout == "1 linux-product":
                    binaries += self.LAUNCHERS
                if layout is not None:
                    body = f"{layout}\n".encode()
                    info = tarfile.TarInfo(f"{name}/release-layout")
                    info.size, info.mode = len(body), 0o644
                    tar.addfile(info, io.BytesIO(body))
                for binary in binaries:
                    if binary == missing or (binary == 'harw-cloud-files' and not with_cloud_files):
                        continue
                    body = (
                        '#!/bin/sh\n'
                        f'[ "$1" = --version ] && echo "harw-test {target}"\n'
                        'exit 0\n'
                    ).encode() if runnable else (
                        # Like an ELF whose loader is missing on this system.
                        b'#!/nonexistent/ld-linux.so.2\n'
                    )
                    info = tarfile.TarInfo(f"{name}/{binary}")
                    info.size, info.mode = len(body), 0o755
                    tar.addfile(info, io.BytesIO(body))
            (release / f"{name}.tar.gz").write_bytes(data.getvalue())
            sums.append(f"{hashlib.sha256(data.getvalue()).hexdigest()}  {name}.tar.gz\n")
        if source:
            name = "harwness-0.10.0"
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode="w:gz") as tar:
                directory = tarfile.TarInfo(name)
                directory.type, directory.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(directory)
                for member, body in (("Cargo.toml", b"[workspace]\n"), ("Makefile", b"install:\n\t@true\n")):
                    info = tarfile.TarInfo(f"{name}/{member}")
                    info.size, info.mode = len(body), 0o644
                    tar.addfile(info, io.BytesIO(body))
            (release / f"{name}-source.tar.gz").write_bytes(data.getvalue())
            sums.append(f"{hashlib.sha256(data.getvalue()).hexdigest()}  {name}-source.tar.gz\n")
        (release / "SHA256SUMS").write_text("".join(sums))
        if manifest:
            written = subprocess.run(
                ["bash", str(MANIFEST), self.TAG, str(release)],
                capture_output=True, text=True, check=True,
            )
            (root / "mirror" / "version.json").write_text(written.stdout)

    def run_installer(self, root, machine, *args, glibc=True):
        home, mocks = root / "home", root / "mocks"
        home.mkdir(exist_ok=True)
        mocks.mkdir(exist_ok=True)
        SourceInstallTests.executable(mocks / "curl", MIRROR_CURL)
        SourceInstallTests.executable(
            mocks / "getconf",
            "#!/bin/sh\necho 'glibc 2.39'\n" if glibc else "#!/bin/sh\nexit 1\n",
        )
        SourceInstallTests.executable(mocks / "uname", f"""#!/bin/sh
case "$1" in
  -m) echo {machine} ;;
  -o) echo GNU/Linux ;;
  *) echo Linux ;;
esac
""")
        # Source path: a present Rust toolchain and build tools, and a `make`
        # that records its call and installs a stub harw.
        cargo_bin = home / ".cargo/bin"
        cargo_bin.mkdir(parents=True, exist_ok=True)
        for name in ("cargo", "rustc", "rustup"):
            SourceInstallTests.executable(cargo_bin / name, "#!/bin/sh\nexit 0\n")
        for name in ("pkg-config", "cmake", "git", "cc", "bwrap", "prlimit"):
            SourceInstallTests.executable(mocks / name, "#!/bin/sh\nexit 0\n")
        SourceInstallTests.executable(mocks / "make", f"""#!/bin/sh
printf '%s|%s\\n' "$PWD" "$*" >> "{root / 'make'}"
mkdir -p "$HARW_INSTALL_DIR"
printf '#!/bin/sh\\necho harw-test source\\n' > "$HARW_INSTALL_DIR/harw"
chmod +x "$HARW_INSTALL_DIR/harw"
""")
        env = dict(
            os.environ,
            HOME=str(home),
            PATH=f"{mocks}:/usr/bin:/bin",
            HARW_HOME=str(home / ".harw"),
            HARW_INSTALL_DIR=str(home / ".local/bin"),
            HARW_SOURCES_DIR=str(home / "sources"),
            HARW_TEST_MIRROR=str(root / "mirror"),
            HARW_TEST_URLS=str(root / "urls"),
            HARW_BASE_URL="https://mirror.example/harw",
        )
        for key in ("HARW_RELEASES_URL", "HARW_RELEASE_TAG"):
            env.pop(key, None)
        result = subprocess.run(
            ["bash", "-s", "--", *args], input=INSTALLER.read_text(), env=env,
            capture_output=True, text=True, timeout=30,
        )
        urls = (root / "urls").read_text() if (root / "urls").exists() else ""
        return result, urls


if __name__ == "__main__":
    unittest.main()
