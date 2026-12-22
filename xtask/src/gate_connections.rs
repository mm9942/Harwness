//! Gate `connections`: every connection constructor is in the inventory.
//!
//! # The rule (docs/planning/onion-dual-plane/07-encrypted-communication, ENC-01)
//! `xtask/connection-inventory.toml` lists each place where product code opens,
//! adopts, upgrades or serves a connection, with its kind (`connect`, `listen`,
//! `upgrade`, `egress`, `ipc`) and the trust boundary it reaches. The list is
//! compared with the source in both directions:
//!
//! - A constructor in the source without an entry is a **violation** (a new,
//!   unclassified connection), also a second one inside a listed function.
//! - An entry without its constructor is a **violation** too, so the inventory
//!   cannot go stale.
//!
//! # What counts
//! The calls in [`RUST_PATHS`], [`RUST_METHODS`], [`KOTLIN_CALLS`] and
//! [`SCRIPT_CALLS`]: the points where a socket, pipe, HTTP client, Tor client or
//! protocol upgrade comes into being. Wrappers such as a node transport client
//! are built from these and appear through them. `use` renames are followed.
//!
//! # Test code
//! Excluded by rule: `tests`, `benches`, `examples` and `fixtures` directories,
//! `#[cfg(test)]` items, and every file that is reachable only through such an
//! item or directory. A crate root and a file that product code declares are
//! always scanned, whatever their name.
//!
//! # Limits
//! The gate reads text, not the type system. It does not see constructors behind
//! an unlisted library, a bare name that arrives through a glob import, Python and
//! shell scripts, Go sources, or the traffic of a started program (that is the
//! `spawn` gate). A listed constructor is classified, not proven to be encrypted.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use super::GateReport;

/// Where the inventory lives.
pub const INVENTORY_PATH: &str = "xtask/connection-inventory.toml";

/// The only inventory format this gate reads.
const SCHEMA: &str = "harw.enc01.connections.v1";

const CONNECT: &[&str] = &["connect"];
const LISTEN: &[&str] = &["listen"];
const UPGRADE: &[&str] = &["upgrade"];
const EGRESS: &[&str] = &["egress"];
const IPC: &[&str] = &["ipc"];
/// One name serves both directions (`hyper` client and server builders).
const HTTP: &[&str] = &["connect", "listen"];
/// The address family decides: Unix and netlink are IPC, IP is not.
const RAW_SOCKET: &[&str] = &["ipc", "connect", "listen"];

/// A constructor name with the kinds an entry may give it.
type Constructor = (&'static str, &'static [&'static str]);

/// Constructors named by a path. A call matches when its path, after `use`
/// renames, ends with the name.
const RUST_PATHS: &[Constructor] = &[
    ("TcpStream::connect", CONNECT),
    ("TcpStream::connect_timeout", CONNECT),
    ("TcpStream::from", CONNECT),
    ("TcpSocket::new_v4", HTTP),
    ("TcpSocket::new_v6", HTTP),
    ("TcpSocket::from_std_stream", HTTP),
    ("UdpSocket::bind", HTTP),
    ("TcpListener::bind", LISTEN),
    ("TcpListener::from", LISTEN),
    ("UnixListener::bind", IPC),
    ("UnixListener::bind_addr", IPC),
    ("UnixListener::from", IPC),
    ("UnixStream::connect", IPC),
    ("UnixStream::connect_addr", IPC),
    ("UnixStream::from", IPC),
    ("UnixStream::pair", IPC),
    ("UnixSocket::new_stream", IPC),
    ("UnixSocket::new_datagram", IPC),
    ("UnixDatagram::bind", IPC),
    ("UnixDatagram::unbound", IPC),
    ("UnixDatagram::pair", IPC),
    ("UnixDatagram::from", IPC),
    ("net::socket", RAW_SOCKET),
    ("net::socket_with", RAW_SOCKET),
    ("net::socketpair", IPC),
    ("net::connect", RAW_SOCKET),
    ("net::bind", RAW_SOCKET),
    ("net::listen", RAW_SOCKET),
    ("net::accept", RAW_SOCKET),
    ("net::accept_with", RAW_SOCKET),
    ("socket::socket", RAW_SOCKET),
    ("socket::socketpair", IPC),
    ("socket::connect", RAW_SOCKET),
    ("socket::bind", RAW_SOCKET),
    ("socket::listen", RAW_SOCKET),
    ("net::lookup_host", EGRESS),
    ("io::pipe", IPC),
    ("pipe::pipe", IPC),
    ("pipe::pipe_with", IPC),
    ("unistd::pipe", IPC),
    ("unistd::pipe2", IPC),
    ("unistd::mkfifo", IPC),
    ("fs::mkfifoat", IPC),
    ("fs::mknodat", IPC),
    ("Stdio::piped", IPC),
    ("http1::handshake", CONNECT),
    ("http2::handshake", CONNECT),
    ("http1::Builder::new", HTTP),
    ("http2::Builder::new", HTTP),
    ("auto::Builder::new", LISTEN),
    ("legacy::Client::builder", EGRESS),
    ("HttpConnector::new", EGRESS),
    ("axum::serve", LISTEN),
    ("hyper::upgrade::on", UPGRADE),
    ("hyper_tungstenite::upgrade", UPGRADE),
    ("WebSocketStream::from_raw_socket", UPGRADE),
    ("WebSocketStream::from_partially_read", UPGRADE),
    ("tokio_tungstenite::connect_async", CONNECT),
    ("tokio_tungstenite::client_async", UPGRADE),
    ("tokio_tungstenite::accept_async", UPGRADE),
    ("tokio_tungstenite::accept_hdr_async", UPGRADE),
    ("TlsConnector::from", CONNECT),
    ("TlsAcceptor::from", UPGRADE),
    ("reqwest::Client::new", EGRESS),
    ("reqwest::Client::builder", EGRESS),
    ("reqwest::Client::default", EGRESS),
    ("reqwest::ClientBuilder::new", EGRESS),
    ("reqwest::get", EGRESS),
    ("reqwest::blocking::Client::new", EGRESS),
    ("reqwest::blocking::Client::builder", EGRESS),
    ("reqwest::blocking::Client::default", EGRESS),
    ("reqwest::blocking::ClientBuilder::new", EGRESS),
    ("reqwest::blocking::get", EGRESS),
    ("WebDriver::new", CONNECT),
    ("WebDriver::builder", CONNECT),
    ("WebDriver::managed", CONNECT),
    ("TorClient::with_runtime", CONNECT),
    ("TorClient::builder", CONNECT),
    ("TorClient::create_bootstrapped", CONNECT),
];

/// Constructors that are methods with a name no other type here shares.
const RUST_METHODS: &[Constructor] = &[
    ("to_socket_addrs", EGRESS),
    ("connect_with_prefs", CONNECT),
    ("launch_onion_service", LISTEN),
    ("bidi", UPGRADE),
];

/// Constructors of the Android app.
const KOTLIN_CALLS: &[Constructor] = &[
    ("openConnection", EGRESS),
    ("openStream", EGRESS),
    ("OkHttpClient", EGRESS),
    ("OkHttpClient.Builder", EGRESS),
    ("newWebSocket", UPGRADE),
    ("Socket", CONNECT),
    ("createSocket", CONNECT),
    ("DatagramSocket", HTTP),
    ("ServerSocket", LISTEN),
    ("createServerSocket", LISTEN),
    ("LocalSocket", IPC),
    ("LocalServerSocket", IPC),
    ("bindService", IPC),
    ("establish", IPC),
];

/// Constructors of web pages and edge workers.
const SCRIPT_CALLS: &[Constructor] = &[
    ("fetch", EGRESS),
    ("XMLHttpRequest", EGRESS),
    ("sendBeacon", EGRESS),
    ("EventSource", EGRESS),
    ("WebSocket", CONNECT),
    ("BroadcastChannel", IPC),
];

/// [`RUST_PATHS`] by last path segment, so most calls need a single lookup.
static RUST_PATHS_BY_NAME: LazyLock<BTreeMap<&'static str, Vec<&'static str>>> =
    LazyLock::new(|| {
        let mut index: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
        for &(call, _) in RUST_PATHS {
            index.entry(last_segment(call)).or_default().push(call);
        }
        index
    });

/// Directories never read, besides hidden ones.
const SKIPPED_DIRS: [&str; 2] = ["target", "node_modules"];

/// Build output, unless it is a module directory below `src`.
const OUTPUT_DIRS: [&str; 3] = ["build", "dist", "out"];

/// Directories that hold test code.
const TEST_DIRS: [&str; 5] = ["tests", "benches", "examples", "fixtures", "__tests__"];

/// The site name of a constructor that follows no named function.
const MODULE_SITE: &str = "module";

/// A constructor call site: `<file>#<function>` and the constructor.
pub type Site = (String, String);

/// One classified call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// How many such calls the function holds.
    pub count: usize,
    /// The trust boundary, a key of [`Inventory::classes`].
    pub class: String,
}

/// The parsed inventory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    /// Trust boundaries with their meaning.
    pub classes: BTreeMap<String, String>,
    /// The classified call sites.
    pub entries: BTreeMap<Site, Entry>,
}

impl Inventory {
    /// Parses the inventory text.
    ///
    /// # Errors
    /// A malformed document, an unknown key, constructor or class, a kind the
    /// constructor cannot have, an empty text or a repeated site.
    pub fn parse(text: &str) -> Result<Self, String> {
        let root: toml::Table =
            toml::from_str(text).map_err(|error| format!("{INVENTORY_PATH}: {error}"))?;
        known_keys(&root, &["schema", "constructors", "classes"], "top level")?;
        if required_text(&root, "schema", "top level")? != SCHEMA {
            return Err(format!("{INVENTORY_PATH}: `schema` must be `{SCHEMA}`"));
        }
        let mut inventory = Self::default();
        let classes = root
            .get("classes")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| format!("{INVENTORY_PATH}: `classes` must be a table"))?;
        for name in classes.keys() {
            let meaning = required_text(classes, name, "classes")?;
            inventory.classes.insert(name.clone(), meaning.to_owned());
        }
        let constructors = root
            .get("constructors")
            .and_then(toml::Value::as_array)
            .ok_or_else(|| format!("{INVENTORY_PATH}: `constructors` must be an array"))?;
        for (index, value) in constructors.iter().enumerate() {
            let context = format!("constructors[{index}]");
            let table = value
                .as_table()
                .ok_or_else(|| format!("{INVENTORY_PATH}: {context} must be a table"))?;
            let (site, entry) = inventory.entry(table, &context)?;
            if inventory.entries.insert(site, entry).is_some() {
                return Err(format!(
                    "{INVENTORY_PATH}: {context} repeats a listed constructor"
                ));
            }
        }
        Ok(inventory)
    }

    fn entry(&self, table: &toml::Table, context: &str) -> Result<(Site, Entry), String> {
        known_keys(
            table,
            &["site", "call", "count", "kind", "class", "purpose"],
            context,
        )?;
        let site = required_text(table, "site", context)?;
        let call = required_text(table, "call", context)?;
        let kind = required_text(table, "kind", context)?;
        let class = required_text(table, "class", context)?;
        required_text(table, "purpose", context)?;
        let language = site
            .split_once('#')
            .filter(|(_, function)| !function.is_empty())
            .and_then(|(file, _)| Language::of(file))
            .ok_or_else(|| {
                format!("{INVENTORY_PATH}: {context}: `{site}` is not `<source file>#<function>`")
            })?;
        let kinds = language
            .constructors()
            .find(|(name, _)| *name == call)
            .map(|(_, kinds)| kinds)
            .ok_or_else(|| {
                format!("{INVENTORY_PATH}: {context}: unknown constructor `{call}` for {site}")
            })?;
        if !kinds.contains(&kind) {
            return Err(format!(
                "{INVENTORY_PATH}: {context}: `{call}` is {}, not `{kind}`",
                kinds.join(" or ")
            ));
        }
        if !self.classes.contains_key(class) {
            return Err(format!(
                "{INVENTORY_PATH}: {context}: unknown class `{class}`"
            ));
        }
        let count = match table.get("count") {
            None => 1,
            Some(value) => value
                .as_integer()
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| *count > 0)
                .ok_or_else(|| {
                    format!("{INVENTORY_PATH}: {context}: `count` must be a positive number")
                })?,
        };
        Ok((
            (site.to_owned(), call.to_owned()),
            Entry {
                count,
                class: class.to_owned(),
            },
        ))
    }
}

fn known_keys(table: &toml::Table, known: &[&str], context: &str) -> Result<(), String> {
    match table.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("{INVENTORY_PATH}: {context}: unknown key `{key}`")),
        None => Ok(()),
    }
}

fn required_text<'a>(table: &'a toml::Table, key: &str, context: &str) -> Result<&'a str, String> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{INVENTORY_PATH}: {context}: `{key}` needs a non-empty text"))
}

/// The languages whose constructors the gate knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    Kotlin,
    Script,
}

impl Language {
    /// The language of a product source file, `None` for any other file.
    fn of(file: &str) -> Option<Self> {
        let (stem, extension) = file.rsplit_once('.')?;
        match extension {
            "rs" => Some(Self::Rust),
            "kt" => Some(Self::Kotlin),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
                let product = ![".test", ".spec", ".d"]
                    .iter()
                    .any(|marker| stem.ends_with(marker));
                product.then_some(Self::Script)
            }
            _ => None,
        }
    }

    fn constructors(self) -> impl Iterator<Item = Constructor> {
        let lists: &'static [&'static [Constructor]] = match self {
            Self::Rust => &[RUST_PATHS, RUST_METHODS],
            Self::Kotlin => &[KOTLIN_CALLS],
            Self::Script => &[SCRIPT_CALLS],
        };
        lists.iter().copied().flatten().copied()
    }
}

/// One source file, reduced to what the gate reads.
struct SourceFile {
    language: Language,
    /// Text without comments, literals and test items.
    code: String,
    modules: Vec<Module>,
}

/// A `mod name;` declaration.
struct Module {
    name: String,
    path: Option<String>,
    /// Declared outside of test items.
    product: bool,
}

impl SourceFile {
    fn new(language: Language, source: &str) -> Self {
        let masked = mask(source, language);
        if language != Language::Rust {
            return Self {
                language,
                code: masked,
                modules: Vec::new(),
            };
        }
        let code = without_test_items(&masked);
        let modules = modules(source, &masked, &code);
        Self {
            language,
            code,
            modules,
        }
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The end of the word that starts at `at`.
fn word_end(bytes: &[u8], at: usize) -> usize {
    bytes[at..]
        .iter()
        .position(|byte| !is_word(*byte))
        .map_or(bytes.len(), |length| at + length)
}

fn skip_whitespace(bytes: &[u8], at: usize) -> usize {
    bytes[at..]
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map_or(bytes.len(), |length| at + length)
}

/// The positions at which `word` stands as a whole word.
fn word_positions<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let bytes = code.as_bytes();
    code.match_indices(word)
        .map(|(at, _)| at)
        .filter(move |at| {
            (*at == 0 || !is_word(bytes[at - 1]))
                && bytes
                    .get(at + word.len())
                    .is_none_or(|byte| !is_word(*byte))
        })
}

fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

fn find(bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|found| from + found)
}

/// The position after the bracket that closes the one at `open`.
fn closing(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    bytes.len()
}

/// Blanks a part of the text and keeps its lines and length.
fn blank(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// Blanks comments and literals. Every other byte keeps its position.
fn mask(source: &str, language: Language) -> String {
    let bytes = source.as_bytes();
    let mut code = bytes.to_vec();
    let mut at = 0;
    while at < bytes.len() {
        // Most bytes start neither a comment nor a literal.
        if !matches!(bytes[at], b'/' | b'"' | b'\'' | b'`' | b'r') {
            at += 1;
            continue;
        }
        let end = literal_end(bytes, at, language);
        if end == at {
            at += 1;
        } else {
            blank(&mut code[at..end]);
            at = end;
        }
    }
    String::from_utf8_lossy(&code).into_owned()
}

/// The end of the comment or literal that starts at `at`, or `at` itself.
fn literal_end(bytes: &[u8], at: usize, language: Language) -> usize {
    let rest = &bytes[at..];
    if rest.starts_with(b"//") {
        return find(bytes, b"\n", at).unwrap_or(bytes.len());
    }
    if rest.starts_with(b"/*") {
        let mut depth = 1usize;
        let mut end = at + 2;
        while end < bytes.len() && depth > 0 {
            if bytes[end..].starts_with(b"*/") {
                depth -= 1;
                end += 2;
            } else if language != Language::Script && bytes[end..].starts_with(b"/*") {
                depth += 1;
                end += 2;
            } else {
                end += 1;
            }
        }
        return end;
    }
    if language == Language::Rust && rest[0] == b'r' && starts_literal_prefix(bytes, at) {
        let hashes = rest[1..].iter().take_while(|byte| **byte == b'#').count();
        if rest.get(1 + hashes) == Some(&b'"') {
            let mut close = vec![b'#'; hashes + 1];
            close[0] = b'"';
            return find(bytes, &close, at + hashes + 2)
                .map_or(bytes.len(), |found| found + close.len());
        }
    }
    if language == Language::Kotlin && rest.starts_with(b"\"\"\"") {
        return find(bytes, b"\"\"\"", at + 3).map_or(bytes.len(), |found| found + 3);
    }
    match rest[0] {
        b'"' => string_end(bytes, at, language != Language::Rust),
        b'\'' if language == Language::Script => string_end(bytes, at, true),
        b'`' if language == Language::Script => string_end(bytes, at, false),
        b'\'' => char_end(bytes, at),
        _ => at,
    }
}

/// Whether the `r` at `at` opens a raw string and does not end an identifier.
fn starts_literal_prefix(bytes: &[u8], at: usize) -> bool {
    let word_before = |at: usize| at > 0 && is_word(bytes[at - 1]);
    !word_before(at) || (matches!(bytes[at - 1], b'b' | b'c') && !word_before(at - 1))
}

/// A string that cannot span lines ends with its line, so a stray quote (an
/// apostrophe in page text) hides at most the rest of that line.
fn string_end(bytes: &[u8], at: usize, single_line: bool) -> usize {
    let quote = bytes[at];
    let mut end = at + 1;
    while end < bytes.len() {
        match bytes[end] {
            b'\\' => end += 2,
            byte if byte == quote => return end + 1,
            b'\n' if single_line => return end,
            _ => end += 1,
        }
    }
    bytes.len()
}

/// The end of a character literal, or `at` for a lifetime.
fn char_end(bytes: &[u8], at: usize) -> usize {
    if bytes.get(at + 1) == Some(&b'\\') {
        let mut end = at + 3;
        while end < bytes.len() && !matches!(bytes[end], b'\'' | b'\n') {
            end += 1;
        }
        return (end + 1).min(bytes.len());
    }
    let width = match bytes.get(at + 1) {
        Some(0x00..=0x7f) => 1,
        Some(0xc0..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        _ => 4,
    };
    if bytes.get(at + 1 + width) == Some(&b'\'') {
        at + width + 2
    } else {
        at
    }
}

/// Whether an attribute limits its item to test builds. `any(test, ...)` does
/// not: such an item also exists in a product build.
fn is_test_attribute(attribute: &str) -> bool {
    let compact: String = attribute.split_whitespace().collect();
    compact == "cfg(test)" || compact.starts_with("cfg(all(test,")
}

/// The text between the brackets of the attribute that opens at `open`.
fn attribute_text(code: &str, open: usize, end: usize) -> &str {
    code.get(open + 1..end.saturating_sub(1))
        .unwrap_or_default()
}

/// Blanks every item that exists only in test builds.
fn without_test_items(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut kept = bytes.to_vec();
    let whole_file = code.match_indices("#![").any(|(at, _)| {
        !code[..at].contains(['{', ';'])
            && is_test_attribute(attribute_text(code, at + 2, closing(bytes, at + 2)))
    });
    if whole_file {
        blank(&mut kept);
        return String::from_utf8_lossy(&kept).into_owned();
    }
    let mut at = 0;
    while let Some(start) = find(bytes, b"#[", at) {
        let end = closing(bytes, start + 1);
        at = end;
        if !is_test_attribute(attribute_text(code, start + 1, end)) {
            continue;
        }
        let mut item = skip_whitespace(bytes, end);
        while bytes[item..].starts_with(b"#[") {
            item = skip_whitespace(bytes, closing(bytes, item + 1));
        }
        at = item_end(code, item);
        blank(&mut kept[start..at]);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// The end of the item, field, variant or statement that starts at `item`.
fn item_end(code: &str, item: usize) -> usize {
    let bytes = code.as_bytes();
    let element = !is_item(&code[item..]);
    let mut at = item;
    while at < bytes.len() {
        match bytes[at] {
            b';' => return at + 1,
            b',' if element => return at + 1,
            b'(' | b'[' => at = closing(bytes, at),
            b'{' => return closing(bytes, at),
            b')' | b']' | b'}' => return at,
            _ => at += 1,
        }
    }
    at
}

/// Whether the text starts an item or statement. A comma ends anything else.
fn is_item(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .find(|word| {
            !matches!(
                *word,
                "pub" | "crate" | "super" | "self" | "in" | "async" | "unsafe" | "extern"
            )
        })
        .is_some_and(|word| {
            matches!(
                word,
                "fn" | "impl"
                    | "struct"
                    | "enum"
                    | "union"
                    | "trait"
                    | "mod"
                    | "type"
                    | "const"
                    | "static"
                    | "use"
                    | "let"
                    | "macro_rules"
            )
        })
}

/// Every `mod name;` of a file. `masked` still holds the test items that are
/// blank in `code`; all three texts share their positions.
fn modules(source: &str, masked: &str, code: &str) -> Vec<Module> {
    let bytes = masked.as_bytes();
    word_positions(masked, "mod")
        .filter_map(|at| {
            let start = skip_whitespace(bytes, at + "mod".len());
            let end = word_end(bytes, start);
            let declaration = end > start && bytes.get(skip_whitespace(bytes, end)) == Some(&b';');
            declaration.then(|| Module {
                name: masked[start..end].to_owned(),
                path: path_attribute(source, masked, at),
                product: code.as_bytes().get(at) == Some(&b'm'),
            })
        })
        .collect()
}

/// The value of a `#[path = "..."]` in front of the declaration at `at`.
fn path_attribute(source: &str, masked: &str, at: usize) -> Option<String> {
    let start = masked[..at]
        .rfind([';', '{', '}'])
        .map_or(0, |boundary| boundary + 1);
    let attribute = start + word_positions(&masked[start..at], "path").next()?;
    let value = source
        .get(attribute + "path".len()..)?
        .trim_start()
        .strip_prefix('=')?
        .trim_start()
        .strip_prefix('"')?;
    value.split_once('"').map(|(path, _)| path.to_owned())
}

/// The files a module declaration in `file` may name.
fn module_files(file: &str, module: &Module) -> Vec<String> {
    let (directory, name) = file.rsplit_once('/').unwrap_or(("", file));
    if let Some(path) = &module.path {
        return vec![normalized(&format!("{directory}/{path}"))];
    }
    let stem = name.trim_end_matches(".rs");
    let mut bases = Vec::new();
    if !matches!(stem, "mod" | "lib" | "main") {
        bases.push(format!("{directory}/{stem}"));
    }
    if bases.is_empty() || stem == "build" || last_directory(directory) == "bin" {
        bases.push(directory.to_owned());
    }
    bases
        .iter()
        .flat_map(|base| {
            [
                normalized(&format!("{base}/{}.rs", module.name)),
                normalized(&format!("{base}/{}/mod.rs", module.name)),
            ]
        })
        .collect()
}

fn last_directory(directory: &str) -> &str {
    directory.rsplit('/').next().unwrap_or(directory)
}

/// Resolves `.` and `..` in a path relative to the repository.
fn normalized(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Whether a file lies in a test directory.
fn is_test_path(file: &str) -> bool {
    let directory = file.rsplit_once('/').map_or("", |(directory, _)| directory);
    let rooted = format!("/{directory}/");
    rooted.contains("/src/test/")
        || rooted.contains("/src/androidTest/")
        || directory.split('/').any(|part| TEST_DIRS.contains(&part))
}

/// Whether Cargo builds the file as a crate of its own. A test that also
/// declares it as a module does not make it test code.
fn is_crate_root(file: &str) -> bool {
    let (directory, name) = file.rsplit_once('/').unwrap_or(("", file));
    match last_directory(directory) {
        "src" => matches!(name, "lib.rs" | "main.rs"),
        "bin" => true,
        _ => false,
    }
}

/// The files that product code consists of: crate roots and files no `mod`
/// names, outside of test directories, and what they declare outside of test
/// items.
fn product_files(sources: &BTreeMap<String, SourceFile>) -> BTreeSet<String> {
    let mut declared = BTreeSet::new();
    let mut children: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (file, source) in sources {
        for module in &source.modules {
            for target in module_files(file, module) {
                if !sources.contains_key(&target) {
                    continue;
                }
                if module.product {
                    children.entry(file).or_default().push(target.clone());
                }
                declared.insert(target);
            }
        }
    }
    let mut pending: Vec<String> = sources
        .keys()
        .filter(|file| (is_crate_root(file) || !declared.contains(*file)) && !is_test_path(file))
        .cloned()
        .collect();
    let mut product = BTreeSet::new();
    while let Some(file) = pending.pop() {
        if let Some(files) = children.get(file.as_str())
            && !product.contains(&file)
        {
            pending.extend(files.iter().cloned());
        }
        product.insert(file);
    }
    product
}

/// Removes `::<...>` so that a generic argument does not split a path.
fn without_turbofish(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut plain = String::with_capacity(code.len());
    let mut from = 0;
    while let Some(start) = find(bytes, b"::<", from) {
        let mut depth = 0usize;
        let mut end = None;
        for (at, byte) in bytes.iter().enumerate().skip(start + 2) {
            match byte {
                b'<' => depth += 1,
                b'>' if bytes[at - 1] != b'-' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(at + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        plain.push_str(&code[from..start]);
        from = end.unwrap_or_else(|| {
            plain.push_str("::<");
            start + "::<".len()
        });
    }
    plain.push_str(&code[from..]);
    plain
}

/// The names a file imports, with the full path and the block they hold in.
type Imports = BTreeMap<String, Vec<(String, Range<usize>)>>;

/// Splits the `use` declarations from the rest of the code.
fn split_imports(code: &str) -> (Imports, String) {
    let bytes = code.as_bytes();
    let mut rest = bytes.to_vec();
    let mut imports = Imports::new();
    let blocks = blocks(bytes);
    for start in word_positions(code, "use") {
        let tree = start + "use".len();
        if !bytes.get(tree).is_some_and(u8::is_ascii_whitespace) {
            continue;
        }
        let Some(end) = find(bytes, b";", tree) else {
            continue;
        };
        let scope = blocks
            .iter()
            .filter(|block| block.contains(&start))
            .max_by_key(|block| block.start)
            .cloned()
            .unwrap_or(0..bytes.len());
        let mut names = Vec::new();
        import_tree("", &code[tree..end], &mut names);
        for (name, path) in names {
            imports.entry(name).or_default().push((path, scope.clone()));
        }
        blank(&mut rest[start..end]);
    }
    (imports, String::from_utf8_lossy(&rest).into_owned())
}

/// Every `{ ... }` block of the code.
fn blocks(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut open = Vec::new();
    let mut blocks = Vec::new();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'{' {
            open.push(at);
        } else if *byte == b'}'
            && let Some(start) = open.pop()
        {
            blocks.push(start..at);
        }
    }
    blocks
}

/// Collects `(name, full path)` from one use tree.
fn import_tree(prefix: &str, tree: &str, names: &mut Vec<(String, String)>) {
    let tree = tree.trim().trim_start_matches("::");
    if tree.is_empty() {
        return;
    }
    let joined = |path: &str| {
        if prefix.is_empty() || path.is_empty() {
            format!("{prefix}{path}")
        } else {
            format!("{prefix}::{path}")
        }
    };
    if let Some(open) = tree.find('{') {
        let head = joined(tree[..open].trim_end().trim_end_matches(':'));
        let close = tree
            .rfind('}')
            .filter(|close| *close > open)
            .unwrap_or(tree.len());
        let inner = &tree[open + 1..close];
        let mut depth = 0usize;
        let mut start = 0;
        for (at, c) in inner.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    import_tree(&head, &inner[start..at], names);
                    start = at + 1;
                }
                _ => {}
            }
        }
        import_tree(&head, &inner[start..], names);
        return;
    }
    let mut words = tree.split_whitespace();
    let Some(path) = words.next().filter(|path| !path.ends_with('*')) else {
        return;
    };
    let full = joined(path);
    let full = full.strip_suffix("::self").unwrap_or(&full);
    let name = match (words.next(), words.next()) {
        (Some("as"), Some(alias)) => alias,
        _ => last_segment(full),
    };
    names.push((name.to_owned(), full.to_owned()));
}

/// The functions a file names, in order.
fn functions(code: &str, language: Language) -> Vec<(usize, &str)> {
    let bytes = code.as_bytes();
    let keyword = match language {
        Language::Rust => "fn",
        Language::Kotlin => "fun",
        Language::Script => "function",
    };
    word_positions(code, keyword)
        .filter_map(|at| {
            let start = skip_whitespace(bytes, at + keyword.len());
            let name = if language == Language::Kotlin {
                // `fun <T> Receiver<T>.name(`: the name ends the header.
                let header = code[start..find(bytes, b"(", start)?].trim_end();
                let length = header
                    .bytes()
                    .rev()
                    .take_while(|byte| is_word(*byte))
                    .count();
                &header[header.len() - length..]
            } else {
                &code[start..word_end(bytes, start)]
            };
            (!name.is_empty()).then_some((at, name))
        })
        .collect()
}

/// The constructor a Rust path names, after `use` renames.
fn rust_constructor(path: &str, at: usize, imports: &Imports) -> Option<&'static str> {
    let (first, rest) = path
        .split_once("::")
        .map_or((path, None), |(first, rest)| (first, Some(rest)));
    if rest.is_none() && !imports.contains_key(first) {
        return None;
    }
    let imported = imports
        .get(first)
        .into_iter()
        .flatten()
        .filter(|(_, scope)| scope.contains(&at))
        .map(|(full, _)| match rest {
            Some(rest) => format!("{full}::{rest}"),
            None => full.clone(),
        });
    std::iter::once(path.to_owned())
        .chain(imported)
        .find_map(|candidate| {
            RUST_PATHS_BY_NAME
                .get(last_segment(&candidate))?
                .iter()
                .copied()
                .find(|call| {
                    candidate
                        .strip_suffix(*call)
                        .is_some_and(|head| head.is_empty() || head.ends_with("::"))
                })
        })
}

/// The constructor calls of Rust code, as `(position, constructor)`.
fn rust_calls(code: &str, imports: &Imports) -> Vec<(usize, &'static str)> {
    let bytes = code.as_bytes();
    let mut calls = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !is_word(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        at = word_end(bytes, at);
        while bytes[at..].starts_with(b"::") && bytes.get(at + 2).is_some_and(|b| is_word(*b)) {
            at = word_end(bytes, at + 2);
        }
        let path = &code[start..at];
        let called = bytes.get(at) == Some(&b'(');
        let is_path = path.contains("::");
        if !called && !is_path {
            continue;
        }
        let before = code[..start].trim_end();
        let call = if before.ends_with('.') && !before.ends_with("..") {
            RUST_METHODS
                .iter()
                .map(|(name, _)| *name)
                .find(|name| called && *name == path)
        } else if last_word(before) == "fn" {
            None
        } else {
            // A path also counts as a function value: `.map(UnixStream::from)`.
            rust_constructor(path, start, imports)
        };
        calls.extend(call.map(|call| (start, call)));
    }
    calls
}

/// The word that ends the text, or nothing.
fn last_word(text: &str) -> &str {
    let length = text.bytes().rev().take_while(|byte| is_word(*byte)).count();
    &text[text.len() - length..]
}

/// The constructor calls of Kotlin, TypeScript and JavaScript code.
fn named_calls(code: &str, language: Language) -> Vec<(usize, &'static str)> {
    let bytes = code.as_bytes();
    let mut calls = Vec::new();
    for (name, _) in language.constructors() {
        for start in word_positions(code, name) {
            let open = skip_whitespace(bytes, start + name.len());
            if bytes.get(open) != Some(&b'(') {
                continue;
            }
            let before = code[..start].trim_end();
            let declared = matches!(last_word(before), "fun" | "class" | "function" | "async")
                || (language == Language::Script && is_method(before, bytes, open));
            if !declared {
                calls.push((start, name));
            }
        }
    }
    calls
}

/// Whether `name(...)` declares a method of a class, object or interface.
fn is_method(before: &str, bytes: &[u8], open: usize) -> bool {
    let after = skip_whitespace(bytes, closing(bytes, open));
    (before.is_empty() || before.ends_with(['{', ';', '}', ',']))
        && matches!(bytes.get(after), Some(b'{' | b':'))
}

/// Counts the constructor calls of one product file by site.
fn sites(file: &str, source: &SourceFile) -> BTreeMap<Site, usize> {
    let (code, calls) = if source.language == Language::Rust {
        let (imports, code) = split_imports(&without_turbofish(&source.code));
        let calls = rust_calls(&code, &imports);
        (code, calls)
    } else {
        let calls = named_calls(&source.code, source.language);
        (source.code.clone(), calls)
    };
    let mut sites = BTreeMap::new();
    if calls.is_empty() {
        return sites;
    }
    let functions = functions(&code, source.language);
    for (at, call) in calls {
        let function = functions
            .iter()
            .take_while(|(start, _)| *start < at)
            .last()
            .map_or(MODULE_SITE, |(_, name)| *name);
        *sites
            .entry((format!("{file}#{function}"), call.to_owned()))
            .or_insert(0) += 1;
    }
    sites
}

/// Reads every source file below `root`, test code included: only the module
/// declarations tell the two apart.
fn read_sources(root: &Path) -> Result<BTreeMap<String, SourceFile>, String> {
    let mut sources = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let relative = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if kind.is_dir() {
                let output = OUTPUT_DIRS.contains(&name.as_str())
                    && !relative.split('/').any(|part| part == "src");
                if !name.starts_with('.') && !SKIPPED_DIRS.contains(&name.as_str()) && !output {
                    pending.push(path);
                }
                continue;
            }
            let Some(language) = Language::of(&name).filter(|_| kind.is_file()) else {
                continue;
            };
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let source = SourceFile::new(language, &String::from_utf8_lossy(&bytes));
            sources.insert(relative, source);
        }
    }
    Ok(sources)
}

/// Every constructor call site of product code below `root`, with the number of
/// product files read.
///
/// # Errors
/// An unreadable directory or file.
pub fn scan(root: &Path) -> Result<(BTreeMap<Site, usize>, usize), String> {
    let sources = read_sources(root)?;
    let product = product_files(&sources);
    let mut found = BTreeMap::new();
    for (file, source) in &sources {
        if product.contains(file) {
            found.extend(sites(file, source));
        }
    }
    Ok((found, product.len()))
}

/// Judges the scan against the inventory.
#[must_use]
pub fn evaluate(
    found: &BTreeMap<Site, usize>,
    scanned: usize,
    inventory: &Inventory,
) -> GateReport {
    let mut violations = Vec::new();
    for (key, count) in found {
        let (site, call) = key;
        let listed = inventory.entries.get(key).map_or(0, |entry| entry.count);
        if listed == 0 {
            violations.push(format!(
                "{site}: {call} is not in the inventory; classify the new connection in \
                 {INVENTORY_PATH}"
            ));
        } else if listed < *count {
            violations.push(format!(
                "{site}: {count} calls of {call}, but {INVENTORY_PATH} lists {listed}; classify \
                 the new connection"
            ));
        } else if listed > *count {
            violations.push(format!(
                "{site}: {count} calls of {call}, but {INVENTORY_PATH} still lists {listed}; \
                 lower the count"
            ));
        }
    }
    for (site, call) in inventory.entries.keys() {
        if !found.contains_key(&(site.clone(), call.clone())) {
            violations.push(format!(
                "{site}: {call} is listed in {INVENTORY_PATH} but no longer in the source; \
                 remove the entry"
            ));
        }
    }
    for class in inventory.classes.keys() {
        if !inventory
            .entries
            .values()
            .any(|entry| entry.class == *class)
        {
            violations.push(format!(
                "class `{class}` in {INVENTORY_PATH} has no entry; remove it"
            ));
        }
    }
    GateReport {
        name: "connections",
        checked: scanned,
        violations,
    }
}

/// Runs the gate in the current directory (the repository root).
///
/// # Errors
/// An unreadable tree or inventory.
pub fn run() -> Result<GateReport, String> {
    let root = Path::new(".");
    let text = fs::read_to_string(root.join(INVENTORY_PATH))
        .map_err(|error| format!("{INVENTORY_PATH}: {error}"))?;
    let inventory = Inventory::parse(&text)?;
    let (found, scanned) = scan(root)?;
    Ok(evaluate(&found, scanned, &inventory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn rust_sites(source: &str) -> Vec<(String, String, usize)> {
        listed(sites("a.rs", &SourceFile::new(Language::Rust, source)))
    }

    fn listed(sites: BTreeMap<Site, usize>) -> Vec<(String, String, usize)> {
        sites
            .into_iter()
            .map(|((site, call), count)| (site, call, count))
            .collect()
    }

    fn one(site: &str, call: &str) -> Vec<(String, String, usize)> {
        vec![(site.to_owned(), call.to_owned(), 1)]
    }

    #[test]
    fn calls_are_found_by_path_import_and_rename() {
        assert_eq!(
            rust_sites("async fn dial() { tokio::net::TcpStream::connect(a).await; }"),
            one("a.rs#dial", "TcpStream::connect")
        );
        assert_eq!(
            rust_sites(
                "use std::os::unix::net::{self, UnixStream as Peer};\n\
                 fn dial() { Peer::connect(p); }"
            ),
            one("a.rs#dial", "UnixStream::connect")
        );
        assert_eq!(
            rust_sites(
                "use hyper::{Request, client::conn::http1};\n\
                 fn go() { http1::handshake::<_, B>(io); }"
            ),
            one("a.rs#go", "http1::handshake")
        );
        assert_eq!(
            rust_sites("use reqwest::Client;\nfn go() { Client::builder(); }"),
            one("a.rs#go", "reqwest::Client::builder")
        );
        // A function value constructs as well.
        assert_eq!(
            rust_sites("fn adopt() { fd.map(UnixListener::from); }"),
            one("a.rs#adopt", "UnixListener::from")
        );
        assert_eq!(
            rust_sites("async fn dial() { tor.connect_with_prefs(t, &p).await; }"),
            one("a.rs#dial", "connect_with_prefs")
        );
    }

    #[test]
    fn a_local_import_does_not_leak_into_other_functions() {
        let source = "fn connect(p: &Path) { use rustix::net::{connect, socket_with}; \
                      let fd = socket_with(f); connect(&fd, &a); }\n\
                      fn probe(p: &Path) { connect(p); }";
        assert_eq!(
            rust_sites(source),
            [
                ("a.rs#connect".to_owned(), "net::connect".to_owned(), 1),
                ("a.rs#connect".to_owned(), "net::socket_with".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn other_types_comments_and_literals_do_not_count() {
        for source in [
            "fn a() { NodeClient::connect(x); Client::builder(); connect(x); }",
            "/// TcpStream::connect(x)\nfn a() { /* TcpStream::connect(x) */ }",
            "fn a() { let s = \"TcpStream::connect(\\\"x\\\")\"; let c = '\"'; }",
            "fn a() { let s = r#\"TcpStream::connect(\"x\")\"#; }",
            "use tokio::net::TcpStream;\nfn bidi() {}",
        ] {
            assert!(rust_sites(source).is_empty(), "{source}");
        }
        // Quote characters and lifetimes do not hide the code behind them.
        assert_eq!(
            rust_sites(
                "fn a<'a>(x: &'a str) { x.find('\"'); x.find('\\''); \
                 TcpStream::connect(x); }"
            ),
            one("a.rs#a", "TcpStream::connect")
        );
    }

    #[test]
    fn test_items_are_ignored_and_the_code_after_them_is_not() {
        let source = "#[cfg(test)]\nmod early;\n\
                      #[cfg(test)]\n#[allow(dead_code)]\n\
                      fn fake<A, B>() { TcpListener::bind(a); }\n\
                      struct S { #[cfg(test)] hook: Hook, live: bool }\n\
                      fn real() { TcpListener::bind(a); }\n\
                      #[cfg(all(test, unix))]\nmod tests { fn t() { TcpListener::bind(a); } }\n";
        assert_eq!(rust_sites(source), one("a.rs#real", "TcpListener::bind"));
        // These items exist in product builds.
        assert_eq!(
            rust_sites("#[cfg(any(test, unix))]\nfn a() { TcpListener::bind(a); }"),
            one("a.rs#a", "TcpListener::bind")
        );
        assert!(rust_sites("#![cfg(test)]\nfn a() { TcpListener::bind(a); }").is_empty());
    }

    #[test]
    fn app_and_page_constructors_are_found() {
        let kotlin = SourceFile::new(
            Language::Kotlin,
            "import java.net.ServerSocket\n\
             fun client() = OkHttpClient.Builder().build()\n\
             fun <T> Host.open(url: String) = URL(url).openConnection()\n\
             private fun ServerSocket.port() = 1 // Socket(\n",
        );
        assert_eq!(
            listed(sites("a.kt", &kotlin)),
            [
                (
                    "a.kt#client".to_owned(),
                    "OkHttpClient.Builder".to_owned(),
                    1
                ),
                ("a.kt#open".to_owned(), "openConnection".to_owned(), 1),
            ]
        );
        let page = SourceFile::new(
            Language::Script,
            "export async function load(path) { return await fetch(path, { a: 'fetch(' }); }\n\
             export default { async fetch(request) { return 1; } };\n\
             interface Agent { fetch(request: Request): Promise<Response>; }\n",
        );
        assert_eq!(listed(sites("a.ts", &page)), one("a.ts#load", "fetch"));
    }

    const LISTED: &str = r#"
schema = "harw.enc01.connections.v1"
constructors = [
  { site = "app/src/a.rs#dial", call = "TcpStream::connect", kind = "connect", class = "peer", purpose = "node dial" },
  { site = "app/src/a.rs#spawn", call = "Stdio::piped", count = 2, kind = "ipc", class = "child", purpose = "job output" },
]
[classes]
peer = "authenticated node"
child = "child process"
"#;

    fn inventory() -> TestResult<Inventory> {
        Inventory::parse(LISTED).map_err(TestError::Unexpected)
    }

    fn found(entries: &[(&str, &str, usize)]) -> BTreeMap<Site, usize> {
        entries
            .iter()
            .map(|(site, call, count)| (((*site).to_owned(), (*call).to_owned()), *count))
            .collect()
    }

    const DIAL: (&str, &str, usize) = ("app/src/a.rs#dial", "TcpStream::connect", 1);
    const SPAWN: (&str, &str, usize) = ("app/src/a.rs#spawn", "Stdio::piped", 2);

    #[test]
    fn a_new_constructor_is_a_violation_and_listed_ones_pass() -> TestResult {
        let ok = evaluate(&found(&[DIAL, SPAWN]), 4, &inventory()?);
        assert!(ok.is_green(), "{:?}", ok.violations);

        let new_site = ("app/src/b.rs#serve", "TcpListener::bind", 1);
        let bad = evaluate(&found(&[DIAL, SPAWN, new_site]), 4, &inventory()?);
        assert_eq!(bad.violations.len(), 1);
        assert!(bad.violations[0].starts_with("app/src/b.rs#serve: TcpListener::bind"));

        // A second call inside a listed function is new as well.
        let second = ("app/src/a.rs#dial", "TcpStream::connect", 2);
        let bad = evaluate(&found(&[second, SPAWN]), 4, &inventory()?);
        assert_eq!(bad.violations.len(), 1);
        assert!(bad.violations[0].contains("classify the new connection"));
        Ok(())
    }

    #[test]
    fn a_stale_entry_count_or_class_is_a_violation() -> TestResult {
        let gone = evaluate(&found(&[SPAWN]), 4, &inventory()?);
        assert_eq!(gone.violations.len(), 1);
        assert!(gone.violations[0].contains("no longer in the source"));

        let fewer = ("app/src/a.rs#spawn", "Stdio::piped", 1);
        let lower = evaluate(&found(&[DIAL, fewer]), 4, &inventory()?);
        assert_eq!(lower.violations.len(), 1);
        assert!(lower.violations[0].contains("lower the count"));

        let mut unused = inventory()?;
        unused.classes.insert("old".to_owned(), "gone".to_owned());
        let unused = evaluate(&found(&[DIAL, SPAWN]), 4, &unused);
        assert_eq!(unused.violations.len(), 1);
        assert!(unused.violations[0].contains("class `old`"));

        assert!(!evaluate(&BTreeMap::new(), 0, &Inventory::default()).is_green());
        Ok(())
    }

    #[test]
    fn an_inventory_entry_must_be_complete_and_consistent() {
        for (from, to) in [
            ("connections.v1", "connections.v2"),
            ("kind = \"connect\"", "kind = \"ipc\""),
            ("class = \"peer\"", "class = \"other\""),
            ("purpose = \"node dial\"", "purpose = \" \""),
            ("purpose = \"node dial\"", "reason = \"node dial\""),
            ("count = 2", "count = 0"),
            ("TcpStream::connect", "Unknown::connect"),
            ("a.rs#dial", "a.rs"),
            (
                "a.rs#spawn\", call = \"Stdio::piped\", count = 2, kind = \"ipc\"",
                "a.rs#dial\", call = \"TcpStream::connect\", kind = \"connect\"",
            ),
        ] {
            let changed = LISTED.replacen(from, to, 1);
            assert_ne!(changed, LISTED, "{from}");
            assert!(Inventory::parse(&changed).is_err(), "{to}");
        }
    }

    #[test]
    fn scanning_a_tree_follows_module_declarations() -> TestResult {
        const DIAL: &str = "fn dial() { TcpStream::connect(a); }";
        let root = harw_test_support::unique_tmp_created("xtask", "connection-scan")
            .map_err(ctx("tempdir"))?;
        for (path, text) in [
            (
                "app/src/lib.rs",
                "mod live_tests;\n#[cfg(test)]\nmod fake;\n\
                 #[cfg(test)]\n#[path = \"odd/place.rs\"]\nmod place;\n",
            ),
            // Product code despite its name.
            ("app/src/live_tests.rs", DIAL),
            // Reachable only from tests.
            (
                "app/src/fake.rs",
                "mod inner;\nfn dial() { TcpStream::connect(a); }",
            ),
            ("app/src/fake/inner.rs", DIAL),
            ("app/src/odd/place.rs", DIAL),
            (
                "app/tests/e2e.rs",
                "#[path = \"../src/shared.rs\"]\nmod shared;\n\
                 #[path = \"../src/main.rs\"]\nmod program;\n",
            ),
            ("app/src/shared.rs", DIAL),
            // A crate root stays product code when a test includes it.
            ("app/src/main.rs", DIAL),
            ("app/examples/demo.rs", DIAL),
            // Declared by nobody: scanned.
            ("app/src/orphan.rs", DIAL),
            ("app/target/gen.rs", DIAL),
        ] {
            let path = root.join(path);
            let directory = path.parent().ok_or(TestError::Missing("parent"))?;
            fs::create_dir_all(directory).map_err(ctx("mkdir"))?;
            fs::write(&path, text).map_err(ctx("write"))?;
        }
        let (found, scanned) = scan(&root).map_err(TestError::Unexpected)?;
        let _ = fs::remove_dir_all(&root);
        let files: Vec<&str> = found.keys().map(|(site, _)| site.as_str()).collect();
        assert_eq!(
            files,
            [
                "app/src/live_tests.rs#dial",
                "app/src/main.rs#dial",
                "app/src/orphan.rs#dial",
            ]
        );
        assert_eq!(scanned, 4);
        Ok(())
    }

    #[test]
    fn the_repository_matches_its_inventory() -> TestResult {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let text = fs::read_to_string(root.join(INVENTORY_PATH)).map_err(ctx("read inventory"))?;
        let inventory = Inventory::parse(&text).map_err(TestError::Unexpected)?;
        let (found, scanned) = scan(&root).map_err(TestError::Unexpected)?;
        let report = evaluate(&found, scanned, &inventory);
        assert!(report.is_green(), "{:#?}", report.violations);
        Ok(())
    }
}
