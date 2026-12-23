//! Install files for a build with an embedded transport profile: a systemd
//! unit, its `sysusers.d` account and a Containerfile.
//!
//! The text depends only on the profile, never on time, version, host or
//! environment. The same files are checked in under `deploy/embedded/` and
//! `packaging/podman/embedded/` (golden-tested below). `harw agent build`
//! writes a copy next to the installed executable.

use std::path::{Path, PathBuf};

use harw_agent_artifact::TransportProfile;

use super::native::NativeFlavor;
use crate::error::CompileError;

/// Directory of the install files below an installed version.
const PACKAGE_DIR: &str = "package";

/// One generated install file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageFile {
    /// Repo-relative path of the checked-in copy.
    pub path: String,
    /// The complete text.
    pub contents: String,
}

impl PackageFile {
    /// The file name (last path component).
    #[must_use]
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// How the executable of a profile runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Personalized harw attached to one host from a terminal.
    Client,
    /// Personalized harw as a standing gateway.
    Gateway,
    /// One approved attempt with its own network transport.
    Worker,
    /// Worker executable the job owner stages per attempt.
    BrokeredWorker,
}

impl Role {
    const fn of(profile: TransportProfile) -> Option<Self> {
        match profile {
            TransportProfile::Offline => None,
            TransportProfile::Client => Some(Self::Client),
            TransportProfile::ClientGateway | TransportProfile::DualPlane => Some(Self::Gateway),
            TransportProfile::AgentOutbound | TransportProfile::AgentPeer => Some(Self::Worker),
            TransportProfile::LocalBroker => Some(Self::BrokeredWorker),
        }
    }

    const fn flavor(self) -> NativeFlavor {
        match self {
            Self::Client | Self::Gateway => NativeFlavor::Harw,
            Self::Worker | Self::BrokeredWorker => NativeFlavor::Runner,
        }
    }

    const fn crate_name(self) -> &'static str {
        match self.flavor() {
            NativeFlavor::Harw => "harw-cli",
            NativeFlavor::Runner => "harw-agent-runner",
        }
    }
}

/// The build flavor the install files of a profile start, or `None` for a
/// profile without install files.
#[must_use]
pub fn package_flavor(profile: TransportProfile) -> Option<NativeFlavor> {
    Role::of(profile).map(Role::flavor)
}

/// The install files of a profile: unit, account, Containerfile.
///
/// # Errors
/// [`CompileError::Other`] for `offline`, which needs no install files.
pub fn package_files(profile: TransportProfile) -> Result<Vec<PackageFile>, CompileError> {
    let (Some(role), Some(feature)) = (Role::of(profile), profile.cargo_feature()) else {
        return Err(CompileError::Other(format!(
            "the transport profile {profile} has no install package"
        )));
    };
    let name = format!("harw-eop-{profile}");
    let unit_name = match role {
        Role::Client => format!("{name}@.service"),
        Role::Gateway | Role::Worker | Role::BrokeredWorker => format!("{name}.service"),
    };
    let internal = profile == TransportProfile::DualPlane;
    let file = |directory: &str, file_name: &str, body: &str| PackageFile {
        path: format!("{directory}/{profile}/{file_name}"),
        contents: format!("{HEADER}{body}")
            .replace("@FILE@", file_name)
            .replace("@PROFILE@", profile.as_str())
            .replace("@CRATE@", role.crate_name())
            .replace("@FEATURE@", feature)
            .replace("@STATE@", &format!("/var/lib/{name}"))
            .replace("@EXECUTABLE@", &format!("/usr/libexec/harw/{name}"))
            .replace("@NAME@", &name),
    };
    Ok(vec![
        file("deploy/embedded", &unit_name, &unit(role, internal)),
        file(
            "deploy/embedded",
            &format!("{name}.sysusers.conf"),
            sysusers(role),
        ),
        file(
            "packaging/podman/embedded",
            "Containerfile",
            &containerfile(role, internal),
        ),
    ])
}

/// Writes the install files into `<version_dir>/package/` and returns their
/// paths.
///
/// # Errors
/// As [`package_files`], and [`CompileError::Io`].
pub fn write_package(
    profile: TransportProfile,
    version_dir: &Path,
) -> Result<Vec<PathBuf>, CompileError> {
    let files = package_files(profile)?;
    let dir = version_dir.join(PACKAGE_DIR);
    std::fs::create_dir_all(&dir).map_err(CompileError::io(format!("create {}", dir.display())))?;
    let mut written = Vec::with_capacity(files.len());
    for file in &files {
        let path = dir.join(file.name());
        std::fs::write(&path, &file.contents)
            .map_err(CompileError::io(format!("write {}", path.display())))?;
        written.push(path);
    }
    Ok(written)
}

/// The unit body. `internal` adds the settings of the internal plane.
fn unit(role: Role, internal: bool) -> String {
    let internal_line = |line: &'static str| if internal { line } else { "" };
    let (note, start, service, run, sandbox, install) = match role {
        Role::BrokeredWorker => {
            return [
                BROKER_UNIT_NOTE,
                BROKER_UNIT,
                JOURNAL_LIMIT,
                HARDENING,
                CONFINED,
                BROKER_NETWORK,
            ]
            .concat();
        }
        Role::Client => (
            CLIENT_NOTE,
            CLIENT_START,
            "\n[Service]\nType=simple\n",
            CLIENT_RUN,
            CONFINED,
            "",
        ),
        Role::Gateway => (
            GATEWAY_NOTE,
            GATEWAY_START,
            "\n[Service]\nType=simple\n",
            GATEWAY_RUN,
            GATEWAY_SANDBOX,
            INSTALL,
        ),
        Role::Worker => (
            WORKER_NOTE,
            "",
            "\n[Service]\nType=oneshot\n",
            WORKER_RUN,
            CONFINED,
            "",
        ),
    };
    [
        note,
        UNIT,
        internal_line(INTERNAL_CONDITION),
        start,
        service,
        SERVICE,
        internal_line(INTERNAL_ENVIRONMENT),
        run,
        JOURNAL_LIMIT,
        HARDENING,
        DEPLOYMENT_READ_ONLY,
        sandbox,
        NETWORK,
        install,
    ]
    .concat()
}

const fn sysusers(role: Role) -> &'static str {
    match role {
        Role::Client | Role::Gateway | Role::Worker => SYSUSERS,
        Role::BrokeredWorker => BROKER_SYSUSERS,
    }
}

/// The Containerfile body.
fn containerfile(role: Role, internal: bool) -> String {
    let (packages, check, entry) = match role {
        Role::BrokeredWorker => return BROKER_IMAGE.to_owned(),
        Role::Client => (IMAGE_PACKAGES, "", CLIENT_ENTRY),
        Role::Gateway => (GATEWAY_IMAGE_PACKAGES, "", GATEWAY_ENTRY),
        Role::Worker => (IMAGE_PACKAGES, WORKER_CHECK, WORKER_ENTRY),
    };
    [
        IMAGE,
        packages,
        IMAGE_FILES,
        check,
        IMAGE_USER,
        if internal { INTERNAL_IMAGE_ENV } else { "" },
        entry,
    ]
    .concat()
}

// The templates. `package_files` replaces the `@…@` names; `%i`, `%I` and
// `${…}` belong to systemd.

const HEADER: &str = "\
# @FILE@ -- embedded transport profile @PROFILE@.
#
# Cargo feature: @CRATE@/@FEATURE@
# Generated by harw-agent-compiler/src/backend/package.rs. Do not edit.
";

const CLIENT_NOTE: &str = "\
#
# One interactive client per terminal, started as @NAME@@tty8.
# HARW_EOP_CLIENT_HOST in /etc/harw-eop/@PROFILE@.env names the host alias.
";

const GATEWAY_NOTE: &str = "\
#
# Standing gateway of a personalized harw. Enable it after the deployment
# below @STATE@/deployment has been provisioned.
";

const WORKER_NOTE: &str = "\
#
# One approved attempt per start. There is nothing to enable.
";

const UNIT: &str = "
[Unit]
Description=Harw embedded transport profile @PROFILE@
After=network-online.target harw-auth-hub.socket
Wants=network-online.target
# Stays off until the operator has provisioned the signed deployment.
ConditionPathExists=@STATE@/deployment/deployment.json
";

const INTERNAL_CONDITION: &str = "\
ConditionPathExists=@STATE@/internal/settings.toml
";

const CLIENT_START: &str = "\
Conflicts=getty@%i.service
After=getty@%i.service
";

const GATEWAY_START: &str = "\
StartLimitIntervalSec=60
StartLimitBurst=5
";

const SERVICE: &str = "\
User=@NAME@
Group=@NAME@
SupplementaryGroups=harw-secure
StateDirectory=@NAME@ @NAME@/workspace
StateDirectoryMode=0700
WorkingDirectory=@STATE@/workspace
UMask=0077
Environment=HARW_EMBEDDED_TRANSPORT_PROFILE=@PROFILE@
Environment=HARW_EMBEDDED_TRANSPORT_CONFIG=@STATE@/deployment/deployment.json
Environment=HARW_EMBEDDED_PUBLISHER_KEY=@STATE@/deployment/publisher.pub
";

const INTERNAL_ENVIRONMENT: &str = "\
Environment=HARW_INTERNAL_PROBE_CONFIG=@STATE@/internal/settings.toml
";

const CLIENT_RUN: &str = "\
EnvironmentFile=/etc/harw-eop/@PROFILE@.env
ExecStart=@EXECUTABLE@ attach --host ${HARW_EOP_CLIENT_HOST}
StandardInput=tty
StandardOutput=tty
StandardError=journal
TTYPath=/dev/%I
Restart=no
";

const GATEWAY_RUN: &str = "\
EnvironmentFile=-/etc/harw-eop/@PROFILE@.env
ExecStart=@EXECUTABLE@ gateway
Restart=on-failure
RestartSec=5
";

const WORKER_RUN: &str = "\
EnvironmentFile=-/etc/harw-eop/@PROFILE@.env
ExecStart=@EXECUTABLE@ --interface cli
# An attempt has a single boot and is never replayed.
Restart=no
# The worker stops cleanly only on SIGINT.
KillSignal=SIGINT
TimeoutStartSec=900
";

const JOURNAL_LIMIT: &str = "\
# At most 500 journal lines per 30 seconds.
LogRateLimitIntervalSec=30s
LogRateLimitBurst=500
";

const HARDENING: &str = "
# -- Hardening --
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelModules=yes
ProtectKernelTunables=yes
ProtectKernelLogs=yes
ProtectClock=yes
ProtectHostname=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
CapabilityBoundingSet=
AmbientCapabilities=
";

const DEPLOYMENT_READ_ONLY: &str = "\
ReadOnlyPaths=@STATE@/deployment
";

const CONFINED: &str = "\
ProtectControlGroups=yes
RestrictNamespaces=yes
";

const GATEWAY_SANDBOX: &str = "\
# Hosted sessions run sandboxed jobs: harw creates one cgroup per job below
# its own delegated cgroup, and bubblewrap needs user and mount namespaces.
# RestrictNamespaces= is therefore not set (see harw-control.service).
Delegate=yes
DelegateSubgroup=harw-main
ProtectControlGroups=no
";

const NETWORK: &str = "
# -- Network --
# Onion services are reached through outbound Tor circuits. No port is bound.
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
SocketBindDeny=any
IPAddressDeny=link-local multicast
";

const INSTALL: &str = "
[Install]
WantedBy=multi-user.target
";

const BROKER_UNIT_NOTE: &str = "\
#
# Only verifies the installed worker executable. The job owner stages this
# file for each attempt and starts it with a pipe. There is no standing
# broker service.
";

const BROKER_UNIT: &str = "
[Unit]
Description=Harw embedded transport profile @PROFILE@ (verify the worker executable)
ConditionPathExists=@EXECUTABLE@

[Service]
Type=oneshot
RemainAfterExit=yes
User=@NAME@
Group=@NAME@
UMask=0077
ExecStart=@EXECUTABLE@ --verify
";

const BROKER_NETWORK: &str = "
# -- Network --
PrivateNetwork=yes
RestrictAddressFamilies=AF_UNIX
IPAddressDeny=any
";

const SYSUSERS: &str = r#"
g harw-secure - -
u @NAME@ - "Harw embedded transport @PROFILE@" @STATE@ /usr/sbin/nologin
m @NAME@ harw-secure
"#;

const BROKER_SYSUSERS: &str = r#"
u @NAME@ - "Harw embedded transport @PROFILE@" - /usr/sbin/nologin
"#;

const IMAGE: &str = r#"#
# Context: the repository root, with the built executable at
# target/embedded/@NAME@:
#   podman build -t @NAME@:local -f packaging/podman/embedded/@PROFILE@/Containerfile .
# Mount the provisioned state at @STATE@ and the AuthHub socket.
# Onion services are reached through outbound Tor circuits, so no port is
# published.
FROM debian:trixie-slim

LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"
LABEL harw.transport-profile="@PROFILE@"

"#;

const IMAGE_PACKAGES: &str = r"RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates \
      libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*
";

const GATEWAY_IMAGE_PACKAGES: &str = r"# bubblewrap: hosted sessions run sandboxed jobs.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bubblewrap \
      ca-certificates \
      libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*
";

const IMAGE_FILES: &str = "
RUN useradd --uid 1000 --user-group --create-home --home-dir @STATE@ @NAME@

# The digest of the executable is signed: copy it byte for byte.
COPY --chmod=0755 target/embedded/@NAME@ @EXECUTABLE@
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/harw/
";

const WORKER_CHECK: &str = r#"RUN @EXECUTABLE@ --capabilities | grep -q '"@PROFILE@"'
"#;

const IMAGE_USER: &str = r"
USER @NAME@
WORKDIR @STATE@

ENV HARW_EMBEDDED_TRANSPORT_PROFILE=@PROFILE@ \
    HARW_EMBEDDED_TRANSPORT_CONFIG=@STATE@/deployment/deployment.json \
    HARW_EMBEDDED_PUBLISHER_KEY=@STATE@/deployment/publisher.pub
";

const INTERNAL_IMAGE_ENV: &str = "\
ENV HARW_INTERNAL_PROBE_CONFIG=@STATE@/internal/settings.toml
";

const CLIENT_ENTRY: &str = r#"
# The run argument is the host alias.
ENTRYPOINT ["@EXECUTABLE@", "attach", "--host"]
"#;

const GATEWAY_ENTRY: &str = r#"
ENTRYPOINT ["@EXECUTABLE@"]
CMD ["gateway"]
"#;

const WORKER_ENTRY: &str = r#"
ENTRYPOINT ["@EXECUTABLE@"]
CMD ["--interface", "cli"]
"#;

const BROKER_IMAGE: &str = r#"#
# Context: the repository root, with the built executable at
# target/embedded/@NAME@:
#   podman build -t @NAME@:local -f packaging/podman/embedded/@PROFILE@/Containerfile .
# The container lane runs the job owner's own bundle. Build the executable by
# appending that agent to a runner compiled with @CRATE@/@FEATURE@,
# WITHOUT --transport-profile. The job owner starts the image for each
# attempt with --network=none and sets everything the worker needs.
FROM debian:trixie-slim

LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"
LABEL harw.transport-profile="@PROFILE@"

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*

RUN useradd --uid 1000 --user-group --create-home --home-dir /home/@NAME@ @NAME@

# The job owner starts exactly this path. Copy the executable byte for byte.
COPY --chmod=0755 target/embedded/@NAME@ /opt/harw-worker/runner
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/harw/
RUN /opt/harw-worker/runner --capabilities | grep -q '"@PROFILE@"'

USER @NAME@
WORKDIR /home/@NAME@

ENTRYPOINT ["/opt/harw-worker/runner"]
"#;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const PROFILES: [TransportProfile; 6] = [
        TransportProfile::Client,
        TransportProfile::AgentOutbound,
        TransportProfile::AgentPeer,
        TransportProfile::ClientGateway,
        TransportProfile::DualPlane,
        TransportProfile::LocalBroker,
    ];

    fn repo_path(path: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path)
    }

    /// Set `HARW_UPDATE_GOLDEN=1` to rewrite the checked-in files.
    fn check_golden(file: &PackageFile) -> TestResult {
        let path = repo_path(&file.path);
        if std::env::var_os("HARW_UPDATE_GOLDEN").is_some() {
            std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
            std::fs::write(&path, &file.contents)?;
            return Ok(());
        }
        let checked_in =
            std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", file.path))?;
        assert_eq!(file.contents, checked_in, "{} differs", file.path);
        Ok(())
    }

    /// Every file below a repo-relative directory, repo-relative.
    fn files_below(dir: &str, found: &mut BTreeSet<String>) -> TestResult {
        for entry in std::fs::read_dir(repo_path(dir))? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| "file name")?;
            let path = format!("{dir}/{name}");
            if entry.file_type()?.is_dir() {
                files_below(&path, found)?;
            } else {
                found.insert(path);
            }
        }
        Ok(())
    }

    #[test]
    fn test_checked_in_files_equal_the_generator() -> TestResult {
        let mut expected = BTreeSet::from(["deploy/embedded/README.md".to_owned()]);
        for profile in PROFILES {
            for file in package_files(profile)? {
                check_golden(&file)?;
                expected.insert(file.path);
            }
        }
        assert_eq!(expected.len(), 1 + 3 * PROFILES.len());
        let mut found = BTreeSet::new();
        files_below("deploy/embedded", &mut found)?;
        files_below("packaging/podman/embedded", &mut found)?;
        assert_eq!(found, expected);
        Ok(())
    }

    #[test]
    fn test_only_known_network_or_broker_profiles_have_files() -> TestResult {
        for profile in TransportProfile::ALL {
            assert_eq!(
                package_flavor(profile).is_some(),
                PROFILES.contains(&profile)
            );
        }
        let Err(error) = package_files(TransportProfile::Offline) else {
            return Err("offline has no install files".into());
        };
        assert_eq!(
            error.to_string(),
            "the transport profile offline has no install package"
        );
        assert!("nope".parse::<TransportProfile>().is_err());
        for profile in PROFILES {
            assert_eq!(package_files(profile)?, package_files(profile)?);
        }
        Ok(())
    }

    #[test]
    fn test_files_name_only_their_own_feature_and_account() -> TestResult {
        for profile in PROFILES {
            let feature = profile.cargo_feature().ok_or("feature")?;
            let account = format!("harw-eop-{profile}");
            for file in package_files(profile)? {
                // Whole tokens: `client` is a prefix of `client-gateway`.
                let tokens: BTreeSet<&str> = file
                    .contents
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                    .collect();
                assert!(tokens.contains(feature), "{}", file.path);
                assert!(tokens.contains(account.as_str()), "{}", file.path);
                for token in tokens {
                    assert!(
                        !token.starts_with("eop-") || token == feature,
                        "{}: {token}",
                        file.path
                    );
                    assert!(
                        !token.starts_with("harw-eop-") || token == account,
                        "{}: {token}",
                        file.path
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn test_no_file_opens_a_port_or_leaves_a_placeholder() -> TestResult {
        for profile in PROFILES {
            for file in package_files(profile)? {
                for word in ["EXPOSE", "PublishPort", "ListenStream", "ARG ", ".onion"] {
                    assert!(!file.contents.contains(word), "{}: {word}", file.path);
                }
                for name in [
                    "FILE",
                    "PROFILE",
                    "CRATE",
                    "FEATURE",
                    "STATE",
                    "EXECUTABLE",
                    "NAME",
                ] {
                    assert!(
                        !file.contents.contains(&format!("@{name}@")),
                        "{}: {name}",
                        file.path
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn test_units_keep_the_limits_of_their_role() -> TestResult {
        for profile in PROFILES {
            let files = package_files(profile)?;
            let [unit, _, image] = files.as_slice() else {
                return Err("three files".into());
            };
            let gateway = matches!(
                profile,
                TransportProfile::ClientGateway | TransportProfile::DualPlane
            );
            let has = |line: &str| unit.contents.lines().any(|candidate| candidate == line);
            assert_eq!(has("WantedBy=multi-user.target"), gateway, "{profile}");
            assert_eq!(has("Restart=on-failure"), gateway, "{profile}");
            assert!(has("LogRateLimitIntervalSec=30s"), "{profile}");
            assert!(has("LogRateLimitBurst=500"), "{profile}");
            // The client gateway refuses the internal plane settings.
            for file in [unit, image] {
                assert_eq!(
                    file.contents.contains("HARW_INTERNAL_PROBE_CONFIG"),
                    profile == TransportProfile::DualPlane,
                    "{}",
                    file.path
                );
            }
            if package_flavor(profile) == Some(NativeFlavor::Runner) {
                assert!(has("Type=oneshot"), "{profile}");
                assert!(!unit.contents.contains("[Install]"), "{profile}");
            }
            if profile == TransportProfile::LocalBroker {
                assert!(has("PrivateNetwork=yes"));
                assert!(!unit.contents.contains("AF_INET"));
                assert!(!unit.contents.contains("Environment"));
                assert!(!image.contents.contains("ENV"));
            }
        }
        for profile in [TransportProfile::AgentOutbound, TransportProfile::AgentPeer] {
            let files = package_files(profile)?;
            assert!(files[0].contents.contains("\nRestart=no\n"), "{profile}");
        }
        Ok(())
    }

    #[test]
    fn test_write_package_uses_the_checked_in_names() -> TestResult {
        let root = tempfile::tempdir()?;
        let written = write_package(TransportProfile::Client, root.path())?;
        let dir = root.path().join("package");
        assert_eq!(
            written,
            [
                dir.join("harw-eop-client@.service"),
                dir.join("harw-eop-client.sysusers.conf"),
                dir.join("Containerfile"),
            ]
        );
        for (path, file) in written.iter().zip(package_files(TransportProfile::Client)?) {
            assert_eq!(std::fs::read_to_string(path)?, file.contents);
        }
        Ok(())
    }
}
