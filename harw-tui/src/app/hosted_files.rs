//! The human-operated Cloud Files pane for one pinned hosted visit.

use std::{cell::Cell, sync::Arc, time::Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use harwness_sdk::{
    CloudDirectory, CloudFileEntry, CloudFileExport, CloudFilesCursor, CloudFilesPage,
};
use ratatui::{
    Frame,
    layout::Rect,
    widgets::{Block, Borders, Paragraph, Wrap},
};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::hosted::{HostedConnector, HostedFilesSource, valid_cloud_download_name};
use crate::sanitize::sanitize_inline as clean;

#[derive(Clone)]
struct Folder {
    label: String,
    directory: CloudDirectory,
}

struct Draft {
    file: CloudFileEntry,
    name: String,
    drawn: Option<Instant>,
}

type Opened = (Arc<dyn HostedFilesSource>, Vec<CloudFileExport>);

enum Update {
    Opened(Result<Opened, String>),
    Exports(Result<Vec<CloudFileExport>, String>),
    Page {
        path: Vec<Folder>,
        reply: Result<CloudFilesPage, String>,
    },
    Saved(Result<String, String>),
}

struct Pending {
    updates: oneshot::Receiver<Update>,
    task: JoinHandle<()>,
}

impl Pending {
    fn start(work: impl Future<Output = Update> + Send + 'static) -> Self {
        let (send, updates) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = send.send(work.await);
        });
        Self { updates, task }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct HostedFiles {
    label: String,
    source: Option<Arc<dyn HostedFilesSource>>,
    pending: Option<Pending>,
    exports: Vec<CloudFileExport>,
    path: Vec<Folder>,
    page: Option<CloudFilesPage>,
    selected: usize,
    draft: Option<Draft>,
    painted: Cell<bool>,
    notice: String,
}

impl std::fmt::Debug for HostedFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedFiles").finish_non_exhaustive()
    }
}

impl HostedFiles {
    pub(super) fn open(connector: Arc<dyn HostedConnector>) -> Self {
        let label = format!("{} · {}", clean(connector.alias()), clean(connector.node()));
        let pending = Pending::start(async move {
            Update::Opened(
                async {
                    let source = connector.files().await?;
                    let exports = source.exports().await?;
                    Ok((source, exports))
                }
                .await,
            )
        });
        Self {
            label,
            source: None,
            pending: Some(pending),
            exports: Vec::new(),
            path: Vec::new(),
            page: None,
            selected: 0,
            draft: None,
            painted: Cell::new(false),
            notice: "Reading authorized exports…".into(),
        }
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        let update = match pending.updates.try_recv() {
            Ok(update) => update,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                self.fail("The Files request ended.".into());
                return true;
            }
        };
        self.pending = None;
        self.notice.clear();
        match update {
            Update::Opened(Ok((source, exports))) => {
                self.source = Some(source);
                self.exports = exports;
            }
            Update::Exports(Ok(exports)) => {
                self.exports = exports;
                self.selected = 0;
            }
            Update::Page {
                path,
                reply: Ok(page),
            } => {
                self.path = path;
                self.page = Some(page);
                self.selected = 0;
            }
            Update::Saved(Ok(path)) => self.notice = format!("Saved {path}"),
            Update::Saved(Err(error)) => self.notice = error,
            Update::Opened(Err(error))
            | Update::Exports(Err(error))
            | Update::Page {
                reply: Err(error), ..
            } => self.fail(error),
        }
        true
    }

    fn fail(&mut self, error: String) {
        self.path.clear();
        self.page = None;
        self.exports.clear();
        self.selected = 0;
        self.notice = format!("{error} · r Refresh or close and reopen /files.");
    }

    fn browse(&mut self, path: Vec<Folder>, after: Option<CloudFilesCursor>) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.notice = "Reading this directory…".into();
        if let Some(directory) = path.last().map(|folder| folder.directory.clone()) {
            self.pending = Some(Pending::start(async move {
                let reply = source.list(directory, after).await;
                Update::Page { path, reply }
            }));
        } else {
            self.path.clear();
            self.page = None;
            self.pending = Some(Pending::start(async move {
                Update::Exports(source.exports().await)
            }));
        }
    }

    fn select_current(&mut self) {
        if let Some(page) = self.page.as_ref() {
            let Some(entry) = page.entries.get(self.selected).cloned() else {
                return;
            };
            if let Some(directory) = entry.directory() {
                let mut path = self.path.clone();
                path.push(Folder {
                    label: entry.label().to_owned(),
                    directory,
                });
                self.browse(path, None);
            } else {
                let name = if valid_cloud_download_name(entry.label()) {
                    entry.label().to_owned()
                } else {
                    String::new()
                };
                self.draft = Some(Draft {
                    file: entry,
                    name,
                    drawn: None,
                });
                self.painted.set(false);
            }
        } else if let Some(export) = self.exports.get(self.selected) {
            self.browse(
                vec![Folder {
                    label: export.label().to_owned(),
                    directory: export.root(),
                }],
                None,
            );
        }
    }

    /// Returns true to close this pane and cancel its visit.
    pub(super) fn key(&mut self, key: KeyEvent, captured: Option<Instant>) -> bool {
        if self.draft.is_some() {
            self.edit_draft(key, captured);
            return false;
        }
        if key.code == KeyCode::Esc {
            if self.pending.is_some() || self.path.is_empty() {
                return true;
            }
            let mut parent = self.path.clone();
            parent.pop();
            self.browse(parent, None);
            return false;
        }
        if self.pending.is_some() {
            return false;
        }
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.rows().saturating_sub(1)),
            KeyCode::Char('r') if key.kind == KeyEventKind::Press => {
                self.browse(self.path.clone(), None)
            }
            KeyCode::Char('n') if key.kind == KeyEventKind::Press => {
                if let Some(cursor) = self.page.as_ref().and_then(|page| page.next.clone()) {
                    self.browse(self.path.clone(), Some(cursor));
                }
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => self.select_current(),
            _ => {}
        }
        false
    }

    fn edit_draft(&mut self, key: KeyEvent, captured: Option<Instant>) {
        if !key.modifiers.is_empty() {
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.draft = None,
            KeyCode::Enter if confirm_key(key, draft.drawn, captured) => {
                if let Some(draft) = self.draft.take()
                    && let Some(source) = self.source.clone()
                {
                    self.notice = "Downloading the verified file…".into();
                    self.pending = Some(Pending::start(async move {
                        Update::Saved(source.save(draft.file, draft.name).await)
                    }));
                }
            }
            KeyCode::Char(c) if !c.is_control() && draft.name.len() + c.len_utf8() <= 200 => {
                draft.name.push(c);
                self.invalidate_draw();
            }
            KeyCode::Backspace => {
                draft.name.pop();
                self.invalidate_draw();
            }
            _ => {}
        }
    }

    pub(super) fn invalidate_draw(&mut self) {
        self.painted.set(false);
        if let Some(draft) = self.draft.as_mut() {
            draft.drawn = None;
        }
    }

    pub(super) fn did_draw(&mut self) {
        if let Some(draft) = self.draft.as_mut() {
            if self.painted.replace(false) {
                draft.drawn.get_or_insert_with(Instant::now);
            } else {
                draft.drawn = None;
            }
        }
    }

    fn rows(&self) -> usize {
        self.page
            .as_ref()
            .map_or(self.exports.len(), |page| page.entries.len())
    }

    fn breadcrumbs(&self) -> String {
        self.path
            .iter()
            .map(|folder| clean(&folder.label))
            .collect::<Vec<_>>()
            .join(" / ")
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let outer = Block::default()
            .borders(Borders::ALL)
            .title(format!("Cloud Files · {}", self.label));
        let inner = outer.inner(area);
        frame.render_widget(outer, area);
        self.painted.set(false);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(draft) = self.draft.as_ref() {
            self.render_confirmation(frame, inner, draft);
            return;
        }
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(2),
        );
        let footer = Rect::new(inner.x, body.bottom(), inner.width, inner.height.min(2));
        let mut lines = vec![if self.path.is_empty() {
            "Authorized exports".into()
        } else {
            self.breadcrumbs()
        }];
        let window = usize::from(body.height).saturating_sub(1);
        let start = self.selected.saturating_sub(window.saturating_sub(1));
        for index in start..(start + window).min(self.rows()) {
            let marker = if index == self.selected { "❯" } else { " " };
            if let Some(page) = &self.page {
                let entry = &page.entries[index];
                let kind = if entry.directory().is_some() {
                    "directory".into()
                } else {
                    entry
                        .size()
                        .map_or_else(|| "size unknown".into(), |size| format!("{size} B"))
                };
                lines.push(format!("{marker} {} · {kind}", clean(entry.label())));
            } else {
                lines.push(format!("{marker} {}", clean(self.exports[index].label())));
            }
        }
        if self.rows() == 0 && self.pending.is_none() && self.notice.is_empty() {
            lines.push("No entries were shared in this view.".into());
        }
        frame.render_widget(Paragraph::new(lines.join("\n")), body);
        let next = if self.page.as_ref().is_some_and(|page| page.next.is_some()) {
            " · n Next page"
        } else {
            ""
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{}\n↑/↓ Select · Enter Open/save · r Refresh{next} · Esc Back",
                clean(&self.notice)
            )),
            footer,
        );
    }

    fn render_confirmation(&self, frame: &mut Frame<'_>, area: Rect, draft: &Draft) {
        let location = self
            .source
            .as_ref()
            .and_then(|source| source.destination(&draft.name).ok());
        let target = location
            .as_deref()
            .map_or_else(|| "Enter one valid filename".to_owned(), clean);
        let text = format!(
            "Worker {}\nExport {}\nFile {} · {}\nRevision {}\n\nLocal filename > {}\nSave to {}\n\nEnter Confirm download · Esc Cancel",
            self.label,
            self.breadcrumbs(),
            clean(draft.file.label()),
            draft
                .file
                .size()
                .map_or_else(|| "size unknown".into(), |size| format!("{size} bytes")),
            clean(draft.file.revision()),
            clean(&draft.name),
            target,
        );
        let confirmation = Paragraph::new(text).wrap(Wrap { trim: false });
        if confirmation.line_count(area.width) <= usize::from(area.height) {
            self.painted.set(location.is_some());
            frame.render_widget(confirmation, area);
        } else {
            frame.render_widget(
                Paragraph::new("Enlarge the viewport to review the full download destination."),
                area,
            );
        }
    }
}

impl Drop for HostedFiles {
    fn drop(&mut self) {
        if let Some(source) = &self.source {
            source.retire();
        }
    }
}

fn confirm_key(key: KeyEvent, drawn: Option<Instant>, captured: Option<Instant>) -> bool {
    key.kind == KeyEventKind::Press
        && key.code == KeyCode::Enter
        && key.modifiers.is_empty()
        && drawn
            .zip(captured)
            .is_some_and(|(painted, typed)| typed >= painted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use std::time::Duration;

    #[test]
    fn cloud_files_save_requires_an_explicit_fresh_enter_after_the_full_draw() {
        let drawn = Instant::now();
        let old = drawn - Duration::from_secs(1);
        let new = drawn + Duration::from_millis(1);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!confirm_key(enter, None, Some(new)));
        assert!(!confirm_key(enter, Some(drawn), Some(old)));
        assert!(!confirm_key(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..enter
            },
            Some(drawn),
            Some(new)
        ));
        assert!(!confirm_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            Some(drawn),
            Some(new)
        ));
        assert!(confirm_key(enter, Some(drawn), Some(new)));
    }

    #[test]
    fn cloud_files_local_name_is_one_inert_component() {
        for name in [
            "",
            ".",
            "..",
            "foo/bar",
            "foo\\bar",
            "a\n.b",
            " name",
            "name ",
            "large\u{202e}exe",
        ] {
            assert!(!valid_cloud_download_name(name));
        }
        assert!(valid_cloud_download_name("report ü.txt"));
    }
}
