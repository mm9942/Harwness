use super::WriterGate;

#[test]
fn a_window_needs_acknowledgment_of_its_exact_writer_epoch() {
    let mut gate = WriterGate::new(7);
    assert!(gate.focus(6).is_none());
    let lease = gate.focus(7).unwrap();
    assert!(!gate.permits(lease, 7));
    assert!(!gate.displayed(lease, 8));
    assert!(gate.displayed(lease, 7));
    assert!(gate.permits(lease, 7));
}

#[test]
fn refocus_and_permanent_retirement_discard_late_input() {
    let mut gate = WriterGate::new(7);
    let old = gate.focus(7).unwrap();
    assert!(gate.displayed(old, 7));
    gate.blur();
    let new = gate.focus(7).unwrap();
    assert_ne!(old, new);
    assert!(!gate.permits(old, 7));
    assert!(!gate.displayed(old, 7));
    assert!(gate.displayed(new, 7));
    gate.retire();
    assert!(!gate.permits(new, 7));
    assert!(gate.focus(7).is_none());
}
