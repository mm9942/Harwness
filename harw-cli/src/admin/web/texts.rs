//! The texts of the request pages in the four supported languages.
//!
//! `texts.json` maps every key to complete sentences. Names, IDs and other
//! values are inserted, never translated.

use std::{collections::BTreeMap, sync::OnceLock};

use http::{HeaderMap, header};
use serde::Deserialize;

use super::esc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) en: String,
    pub(super) de: String,
    pub(super) es: String,
    pub(super) fr: String,
}

pub(super) fn catalog() -> &'static BTreeMap<String, Entry> {
    static CATALOG: OnceLock<BTreeMap<String, Entry>> = OnceLock::new();
    CATALOG.get_or_init(|| serde_json::from_str(include_str!("texts.json")).unwrap_or_default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lang {
    En,
    De,
    Es,
    Fr,
}

impl Lang {
    /// The first supported language the browser names, otherwise German like
    /// the rest of the admin pages.
    pub(super) fn accepted(headers: &HeaderMap) -> Self {
        headers
            .get_all(header::ACCEPT_LANGUAGE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .find_map(|entry| {
                let tag = entry.split(';').next()?.trim();
                let primary = tag.split('-').next()?.to_ascii_lowercase();
                match primary.as_str() {
                    "en" => Some(Self::En),
                    "de" => Some(Self::De),
                    "es" => Some(Self::Es),
                    "fr" => Some(Self::Fr),
                    _ => None,
                }
            })
            .unwrap_or(Self::De)
    }

    pub(super) const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::De => "de",
            Self::Es => "es",
            Self::Fr => "fr",
        }
    }

    /// The unescaped text. A missing key shows itself instead of nothing.
    pub(super) fn raw(self, key: &'static str) -> &'static str {
        let Some(entry) = catalog().get(key) else {
            return key;
        };
        match self {
            Self::En => &entry.en,
            Self::De => &entry.de,
            Self::Es => &entry.es,
            Self::Fr => &entry.fr,
        }
    }

    /// The text for HTML.
    pub(super) fn text(self, key: &'static str) -> String {
        esc(self.raw(key))
    }

    /// The text for HTML with `{name}` replaced by values that are already
    /// escaped.
    pub(super) fn fill(self, key: &'static str, values: &[(&str, &str)]) -> String {
        substitute(&self.text(key), values)
    }

    /// The unescaped text with unescaped values.
    pub(super) fn plain(self, key: &'static str, values: &[(&str, &str)]) -> String {
        substitute(self.raw(key), values)
    }
}

/// One pass, so that an inserted value is never searched for placeholders.
fn substitute(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let (before, tail) = rest.split_at(start);
        out.push_str(before);
        let found = tail.find('}').and_then(|end| {
            let name = tail.get(1..end)?;
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value, end + 1))
        });
        let (text, used) = found.unwrap_or(("{", 1));
        out.push_str(text);
        rest = tail.get(used..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}
