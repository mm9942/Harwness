//! Shared bounds across a logical discovery request over HTTP or stdio.
//! The wire cap on a single page cannot bound a server-driven cursor loop.

use std::collections::BTreeSet;

use crate::{MAX_RESPONSE_BYTES, McpError, McpResult, McpTool, McpToolPage};

const MAX_TOOL_PAGES: usize = 50;
const MAX_TOOLS: usize = 1024;

#[derive(Default)]
pub(super) struct Catalog {
    pages: usize,
    bytes: usize,
    seen: BTreeSet<String>,
    tools: Vec<McpTool>,
}

impl Catalog {
    pub(super) fn append(&mut self, page: McpToolPage) -> McpResult<Option<String>> {
        self.pages += 1;
        if self.tools.len().saturating_add(page.tools.len()) > MAX_TOOLS
            || page.tools.iter().any(|tool| {
                tool.name.is_empty()
                    || tool.name.len() > 256
                    || tool.name.chars().any(char::is_control)
            })
        {
            return Err(McpError::InvalidJsonRpc("invalid tool inventory".into()));
        }
        let bytes = serde_json::to_vec(&page.tools)
            .map_err(|_| McpError::InvalidJsonRpc("invalid tool inventory".into()))?;
        self.bytes = self.bytes.saturating_add(bytes.len());
        super::ensure_within_limit(self.bytes, MAX_RESPONSE_BYTES)?;
        if let Some(cursor) = page.next_cursor.as_deref()
            && (self.pages >= MAX_TOOL_PAGES
                || cursor.is_empty()
                || cursor.len() > 4096
                || !self.seen.insert(cursor.to_owned()))
        {
            return Err(McpError::InvalidJsonRpc(
                "invalid or excessive pagination".into(),
            ));
        }
        self.tools.extend(page.tools);
        Ok(page.next_cursor)
    }

    pub(super) fn finish(self) -> Vec<McpTool> {
        self.tools
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(cursor: &str) -> McpToolPage {
        McpToolPage {
            tools: Vec::new(),
            next_cursor: Some(cursor.to_owned()),
        }
    }

    #[test]
    fn rejects_cursor_cycles_and_endless_unique_cursors() {
        let mut catalog = Catalog::default();
        assert!(catalog.append(page("a")).is_ok());
        assert!(catalog.append(page("b")).is_ok());
        assert!(catalog.append(page("a")).is_err());
        let mut catalog = Catalog::default();
        for index in 1..MAX_TOOL_PAGES {
            assert!(catalog.append(page(&index.to_string())).is_ok());
        }
        assert!(catalog.append(page("unending")).is_err());
    }
}
