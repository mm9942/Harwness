pub(super) fn page_range(total: usize, rows: usize, requested: usize) -> (usize, usize, usize) {
    let count = total.div_ceil(rows).max(1);
    let start = requested.min(count - 1) * rows;
    (start, start.saturating_add(rows).min(total), count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaches_rows_beyond_a_u16_offset() {
        let boundary = usize::from(u16::MAX) + 1;
        assert_eq!(
            page_range(boundary + 13, 16, boundary / 16),
            (boundary, boundary + 13, boundary / 16 + 1,)
        );
    }

    #[test]
    fn clamps_an_excessive_page_to_the_last_nonempty_page() {
        assert_eq!(page_range(31, 6, usize::MAX), (30, 31, 6));
        assert_eq!(page_range(0, 6, usize::MAX), (0, 0, 1));
    }
}
