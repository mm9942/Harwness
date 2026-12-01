//! The exact Open receipt shown before the terminal worker submits its request.

use harw_protocol::terminal::TerminalSize;
use ratatui::{layout::Rect, widgets::Paragraph};
use tokio::sync::oneshot;

pub(super) struct Opening {
    pub(super) request: String,
    pub(super) node: String,
    pub(super) profile: String,
    pub(super) account: String,
    pub(super) size: TerminalSize,
    pub(super) displayed: Option<oneshot::Sender<()>>,
}

/// The tab bar and status footer can cover the first and last frame rows.
pub(super) fn opening_body(frame: Rect) -> Rect {
    Rect::new(
        frame.x,
        frame.y.saturating_add(1),
        frame.width,
        frame.height.saturating_sub(2),
    )
}

impl Opening {
    pub(super) fn paragraph(&self, alias: &str) -> Paragraph<'static> {
        Paragraph::new(format!(
            "Host {alias}\nPinned node {}\nAccount {}\nProfile {}\nSize {} rows x {} cols\nOpen request {}",
            self.node, self.account, self.profile, self.size.rows, self.size.cols, self.request,
        ))
    }

    pub(super) fn fits(paragraph: &Paragraph<'_>, body: Rect) -> bool {
        body.width != 0
            && paragraph.line_width() <= usize::from(body.width)
            && paragraph.line_count(body.width) <= usize::from(body.height)
    }

    pub(super) fn observed_after_draw(&mut self, alias: &str, frame: Rect) {
        if self.displayed.is_some()
            && Self::fits(&self.paragraph(alias), opening_body(frame))
            && let Some(displayed) = self.displayed.take()
        {
            let _ = displayed.send(());
        }
    }
}

#[cfg(test)]
mod tests;
