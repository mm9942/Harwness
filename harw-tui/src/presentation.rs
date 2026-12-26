//! First App-dialect slice. Compile one immutable text snapshot into a
//! borrowed sequence of semantic blocks in reading order. Input remains
//! untrusted. The renderer owns escaping, inline styles, geometry and paint.
//! No terminal types, effects, actions or model-supplied component IDs.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Block<'a> {
    Text(&'a str),
    Code(&'a str, Lang),
    /// A candidate only. The port displays incomplete tables as ordinary text.
    Table(&'a [&'a str]),
}

/// Reuse the table buffer across blocks. A partial fence belongs only to
/// this snapshot, never to the next message.
pub(crate) fn compile(text: &str, mut emit: impl FnMut(Block<'_>)) {
    let mut fence: Option<Fence> = None;
    let mut table = Vec::new();
    for raw in text.lines() {
        if let Some(open) = &fence {
            if open.is_closed_by(raw) {
                fence = None;
            } else {
                emit(Block::Code(raw, open.lang));
            }
            continue;
        }
        if raw.trim_start().starts_with('|') {
            table.push(raw);
            continue;
        }
        if !table.is_empty() {
            emit(Block::Table(&table));
            table.clear();
        }
        fence = Fence::open(raw);
        if fence.is_none() {
            emit(Block::Text(raw));
        }
    }
    if !table.is_empty() {
        emit(Block::Table(&table));
    }
}

/// Ein geöffneter Code-Zaun.
struct Fence {
    /// Zaunzeichen (`` ` `` oder `~`).
    marker: char,
    /// Länge der öffnenden Zeichenfolge.
    count: usize,
    /// Erkannte Sprache für die Hervorhebung.
    lang: Lang,
}

impl Fence {
    /// Erkennt eine öffnende Zaunzeile.
    fn open(raw: &str) -> Option<Self> {
        let trimmed = raw.trim_start();
        let marker = trimmed.chars().next()?;
        if marker != '`' && marker != '~' {
            return None;
        }
        let count = trimmed.chars().take_while(|c| *c == marker).count();
        if count < 3 {
            return None;
        }
        let info = trimmed.get(count..)?.trim();
        if marker == '`' && info.contains('`') {
            return None;
        }
        let tag = info.split_whitespace().next().unwrap_or("");
        Some(Self {
            marker,
            count,
            lang: Lang::from_tag(tag),
        })
    }

    /// Prüft, ob `raw` diesen Zaun schließt.
    fn is_closed_by(&self, raw: &str) -> bool {
        let trimmed = raw.trim();
        let run = trimmed.chars().take_while(|c| *c == self.marker).count();
        run >= self.count && run == trimmed.chars().count()
    }
}

/// Sprachen mit minimaler Syntaxhervorhebung.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lang {
    /// Rust.
    Rust,
    /// Python.
    Python,
    /// JavaScript / TypeScript.
    Js,
    /// POSIX-Shell / Bash.
    Shell,
    /// TOML.
    Toml,
    /// JSON.
    Json,
    /// Unbekannt: keine Hervorhebung.
    Plain,
}

impl Lang {
    /// Ordnet ein Sprach-Tag (```` ```rust ````) einer Sprache zu.
    fn from_tag(tag: &str) -> Self {
        match tag.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Self::Rust,
            "python" | "py" | "python3" => Self::Python,
            "js" | "javascript" | "jsx" | "mjs" | "cjs" | "ts" | "typescript" | "tsx" => Self::Js,
            "sh" | "bash" | "shell" | "zsh" | "console" => Self::Shell,
            "toml" => Self::Toml,
            "json" | "jsonc" => Self::Json,
            _ => Self::Plain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_order_fences_and_snapshot_isolation() {
        let expected = [
            Block::Text("e\u{301} 日本語"),
            Block::Table(&["| a |", "|---|"]),
            Block::Code("| literal |", Lang::Rust),
            Block::Text("/run still text"),
            Block::Code("partial", Lang::Plain),
            Block::Text("new message"),
            Block::Table(&["| unfinished"]),
        ];
        let mut blocks = expected.iter();
        for source in [
            "e\u{301} 日本語\r\n| a |\n|---|\n~~~rs\n| literal |\n~~~\n/run still text\n~~~other\npartial",
            "new message\n| unfinished",
        ] {
            compile(source, |node| assert_eq!(blocks.next(), Some(&node)));
        }
        assert_eq!(blocks.next(), None);
    }
}
