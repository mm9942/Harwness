use super::super::screen::VtBuffer;
use super::*;

// At most as much history as the screen has rows, see the note in screen_tests.rs.
fn numbered(rows: u16, lines: usize) -> VtBuffer {
    let mut buffer = VtBuffer::new(rows, 8, 0);
    let text = (0..lines)
        .map(|line| format!("l{line}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    assert!(buffer.push(0, text.as_bytes()));
    buffer
}

fn shown(page: &MobileTerminalText) -> Vec<(u32, &str)> {
    page.rows
        .iter()
        .map(|row| (row.index, row.row.text.trim_end()))
        .collect()
}

#[test]
fn pages_carry_absolute_rows_and_the_metadata_of_the_whole_snapshot() {
    let mut slot = TextSlot::default();
    let epoch = slot.replace(9, numbered(3, 5).freeze()).unwrap();
    assert_eq!(epoch, 1);

    let first = slot.page(epoch, 0, 2).unwrap();
    assert_eq!(shown(&first), [(0, "l0"), (1, "l1")]);
    let last = slot.page(epoch, 2, 10).unwrap();
    assert_eq!(shown(&last), [(2, "l2"), (3, "l3"), (4, "l4")]);
    for page in [first, last] {
        assert_eq!((page.first_row, page.visible_rows), (2, 3));
        assert_eq!((page.total_rows, page.epoch), (5, 1));
        assert_eq!(page.display_epoch, 9);
        assert!(page.complete && !page.alternate_screen);
    }
}

#[test]
fn page_size_is_bounded_and_rows_past_the_end_are_empty() {
    let mut slot = TextSlot::default();
    let epoch = slot.replace(0, numbered(100, 120).freeze()).unwrap();
    let page = slot.page(epoch, 10, u32::MAX).unwrap();
    assert_eq!(page.rows.len(), 64);
    assert_eq!(page.rows[0].index, 10);
    assert_eq!(page.rows[63].index, 73);

    for (from_row, max_rows) in [(0, 0), (120, 1), (u32::MAX, u32::MAX)] {
        let empty = slot.page(epoch, from_row, max_rows).unwrap();
        assert!(empty.rows.is_empty());
        assert_eq!((empty.total_rows, empty.first_row), (120, 20));
    }
}

#[test]
fn later_output_does_not_change_a_held_snapshot() {
    let mut buffer = numbered(3, 5);
    let mut slot = TextSlot::default();
    let epoch = slot.replace(0, buffer.freeze()).unwrap();
    assert!(buffer.push(buffer.offset, b"\r\nl5\x1b[2J"));
    buffer.resize(2, 4);
    let page = slot.page(epoch, 0, 64).unwrap();
    assert_eq!(
        shown(&page),
        [(0, "l0"), (1, "l1"), (2, "l2"), (3, "l3"), (4, "l4")]
    );
    assert_eq!((page.first_row, page.visible_rows), (2, 3));
}

#[test]
fn only_the_current_epoch_reads_or_releases_the_snapshot() {
    let mut slot = TextSlot::default();
    assert!(slot.page(0, 0, 1).is_none());
    let old = slot.replace(0, numbered(3, 1).freeze()).unwrap();
    let current = slot.replace(0, numbered(3, 2).freeze()).unwrap();
    assert_ne!(old, current);
    assert!(slot.page(old, 0, 1).is_none());

    slot.release(old);
    assert!(slot.page(current, 0, 1).is_some());
    slot.release(current);
    assert!(slot.frozen.is_none());
    assert!(slot.page(current, 0, 1).is_none());
}

#[test]
fn clearing_frees_the_text_and_never_reuses_an_epoch() {
    let mut slot = TextSlot::default();
    let first = slot.replace(0, numbered(3, 1).freeze()).unwrap();
    slot.clear();
    assert!(slot.frozen.is_none());
    assert!(slot.page(first, 0, 1).is_none());
    let next = slot.replace(0, numbered(3, 1).freeze()).unwrap();
    assert_ne!(first, next);
    assert!(slot.page(first, 0, 1).is_none());
}

#[test]
fn an_exhausted_epoch_counter_refuses_a_new_snapshot() {
    let mut slot = TextSlot {
        epoch: u64::MAX,
        frozen: None,
    };
    assert!(slot.replace(0, numbered(3, 1).freeze()).is_none());
    assert!(slot.frozen.is_none());
}
