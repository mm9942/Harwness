//! The terminal behind the questions, and the identity of this server.

use std::{
    fs::OpenOptions,
    io::{self, BufRead as _, BufReader, IsTerminal as _, Read as _, Write as _},
    path::Path,
};

use harw_config::ResolvedConfig;
use harw_infra_client::KeyRef;
use harw_node_transport::node_key_fingerprint;
use harw_tui::terminal_choice::{TerminalChoice, ask_in_terminal};
use harw_types::NodeId;

use super::{code::MAX_TEXT_LEN, gate::Screen, words::Words};

const TTY: &str = "/dev/tty";

pub(super) struct Console {
    pub(super) words: Words,
    /// With JSON output only the result belongs on standard output.
    pub(super) json: bool,
}

impl Console {
    fn no_terminal(&self) -> String {
        self.words.text(
            "device_access.add_needs_terminal",
            "This command asks questions and needs a terminal. Nothing was changed.",
        )
    }
}

impl Screen for Console {
    fn say(&self, text: &str) {
        // A closed output does not change what was decided.
        let _ = if self.json {
            writeln!(io::stderr(), "{text}")
        } else {
            writeln!(io::stdout(), "{text}")
        };
    }

    fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String> {
        ask_in_terminal(choice).map_err(|_| self.no_terminal())
    }

    /// Reads from the terminal itself, because standard input may carry a code.
    fn line(&self, prompt: &str) -> Result<Option<String>, String> {
        read_line(prompt).map_err(|_| self.no_terminal())
    }
}

fn read_line(prompt: &str) -> io::Result<Option<String>> {
    let mut tty = OpenOptions::new().read(true).write(true).open(TTY)?;
    writeln!(tty, "{prompt}")?;
    tty.flush()?;
    let limit = u64::try_from(MAX_TEXT_LEN + 2).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    BufReader::new(tty.take(limit)).read_until(b'\n', &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Questions need a visible screen and the keyboard. Standard input may be a
/// pipe that delivers a code.
pub(super) fn can_ask() -> bool {
    io::stdout().is_terminal() && OpenOptions::new().read(true).write(true).open(TTY).is_ok()
}

/// The configuration and the node name of this server.
pub(super) fn configured(home: &Path) -> Option<(ResolvedConfig, NodeId)> {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home)).ok()?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile]).ok()?;
    let node = crate::session_listener::plan(&config.harness.session_listener)
        .ok()?
        .node;
    Some((config, node))
}

/// The public key of this server, or `None` while it cannot be read.
pub(super) fn public_key(config: &ResolvedConfig, node: &NodeId) -> Option<Vec<u8>> {
    let client = crate::secret_store::authhub_client(config.infrastructure.as_ref()?).ok()?;
    let key = KeyRef::latest(
        crate::session_listener::NODE_IDENTITY_NAMESPACE,
        node.as_str(),
    )
    .ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let key = runtime.block_on(client.public_key(&key)).ok()?;
    Some(key.into_vec())
}

pub(super) fn own_key(home: &Path) -> Option<[u8; 32]> {
    let (config, node) = configured(home)?;
    node_key_fingerprint(&public_key(&config, &node)?)
}
