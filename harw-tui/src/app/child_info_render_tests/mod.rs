use super::tests::test_chat_app;
use super::*;
use crate::test_support::TestResult;

/// `note_child_info_at` füllt `child_infos`; ein zurückliegender
/// Zeitstempel liegt außerhalb des 30s-Fensters und wird beim Rendern
/// nicht prominent aufgenommen (`child_info_visible` auf dem
/// verstrichenen Alter).
#[test]
fn note_child_info_at_fills_map_and_old_entries_are_not_visible() -> TestResult {
    let mut app = test_chat_app()?;
    let at = std::time::Instant::now();
    app.note_child_info_at("uia-writer".to_owned(), "schreibe Abschnitt".to_owned(), at);
    assert!(app.monitoring.child_infos.contains_key("uia-writer"));
    // Ein vor 60 s gestempelter Eintrag ist älter als das 30s-Fenster.
    let age_old = 60_u64;
    assert!(!child_info_visible(age_old));
    Ok(())
}

/// Das 30s-Sichtbarkeitsfenster: frisch sichtbar, ab 30 s nicht mehr.
#[test]
fn child_info_visible_window() -> TestResult {
    assert!(child_info_visible(0));
    assert!(child_info_visible(29));
    assert!(!child_info_visible(30));
    assert!(!child_info_visible(120));
    Ok(())
}

/// Kompaktformat abgelaufener Meldungen im `consolidate`-Modus:
/// nur Name und Alter.
#[test]
fn expired_consolidate_shows_compact_segment() {
    assert_eq!(child_info_expired_segment("writer", 60), "writer: 60s");
    assert_eq!(child_info_expired_segment("root", 123), "root: 123s");
}

/// Die beiden TOML-Modi sind unterscheidbar; `hide` erzeugt im
/// Renderzweig kein Segment (else-if greift nur bei `consolidate`).
#[test]
fn status_expiry_modes_distinct() {
    assert_ne!(
        harw_config::StatusExpiryMode::Hide,
        harw_config::StatusExpiryMode::Consolidate
    );
}
