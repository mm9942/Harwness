//! Interactive projection of the controller's agent tree. No execution authority lives here.

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::Line,
    widgets::{Block, Borders, Paragraph, Widget, Wrap},
};

use crate::{
    sanitize::{sanitize_display, sanitize_inline},
    style::{self, Theme},
};

/// A presentation snapshot; missing telemetry remains unknown rather than zero.
#[derive(Debug, Clone, Default)]
pub(crate) struct AgentRow {
    pub id: String,
    pub parent: Option<String>,
    pub role: String,
    pub depth: usize,
    pub status: String,
    pub task: Option<String>,
    pub tokens: Option<u64>,
    pub tool_calls: Option<u32>,
    pub duration_ms: Option<u64>,
    pub budget: String,
    pub result: Option<String>,
    pub can_stop: bool,
    /// Runde 5, Teil I: Budget-Deckel aus der Admission (für die Auslastung).
    pub budget_limits: crate::agent_tree_live::BudgetLimits,
    /// Runde 5, Teil I: Live-Werte aus dem Agenten-Monitor (`None` ohne
    /// Beobachtung, z. B. bei Kindern aus einem früheren Prozess).
    pub live: Option<crate::agent_tree_live::AgentRowLive>,
}

/// Live and historical rows have already been deduplicated by session ID.
/// Collapse requires contiguous subtrees, including across the live/history
/// boundary. Preserve sibling order and keep disconnected components separate.
pub(crate) fn order_by_parent(rows: &mut Vec<AgentRow>) {
    let ids: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let mut children = HashMap::<String, Vec<usize>>::new();
    let mut roots = Vec::new();
    for (slot, row) in rows.iter().enumerate() {
        match row.parent.as_deref() {
            Some(parent) if ids.contains(parent) => {
                children.entry(parent.to_owned()).or_default().push(slot);
            }
            _ => roots.push(slot),
        }
    }

    // The final sweep also renders a malformed cycle once, disconnected
    // from the live root. Traversal depth never consumes the call stack.
    let mut source = std::mem::take(rows);
    rows.reserve(source.len());
    let mut seen = HashSet::new();
    for root in roots.into_iter().chain(0..source.len()) {
        if seen.contains(&root) {
            continue;
        }
        let mut pending = vec![(root, 0_usize)];
        while let Some((slot, depth)) = pending.pop() {
            if !seen.insert(slot) {
                continue;
            }
            let mut row = std::mem::take(&mut source[slot]);
            if depth == 0 {
                row.parent = None;
            }
            row.depth = depth;
            if let Some(branch) = children.remove(&row.id) {
                let next = depth.saturating_add(1);
                pending.extend(branch.into_iter().rev().map(|child| (child, next)));
            }
            rows.push(row);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AgentTreeAction {
    Stay,
    Close,
    Stop(String),
}

#[derive(Debug, Default)]
pub(crate) struct AgentTree {
    selected: Option<String>,
    collapsed: HashSet<String>,
    details: bool,
    detail_scroll: u16,
    requested: HashSet<String>,
}

impl AgentTree {
    fn visible<'a>(&self, rows: &'a [AgentRow]) -> Vec<&'a AgentRow> {
        let mut hidden_depth = None;
        rows.iter()
            .filter(|row| {
                if hidden_depth.is_some_and(|depth| row.depth > depth) {
                    return false;
                }
                hidden_depth = self.collapsed.contains(&row.id).then_some(row.depth);
                true
            })
            .collect()
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, rows: &[AgentRow]) -> AgentTreeAction {
        let visible = self.visible(rows);
        let index = visible
            .iter()
            .position(|row| Some(&row.id) == self.selected.as_ref())
            .unwrap_or(0);
        let Some(row) = visible.get(index).copied() else {
            return if key.code == KeyCode::Esc {
                AgentTreeAction::Close
            } else {
                AgentTreeAction::Stay
            };
        };
        self.selected = Some(row.id.clone());
        match key.code {
            KeyCode::Esc if self.details => {
                self.details = false;
                self.detail_scroll = 0;
            }
            KeyCode::Esc => return AgentTreeAction::Close,
            KeyCode::Down if self.details => {
                self.detail_scroll = self.detail_scroll.saturating_add(1)
            }
            KeyCode::Up if self.details => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1)
            }
            KeyCode::Down => {
                self.selected = Some(visible[(index + 1).min(visible.len() - 1)].id.clone())
            }
            KeyCode::Up => self.selected = Some(visible[index.saturating_sub(1)].id.clone()),
            KeyCode::Left => {
                if (!rows
                    .iter()
                    .any(|child| child.parent.as_ref() == Some(&row.id))
                    || !self.collapsed.insert(row.id.clone()))
                    && let Some(parent) = &row.parent
                {
                    self.selected = Some(parent.clone());
                }
            }
            KeyCode::Right => {
                if !self.collapsed.remove(&row.id)
                    && let Some(child) = rows
                        .iter()
                        .find(|child| child.parent.as_ref() == Some(&row.id))
                {
                    self.selected = Some(child.id.clone());
                }
            }
            KeyCode::Enter => {
                self.details = true;
                self.detail_scroll = 0;
            }
            KeyCode::Char('s') if row.can_stop && !self.requested.contains(&row.id) => {
                self.requested.insert(row.id.clone());
                return AgentTreeAction::Stop(row.id.clone());
            }
            _ => {}
        }
        AgentTreeAction::Stay
    }

    pub(crate) fn render(&self, area: Rect, buffer: &mut Buffer, theme: Theme, rows: &[AgentRow]) {
        let visible = self.visible(rows);
        let selected = visible
            .iter()
            .position(|row| Some(&row.id) == self.selected.as_ref())
            .unwrap_or(0);
        let row = visible.get(selected).copied();
        let block = Block::default()
            .borders(Borders::ALL)
            .title(crate::i18n::tr(
                "agents.tree_title",
                " Agents · ↑↓ select · ←→ tree · Enter details · s stop · Esc back ",
            ));
        let inner = block.inner(area);
        block.render(area, buffer);
        let lines: Vec<Line<'static>> = if self.details {
            // Runde 5, Teil I: Live-Werte, Auftrag, Budget-Auslastung,
            // Ergebnis bzw. letzter Schritt (`crate::agent_tree_live`).
            row.map(crate::agent_tree_live::detail_lines)
                .unwrap_or_default()
                .into_iter()
                .flat_map(|text| {
                    sanitize_display(&text)
                        .lines()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .map(Line::from)
                .collect()
        } else {
            visible
                .iter()
                .enumerate()
                .map(|(index, row)| {
                    let status = if self.requested.contains(&row.id) && row.can_stop {
                        crate::i18n::tr("agents.cancel_requested", "Cancellation requested")
                    } else {
                        &row.status
                    };
                    let marker = if index == selected { "›" } else { " " };
                    // Runde 5, Teil I: Live-Werte und gekürzter Auftrag.
                    let text = format!(
                        "{marker} {}{} {}",
                        "  ".repeat(row.depth.min(24)),
                        if self.collapsed.contains(&row.id) {
                            "▸"
                        } else {
                            "▾"
                        },
                        crate::agent_tree_live::tree_text(row, status),
                    );
                    let line = Line::from(sanitize_inline(&text));
                    if index == selected {
                        line.style(style::tool_style(theme))
                    } else {
                        line
                    }
                })
                .collect()
        };
        let scroll = if self.details {
            self.detail_scroll
        } else {
            selected
                .saturating_sub(inner.height.saturating_sub(1) as usize)
                .min(u16::MAX as usize) as u16
        };
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .render(inner, buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn row(id: &str, parent: Option<&str>, depth: usize) -> AgentRow {
        AgentRow {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            role: id.to_owned(),
            depth,
            status: "running".to_owned(),
            task: None,
            tokens: None,
            tool_calls: None,
            duration_ms: None,
            budget: "—".to_owned(),
            result: None,
            can_stop: parent.is_some(),
            budget_limits: crate::agent_tree_live::BudgetLimits::default(),
            live: None,
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn resumed_children_collapse_with_their_actual_parent() {
        let mut rows = vec![
            row("root", None, 0),
            row("a", Some("root"), 1),
            row("b", Some("root"), 1),
            row("b1", Some("b"), 2),
            row("a1", Some("a"), 2),
            row("a2", Some("a1"), 7),
        ];
        for entry in &mut rows {
            if matches!(entry.id.as_str(), "a" | "b") {
                entry.role = "coding-orchestrator".to_owned();
            }
            if matches!(entry.id.as_str(), "a1" | "a2") {
                entry.can_stop = false;
                entry.status = "interrupted".to_owned();
            }
        }
        order_by_parent(&mut rows);
        let mut tree = AgentTree::default();
        let visible = |tree: &AgentTree| {
            tree.visible(&rows)
                .into_iter()
                .map(|entry| (entry.id.as_str(), entry.depth))
                .collect::<Vec<_>>()
        };
        tree.collapsed.insert("b".to_owned());
        assert_eq!(
            visible(&tree),
            [("root", 0), ("a", 1), ("a1", 2), ("a2", 3), ("b", 1)]
        );
        tree.collapsed.clear();
        tree.collapsed.insert("a".to_owned());
        assert_eq!(visible(&tree), [("root", 0), ("a", 1), ("b", 1), ("b1", 2)]);
        assert!(rows.iter().filter(|r| r.status == "interrupted").all(|r| !r.can_stop));
        assert!(rows.iter().any(|r| r.id == "b1" && r.can_stop));
    }

    #[test]
    fn missing_parents_and_cycles_do_not_join_the_live_branch() {
        let mut rows = vec![
            row("root", None, 0),
            row("missing", Some("gone"), 4),
            row("x", Some("y"), 3),
            row("y", Some("x"), 4),
        ];
        order_by_parent(&mut rows);
        let positions: Vec<_> = rows.iter()
            .map(|r| (r.id.as_str(), r.parent.as_deref(), r.depth))
            .collect();
        assert_eq!(
            positions,
            [("root", None, 0), ("missing", None, 0), ("x", None, 0), ("y", Some("x"), 1)]
        );
    }

    #[test]
    fn navigation_collapse_details_and_scoped_stop() {
        let rows = vec![
            row("uia", None, 0),
            row("root", Some("uia"), 1),
            row("worker", Some("root"), 2),
        ];
        let mut tree = AgentTree::default();
        assert_eq!(
            tree.handle_key(key(KeyCode::Char('s')), &rows),
            AgentTreeAction::Stay
        );
        tree.handle_key(key(KeyCode::Right), &rows);
        tree.handle_key(key(KeyCode::Left), &rows);
        assert_eq!(tree.visible(&rows).len(), 2);
        tree.handle_key(key(KeyCode::Right), &rows);
        assert_eq!(tree.visible(&rows).len(), 3);
        tree.handle_key(key(KeyCode::Enter), &rows);
        assert_eq!(
            tree.handle_key(key(KeyCode::Esc), &rows),
            AgentTreeAction::Stay
        );
        assert_eq!(
            tree.handle_key(key(KeyCode::Char('s')), &rows),
            AgentTreeAction::Stop("root".to_owned())
        );
        assert_eq!(
            tree.handle_key(key(KeyCode::Char('s')), &rows),
            AgentTreeAction::Stay
        );
        assert_eq!(
            tree.handle_key(key(KeyCode::Esc), &rows),
            AgentTreeAction::Close
        );
    }

    #[test]
    fn unknown_usage_is_not_zero_and_terminal_nodes_cannot_stop() {
        assert_eq!(crate::agent_tree_live::known::<u64>(None), "—");
        let mut node = row("done", Some("uia"), 1);
        node.can_stop = false;
        assert_eq!(
            AgentTree::default().handle_key(key(KeyCode::Char('s')), &[node]),
            AgentTreeAction::Stay
        );
    }
    #[test]
    fn locale_refresh_keeps_tree_selection_expansion_confirmation_and_scroll() {
        use harw_config::UiLanguage;
        let rows = vec![
            row("uia", None, 0),
            row("child", Some("uia"), 1),
            row("leaf", Some("child"), 2),
        ];
        let mut tree = AgentTree {
            selected: Some("child".to_owned()),
            details: true,
            detail_scroll: 3,
            ..Default::default()
        };
        tree.collapsed.insert("child".to_owned());
        tree.requested.insert("child".to_owned());
        let before = format!("{tree:?}");
        for language in UiLanguage::ALL {
            crate::i18n::with_language(language, || {
                for width in [1, 8, 20, 40, 160] {
                    let area = Rect::new(0, 0, width, 20);
                    let mut buffer = Buffer::empty(area);
                    tree.render(area, &mut buffer, Theme::Dark, &rows);
                    if width == 160 {
                        let shown = crate::test_support::display_buffer_text(&buffer);
                        assert!(shown.contains(crate::i18n::tr("agents.tree_title", " Agents · ↑↓ select · ←→ tree · Enter details · s stop · Esc back ").trim()), "{shown}");
                    }
                }
            });
            assert_eq!(format!("{tree:?}"), before);
            assert_eq!(tree.visible(&rows).len(), 2);
            assert_eq!(rows[1].status, "running");
        }
    }
}
