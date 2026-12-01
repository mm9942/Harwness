use super::*;
use ratatui::buffer::Buffer;
use ratatui::widgets::Widget as _;
use tokio::sync::oneshot::error::TryRecvError;

fn receipt() -> (Opening, oneshot::Receiver<()>) {
    let (displayed, observed) = oneshot::channel();
    let open = Opening {
        request: "0123456789abcdef0123456789abcdef".into(),
        node: "pinned-production-node".into(),
        profile: "maintenance".into(),
        account: "harw_terminal".into(),
        size: TerminalSize { rows: 22, cols: 76 },
        displayed: Some(displayed),
    };
    (open, observed)
}

#[test]
fn clipped_open_receipt_never_confirms_submission() {
    let (mut opening, mut observed) = receipt();
    for area in [
        Rect::new(0, 0, 80, 1),
        Rect::new(0, 0, 80, 7),
        Rect::new(0, 0, 31, 24),
    ] {
        opening.observed_after_draw("production", area);
        assert_eq!(observed.try_recv(), Err(TryRecvError::Empty));
    }
}

#[test]
fn exact_open_receipt_and_source_fit_the_rendered_area_before_confirmation() {
    let (mut opening, mut observed) = receipt();
    let frame = Rect::new(4, 3, 80, 8);
    let area = opening_body(frame);
    let mut buffer = Buffer::empty(area);
    opening.paragraph("production").render(area, &mut buffer);
    for (row, expected) in [
        (0, "production"),
        (1, "pinned-production-node"),
        (2, "harw_terminal"),
        (3, "maintenance"),
        (4, "22 rows x 76 cols"),
        (5, "0123456789abcdef0123456789abcdef"),
    ] {
        let line: String = (area.left()..area.right())
            .map(|column| buffer[(column, area.top() + row)].symbol())
            .collect();
        assert!(
            line.contains(expected),
            "{line:?} does not contain {expected:?}"
        );
    }
    opening.observed_after_draw("production", frame);
    assert_eq!(observed.try_recv(), Ok(()));
}
