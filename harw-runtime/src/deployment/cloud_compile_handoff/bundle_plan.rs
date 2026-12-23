//! Strict, uncompressed file-only compile inputs. Parsing never writes to disk.

use std::collections::{BTreeMap, btree_map::Entry};
use std::io::Read;
use std::ops::Range;

use harw_types::ContentDigest;
use serde::Deserialize;

const MAGIC: &[u8] = b"HARW-COMPILE-BUNDLE\0";
const VERSION: u8 = 1;
const MAX_MANIFEST_BYTES: usize = 128 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 240;
const MAX_COMPONENT_BYTES: usize = 96;
pub(super) const MAX_DEPTH: usize = 16;
const ALIAS_CONFIG_MAX: usize = 64 * 1024;
const ALIAS_CONFIG: &str = ".cargo/config.toml";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum BundleRole {
    Source,
    Toolchain,
    Dependencies,
}

/// Closed file modes. Ownership, links, times, special modes and extended
/// attributes are not part of this plan and cannot be supplied in a bundle.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum CompileFileMode {
    /// A regular non-executable file.
    Data,
    /// A regular toolchain executable, permitted only in top-level bin/.
    Executable,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    role: BundleRole,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    path: String,
    mode: CompileFileMode,
    bytes: usize,
    digest: ContentDigest,
}

/// A verified regular file slice within one pinned bundle. The range is
/// relative to the start of the entire bundle, not a destination path.
#[derive(Debug)]
pub struct CompilePlannedFile {
    path: String,
    mode: CompileFileMode,
    range: Range<usize>,
    #[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
    digest: ContentDigest,
}

impl CompilePlannedFile {
    /// Normalized relative destination inside an isolated materialization root.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Closed file mode derived from the inspected manifest.
    #[must_use]
    pub const fn mode(&self) -> CompileFileMode {
        self.mode
    }

    /// Absolute byte positions within the verified bundle.
    #[must_use]
    pub fn bundle_range(&self) -> Range<usize> {
        self.range.clone()
    }

    #[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
    pub(super) const fn digest(&self) -> ContentDigest {
        self.digest
    }
}

/// Fully checked metadata; materialization and executable verification are
/// intentionally separate and not implemented here.
#[derive(Debug)]
pub struct CompileBundlePlan {
    files: Vec<CompilePlannedFile>,
}

impl CompileBundlePlan {
    /// Files in strictly ascending exact UTF-8 byte order.
    #[must_use]
    pub fn files(&self) -> &[CompilePlannedFile] {
        &self.files
    }

    pub(super) fn read(
        mut reader: impl Read,
        total: usize,
        expected_role: BundleRole,
        max_files: usize,
    ) -> Option<(Self, blake3::Hash)> {
        let mut whole = blake3::Hasher::new();
        let mut prefix = [0; MAGIC.len()];
        reader.read_exact(&mut prefix).ok()?;
        if prefix.as_slice() != MAGIC {
            return None;
        }
        whole.update(&prefix);
        let mut len_bytes = [0; 4];
        reader.read_exact(&mut len_bytes).ok()?;
        whole.update(&len_bytes);
        let len = usize::try_from(u32::from_be_bytes(len_bytes)).ok()?;
        if len == 0 || len > MAX_MANIFEST_BYTES {
            return None;
        }
        let payload_start = MAGIC.len().checked_add(4)?.checked_add(len)?;
        if payload_start > total {
            return None;
        }
        let mut json = Vec::new();
        json.try_reserve_exact(len).ok()?;
        json.resize(len, 0);
        reader.read_exact(&mut json).ok()?;
        whole.update(&json);
        let manifest: Manifest = serde_json::from_slice(&json).ok()?;
        drop(json);
        if manifest.version != VERSION
            || manifest.role != expected_role
            || manifest.files.is_empty()
            || manifest.files.len() > max_files
        {
            return None;
        }

        let mut names = BTreeMap::new();
        let mut files = Vec::<CompilePlannedFile>::with_capacity(manifest.files.len());
        let mut cursor = payload_start;
        let mut required_a = expected_role == BundleRole::Dependencies;
        let mut required_b = required_a;
        let mut buffer = vec![0; 128 * 1024];
        for file in manifest.files {
            if files
                .last()
                .is_some_and(|previous| previous.path.as_str() >= file.path.as_str())
                || !valid_path(&file.path, expected_role)
                || !accepted_mode(expected_role, &file)
                || !record_path(&file.path, &mut names)
            {
                return None;
            }
            let end = cursor.checked_add(file.bytes)?;
            if end > total {
                return None;
            }
            let mut item = blake3::Hasher::new();
            let mut alias_config = if file.path == ALIAS_CONFIG {
                if file.bytes > ALIAS_CONFIG_MAX {
                    return None;
                }
                Some(Vec::with_capacity(file.bytes))
            } else {
                None
            };
            let mut remaining = file.bytes;
            while remaining != 0 {
                let part = remaining.min(buffer.len());
                reader.read_exact(&mut buffer[..part]).ok()?;
                whole.update(&buffer[..part]);
                item.update(&buffer[..part]);
                if let Some(config) = &mut alias_config {
                    config.extend_from_slice(&buffer[..part]);
                }
                remaining -= part;
            }
            if item.finalize().as_bytes() != file.digest.as_bytes()
                || alias_config.is_some_and(|config| !safe_alias_config(&config))
            {
                return None;
            }
            match expected_role {
                BundleRole::Source => {
                    required_a |= file.path == "Cargo.toml" && file.bytes != 0;
                    required_b |= file.path == "Cargo.lock" && file.bytes != 0;
                }
                BundleRole::Toolchain => {
                    if file.mode == CompileFileMode::Executable && file.bytes != 0 {
                        required_a |= file.path == "bin/cargo";
                        required_b |= file.path == "bin/rustc";
                    }
                }
                BundleRole::Dependencies => {}
            }
            files.push(CompilePlannedFile {
                path: file.path,
                mode: file.mode,
                range: cursor..end,
                #[cfg(any(test, all(target_os = "linux", feature = "cloud-compile-owner")))]
                digest: file.digest,
            });
            cursor = end;
        }
        (required_a && required_b && cursor == total).then(|| (Self { files }, whole.finalize()))
    }
}

fn accepted_mode(role: BundleRole, file: &ManifestFile) -> bool {
    match role {
        BundleRole::Source => file.mode == CompileFileMode::Data,
        BundleRole::Toolchain => {
            file.mode == CompileFileMode::Data
                || file.path.starts_with("bin/")
                || file
                    .path
                    .strip_prefix("lib/rustlib/")
                    .is_some_and(|suffix| {
                        let mut parts = suffix.split('/');
                        parts.next().is_some()
                            && parts.next() == Some("bin")
                            && parts.next().is_some()
                            && parts.next().is_none()
                    })
                || file.path.strip_prefix("lib/gcc/").is_some_and(|suffix| {
                    let mut parts = suffix.split('/');
                    parts.next().is_some()
                        && parts.next().is_some()
                        && matches!(
                            parts.next(),
                            Some("cc1" | "cc1plus" | "collect2" | "lto-wrapper")
                        )
                        && parts.next().is_none()
                })
        }
        BundleRole::Dependencies => {
            file.mode == CompileFileMode::Data
                && ["registry/cache/", "registry/index/", "registry/src/"]
                    .iter()
                    .any(|prefix| file.path.starts_with(prefix))
        }
    }
}

fn safe_alias_config(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        return false;
    };
    table.len() == 1
        && table
            .get("alias")
            .and_then(toml::Value::as_table)
            .is_some_and(|aliases| {
                aliases.len() == 1 && aliases.get("xtask").is_some_and(toml::Value::is_str)
            })
}

fn valid_path(path: &str, role: BundleRole) -> bool {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return false;
    }
    let mut parts = path.split('/');
    let mut depth = 0;
    let alias_config = role == BundleRole::Source && path == ALIAS_CONFIG;
    parts.all(|part| {
        depth += 1;
        if depth > MAX_DEPTH
            || part.is_empty()
            || part.len() > MAX_COMPONENT_BYTES
            || part == "."
            || part == ".."
            || part.ends_with('.')
            || !part.chars().all(|ch| {
                !ch.is_control() && !matches!(ch, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            })
        {
            return false;
        }
        let lower = part.to_ascii_lowercase();
        let stem = lower
            .split_once('.')
            .map_or(lower.as_str(), |(stem, _)| stem);
        (lower != ".cargo" || alias_config)
            && !matches!(
                lower.as_str(),
                ".git"
                    | "rust-toolchain"
                    | "rust-toolchain.toml"
                    | "credentials"
                    | "credentials.toml"
            )
            && !matches!(stem, "con" | "prn" | "aux" | "nul")
            && !stem
                .strip_prefix("com")
                .or_else(|| stem.strip_prefix("lpt"))
                .is_some_and(|suffix| {
                    matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
                })
    })
}

fn record_path(path: &str, names: &mut BTreeMap<String, (String, bool)>) -> bool {
    // Compare both complete file names and implied directory names. This
    // rejects a/b after a, A/x plus a/y, and duplicate case-folded files.
    path.match_indices('/')
        .map(|(index, _)| (&path[..index], true))
        .chain(std::iter::once((path, false)))
        .all(
            |(prefix, directory)| match names.entry(prefix.to_lowercase()) {
                Entry::Vacant(entry) => {
                    entry.insert((prefix.to_owned(), directory));
                    true
                }
                Entry::Occupied(entry) => {
                    let (stored_name, stored_directory) = entry.get();
                    directory && *stored_directory && stored_name.as_str() == prefix
                }
            },
        )
}
