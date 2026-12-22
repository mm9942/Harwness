//! A pending question is not an incident. Only the current owner knows the
//! number of distinct open incidents. Export counts are historical evidence.

use crate::i18n::{tr, tr_args};

pub(super) fn incidents(current: bool, open: Option<u32>) -> String {
    let count = match (current, open) {
        (true, Some(value)) => value.to_string(),
        _ => tr("common.unknown", "Unknown").to_owned(),
    };
    tr_args(
        "activity_chrome.dod_incidents",
        "Open triage incidents · {count}",
        &[("count", &count)],
    )
}

pub(super) fn retained(verified: bool, counts: Option<[u64; 6]>) -> String {
    let Some([critical, high, medium, low, info, other]) = counts.filter(|_| verified) else {
        return tr(
            "activity_chrome.dod_severity_unknown",
            "Retained findings by severity · Unknown",
        )
        .to_owned();
    };
    tr_args(
        "activity_chrome.dod_severity",
        "Retained findings · Critical {critical} · High {high} · Medium {medium} · Low {low} · Info {info} · Other {other}",
        &[
            ("critical", &critical.to_string()),
            ("high", &high.to_string()),
            ("medium", &medium.to_string()),
            ("low", &low.to_string()),
            ("info", &info.to_string()),
            ("other", &other.to_string()),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::with_language;
    use harw_config::UiLanguage;

    #[test]
    fn unavailable_or_stale_owner_never_conveys_an_empty_inbox() {
        with_language(UiLanguage::German, || {
            assert_eq!(incidents(true, Some(0)), "Offene Triage-Vorfälle · 0");
            assert_eq!(incidents(true, Some(3)), "Offene Triage-Vorfälle · 3");
            let unknown = "Offene Triage-Vorfälle · Unbekannt";
            assert_eq!(incidents(true, None), unknown);
            assert_eq!(incidents(false, Some(0)), unknown);
            assert_eq!(incidents(false, Some(3)), unknown);
        });
    }

    #[test]
    fn only_a_verified_export_supplies_all_six_counts() {
        with_language(UiLanguage::English, || {
            let unknown = "Retained findings by severity · Unknown";
            assert_eq!(retained(true, None), unknown);
            assert_eq!(retained(false, Some([0; 6])), unknown);
            assert_eq!(retained(true, Some([0; 6])).matches(" 0").count(), 6);
            assert_eq!(
                retained(true, Some([5, 4, 3, 2, 1, 0])),
                "Retained findings · Critical 5 · High 4 · Medium 3 · Low 2 · Info 1 · Other 0"
            );
        });
    }
}
