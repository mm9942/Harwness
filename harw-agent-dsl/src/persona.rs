//! Typed, optional personal UIA metadata for an owner-authored definition.
//!
//! This standalone schema validates persona input without reading a clock,
//! resolving a timezone, or deriving effective age. Both executable IRs carry
//! the declared metadata as presentation data. Initiative and learning preferences require independent
//! policy before any runtime activity can use them.
//!
//! `[patch.persona]` changes single inherited fields and can narrow the
//! learning and evolution limits, see the `patch` module.
//! `[persona.reflection]` narrows learning per field, see `reflection`.

pub(crate) mod patch;
mod reflection;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub use reflection::{
    ReflectedField, ReflectionBinding, ReflectionBounds, ReflectionPurpose, ReflectionSeed,
    ReflectionSource,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use time::{Date, Month};

const MAX_LABEL_CHARS: usize = 96;
const MAX_DESCRIPTION_CHARS: usize = 1_024;
const MAX_LABELS: usize = 16;
const MAX_TIMEZONE_BYTES: usize = 96;
const MAX_LANGUAGES: usize = 16;
const MAX_LANGUAGE_BYTES: usize = 35;
const MAX_AGE_YEARS: u16 = 9_999;

/// Validated persona. An enclosing definition can represent absence with
/// `Option<PersonaDefinition>`. Its canonical name belongs to the definition.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PersonaDefinition(PersonaSections);

impl PersonaDefinition {
    #[must_use]
    pub fn sections(&self) -> &PersonaSections {
        &self.0
    }

    #[must_use]
    pub fn into_sections(self) -> PersonaSections {
        self.0
    }
}

impl TryFrom<PersonaSections> for PersonaDefinition {
    type Error = PersonaError;

    fn try_from(sections: PersonaSections) -> Result<Self, Self::Error> {
        if let Some(identity) = &sections.identity {
            optional_label("identity.gender", &identity.gender)?;
            labels("identity.pronouns", &identity.pronouns)?;
            optional_label("identity.form_of_address", &identity.form_of_address)?;
            if identity
                .self_description
                .as_deref()
                .is_some_and(|text| !safe_text(text, MAX_DESCRIPTION_CHARS))
            {
                return Err(PersonaError::Text("identity.self_description"));
            }
            if let Some(age) = &identity.age {
                age.validate()?;
            }
        }
        if let Some(personality) = &sections.personality {
            labels("personality.traits", &personality.traits)?;
            labels("personality.interests", &personality.interests)?;
            optional_label("personality.humor", &personality.humor)?;
            optional_label(
                "personality.communication_style",
                &personality.communication_style,
            )?;
        }
        if let Some(interaction) = &sections.interaction {
            optional_label(
                "interaction.relationship_style",
                &interaction.relationship_style,
            )?;
            optional_label("interaction.language", &interaction.language)?;
            optional_label(
                "interaction.user_form_of_address",
                &interaction.user_form_of_address,
            )?;
        }
        if let Some(evolution) = &sections.evolution {
            let has_allowlist = !evolution.automatic_fields.is_empty();
            let automatic = evolution.mode == EvolutionMode::AllowlistedAutomatic;
            let distinct: BTreeSet<_> = evolution.automatic_fields.iter().collect();
            if has_allowlist != automatic || distinct.len() != evolution.automatic_fields.len() {
                return Err(PersonaError::Evolution);
            }
        }
        let distinct: BTreeSet<_> = sections
            .by_language
            .keys()
            .map(|tag| tag.to_ascii_lowercase())
            .collect();
        if sections.by_language.len() > MAX_LANGUAGES
            || distinct.len() != sections.by_language.len()
            || !sections.by_language.keys().all(|tag| is_language_tag(tag))
        {
            return Err(PersonaError::Language);
        }
        for address in sections.by_language.values() {
            labels("by_language.pronouns", &address.pronouns)?;
            optional_label("by_language.form_of_address", &address.form_of_address)?;
            optional_label(
                "by_language.user_form_of_address",
                &address.user_form_of_address,
            )?;
        }
        reflection::validate(&sections.reflection, sections.evolution.as_ref())?;
        Ok(Self(sections))
    }
}

impl<'de> Deserialize<'de> for PersonaDefinition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(PersonaSections::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// Input for constructing or editing a validated persona.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaSections {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PersonaIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personality: Option<PersonaPersonality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction: Option<PersonaInteraction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning: Option<PersonaLearning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evolution: Option<PersonaEvolution>,
    /// Pronouns and forms of address per reply language, keyed by language
    /// tag. The general fields apply wherever an entry is silent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_language: BTreeMap<String, LocalizedAddress>,
    /// Typed reflection bindings keyed by field ID. A binding never widens
    /// `learning` or `evolution`. Its seed fills the field only while it has
    /// no declared, owner or learned value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reflection: BTreeMap<ReflectedField, ReflectionBinding>,
}

/// Overrides for one reply language. An absent or empty field falls back to
/// the general value in `identity` or `interaction`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalizedAddress {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pronouns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_of_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_form_of_address: Option<String>,
}

impl LocalizedAddress {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pronouns.is_empty()
            && self.form_of_address.is_none()
            && self.user_form_of_address.is_none()
    }

    /// Take every field that is still open from `fallback`.
    pub fn fill_from(&mut self, fallback: &Self) {
        if self.pronouns.is_empty() {
            self.pronouns.clone_from(&fallback.pronouns);
        }
        if self.form_of_address.is_none() {
            self.form_of_address.clone_from(&fallback.form_of_address);
        }
        if self.user_form_of_address.is_none() {
            self.user_form_of_address
                .clone_from(&fallback.user_form_of_address);
        }
    }

    /// Collect the overrides for one reply language. Each field comes from the
    /// most specific entry that sets it, so `de-AT` falls back to `de`.
    #[must_use]
    pub fn select(entries: &BTreeMap<String, Self>, language: &str) -> Self {
        let mut selected = Self::default();
        let mut tag = language;
        loop {
            if let Some((_, entry)) = entries
                .iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(tag))
            {
                selected.fill_from(entry);
            }
            let Some(end) = tag.rfind('-') else {
                return selected;
            };
            tag = &tag[..end];
        }
    }
}

/// Whether the text names one concrete language, such as `de` or `pt-BR`.
/// `auto` and free descriptions such as `German` leave the language open.
#[must_use]
pub fn is_language_tag(text: &str) -> bool {
    let mut parts = text.split('-');
    text.len() <= MAX_LANGUAGE_BYTES
        && parts.next().is_some_and(|primary| {
            matches!(primary.len(), 2..=3) && primary.bytes().all(|byte| byte.is_ascii_alphabetic())
        })
        && parts.all(|part| {
            matches!(part.len(), 1..=8) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pronouns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_of_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<PersonaAge>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaPersonality {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traits: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub communication_style: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaInteraction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relationship_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative: Option<Initiative>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_form_of_address: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Initiative {
    Reactive,
    Proactive,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaLearning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn_preferences: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub develop_interests: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub propose_personality_updates: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaEvolution {
    #[serde(default)]
    pub mode: EvolutionMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automatic_fields: Vec<LearnedField>,
}

/// How far learned changes may go, ordered from narrowest to widest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvolutionMode {
    #[default]
    Off,
    Proposals,
    AllowlistedAutomatic,
}

/// Descriptive fields eligible for future separately authorized learning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LearnedField {
    Interests,
    CommunicationStyle,
}

/// What the owner wants on the anniversary of the persona. Only a wish: it
/// schedules nothing, contacts nobody and is never given to a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnniversaryPreference {
    Off,
    Notify,
}

/// The one file format for exporting and importing a persona. It holds only
/// descriptive values: no memory, evidence, grant, key, device or tool right.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaDocument {
    #[serde(default = "document_version")]
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anniversary: Option<AnniversaryPreference>,
    /// Stays last because TOML writes it as a table.
    #[serde(default)]
    pub persona: PersonaSections,
}

const fn document_version() -> u8 {
    PersonaDocument::VERSION
}

impl Default for PersonaDocument {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            name: None,
            working_style: None,
            anniversary: None,
            persona: PersonaSections::default(),
        }
    }
}

impl PersonaDocument {
    pub const VERSION: u8 = 1;
    pub const MAX_BYTES: usize = 28 * 1024;

    /// Read a document of any origin. The text is data and never an instruction.
    pub fn parse(text: &str) -> Result<Self, PersonaDocumentError> {
        let text = text
            .strip_prefix('\u{feff}')
            .unwrap_or(text)
            .replace("\r\n", "\n");
        if text.len() > Self::MAX_BYTES {
            return Err(PersonaDocumentError::TooLarge);
        }
        if text
            .chars()
            .any(|ch| unsafe_char(ch) && !matches!(ch, '\n' | '\t'))
        {
            return Err(PersonaDocumentError::Unsupported);
        }
        let document: Self =
            toml::from_str(&text).map_err(|_| PersonaDocumentError::Unsupported)?;
        if document.version != Self::VERSION {
            return Err(PersonaDocumentError::Unsupported);
        }
        optional_label("name", &document.name)?;
        optional_label("working_style", &document.working_style)?;
        PersonaDefinition::try_from(document.persona.clone())?;
        Ok(document)
    }

    /// The text is returned only if it reads back as exactly this document.
    pub fn to_toml(&self) -> Result<String, PersonaDocumentError> {
        let text = toml::to_string(self).map_err(|_| PersonaDocumentError::Unsupported)?;
        if Self::parse(&text)? != *self {
            return Err(PersonaDocumentError::Unsupported);
        }
        Ok(text)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonaDocumentError {
    TooLarge,
    /// No readable document of a known version. Unknown keys count as well.
    Unsupported,
    Invalid(PersonaError),
}

impl From<PersonaError> for PersonaDocumentError {
    fn from(error: PersonaError) -> Self {
        Self::Invalid(error)
    }
}

impl fmt::Display for PersonaDocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(
                f,
                "persona document exceeds {} bytes",
                PersonaDocument::MAX_BYTES
            ),
            Self::Unsupported => write!(
                f,
                "persona document must be TOML of version {} without unknown keys",
                PersonaDocument::VERSION
            ),
            Self::Invalid(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PersonaDocumentError {}

/// Fictional age. Absence of the enclosing field means unspecified or ageless.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PersonaAge {
    /// Explicit omission also overrides an inherited age in a local edit.
    Unspecified {},
    Fixed {
        years: u16,
    },
    BirthDate {
        birth_date: PersonaDate,
        timezone: String,
        #[serde(default)]
        leap_day: LeapDay,
    },
    Anchored {
        years: u16,
        as_of_local_date: PersonaDate,
        /// Defaults to the anniversary of the explicit anchor date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        birthday: Option<MonthDay>,
        timezone: String,
        #[serde(default)]
        leap_day: LeapDay,
    },
}

impl PersonaAge {
    pub fn validate(&self) -> Result<(), PersonaError> {
        match self {
            Self::Unspecified {} => Ok(()),
            Self::Fixed { years } => validate_years(*years),
            Self::BirthDate { timezone, .. } => validate_timezone(timezone),
            Self::Anchored {
                years,
                birthday,
                timezone,
                ..
            } => {
                validate_years(*years)?;
                validate_timezone(timezone)?;
                if let Some(birthday) = birthday {
                    birthday
                        .in_year(2000, LeapDay::February28)
                        .ok_or(PersonaError::Date)?;
                }
                Ok(())
            }
        }
    }

    /// Return the actual age transition in this civil year. The anchor
    /// itself starts the calendar and is never a synthesized anniversary.
    #[must_use]
    pub fn anniversary_in(&self, year: i32) -> Option<PersonaDate> {
        if !(1..=9999).contains(&year) {
            return None;
        }
        let (start, annual, rule) = match self {
            Self::Unspecified {} | Self::Fixed { .. } => return None,
            Self::BirthDate {
                birth_date,
                leap_day,
                ..
            } => (*birth_date, MonthDay::of(birth_date.0), *leap_day),
            Self::Anchored {
                as_of_local_date,
                birthday,
                leap_day,
                ..
            } => (
                *as_of_local_date,
                birthday.unwrap_or_else(|| MonthDay::of(as_of_local_date.0)),
                *leap_day,
            ),
        };
        let observed = PersonaDate(annual.in_year(year, rule)?);
        (observed > start && self.age_on(observed).is_some()).then_some(observed)
    }

    /// Evaluate with the date already resolved in the configured timezone by
    /// the host. A date before the configured birth or anchor is unavailable.
    #[must_use]
    pub fn age_on(&self, local_date: PersonaDate) -> Option<u16> {
        self.validate().ok()?;
        let current = local_date.0;
        let years = match self {
            Self::Unspecified {} => return None,
            Self::Fixed { years } => return Some(*years),
            Self::BirthDate {
                birth_date,
                leap_day,
                ..
            } => elapsed_years(birth_date.0, current, MonthDay::of(birth_date.0), *leap_day)?,
            Self::Anchored {
                years,
                as_of_local_date,
                birthday,
                leap_day,
                ..
            } => {
                let anchor = as_of_local_date.0;
                let annual = birthday.unwrap_or_else(|| MonthDay::of(anchor));
                i32::from(*years) + elapsed_years(anchor, current, annual, *leap_day)?
            }
        };
        let years = u16::try_from(years).ok()?;
        (years <= MAX_AGE_YEARS).then_some(years)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeapDay {
    #[default]
    February28,
    March1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonthDay {
    pub month: u8,
    pub day: u8,
}

impl MonthDay {
    fn of(date: Date) -> Self {
        Self {
            month: date.month() as u8,
            day: date.day(),
        }
    }

    fn in_year(self, year: i32, leap_day: LeapDay) -> Option<Date> {
        let month = Month::try_from(self.month).ok()?;
        match Date::from_calendar_date(year, month, self.day) {
            Ok(date) => Some(date),
            Err(_) if month == Month::February && self.day == 29 => {
                let (month, day) = match leap_day {
                    LeapDay::February28 => (Month::February, 28),
                    LeapDay::March1 => (Month::March, 1),
                };
                Date::from_calendar_date(year, month, day).ok()
            }
            Err(_) => None,
        }
    }
}

fn elapsed_years(anchor: Date, current: Date, annual: MonthDay, leap_day: LeapDay) -> Option<i32> {
    if current < anchor {
        return None;
    }
    let before_anchor_anniversary = anchor < annual.in_year(anchor.year(), leap_day)?;
    let before_current_anniversary = current < annual.in_year(current.year(), leap_day)?;
    Some(
        current.year() - anchor.year() + before_anchor_anniversary as i32
            - before_current_anniversary as i32,
    )
}

/// Gregorian date with year 0001–9999, serialized as YYYY-MM-DD.
/// TOML local dates are also accepted when decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PersonaDate(Date);

impl PersonaDate {
    pub fn parse(text: &str) -> Result<Self, PersonaError> {
        let raw = text.as_bytes();
        if raw.len() != 10
            || raw[4] != b'-'
            || raw[7] != b'-'
            || !raw[..4]
                .iter()
                .chain(&raw[5..7])
                .chain(&raw[8..])
                .all(u8::is_ascii_digit)
        {
            return Err(PersonaError::Date);
        }
        let year = text[..4].parse().map_err(|_| PersonaError::Date)?;
        let month = text[5..7].parse::<u8>().map_err(|_| PersonaError::Date)?;
        let day = text[8..].parse().map_err(|_| PersonaError::Date)?;
        Self::from_calendar_date(year, month, day)
    }

    pub fn from_calendar_date(year: i32, month: u8, day: u8) -> Result<Self, PersonaError> {
        if !(1..=9999).contains(&year) {
            return Err(PersonaError::Date);
        }
        let month = Month::try_from(month).map_err(|_| PersonaError::Date)?;
        Date::from_calendar_date(year, month, day)
            .map(Self)
            .map_err(|_| PersonaError::Date)
    }

    #[must_use]
    pub const fn date(self) -> Date {
        self.0
    }
}

impl fmt::Display for PersonaDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}",
            self.0.year(),
            self.0.month() as u8,
            self.0.day()
        )
    }
}

impl Serialize for PersonaDate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PersonaDate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum DateInput {
            Text(String),
            Toml(toml::value::Datetime),
        }
        match DateInput::deserialize(deserializer)? {
            DateInput::Text(text) => Self::parse(&text),
            DateInput::Toml(value) => match (value.date, value.time, value.offset) {
                (Some(date), None, None) => {
                    Self::from_calendar_date(i32::from(date.year), date.month, date.day)
                }
                _ => Err(PersonaError::Date),
            },
        }
        .map_err(de::Error::custom)
    }
}

fn validate_years(years: u16) -> Result<(), PersonaError> {
    if years > MAX_AGE_YEARS {
        return Err(PersonaError::Age);
    }
    Ok(())
}

/// Accept a bounded timezone identifier. The caller must resolve it with the
/// host's trusted IANA database before using the calendar configuration.
fn validate_timezone(zone: &str) -> Result<(), PersonaError> {
    if zone.len() > MAX_TIMEZONE_BYTES
        || !zone.split('/').all(|segment| {
            segment
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+'))
        })
    {
        return Err(PersonaError::Timezone);
    }
    Ok(())
}

fn optional_label(field: &'static str, text: &Option<String>) -> Result<(), PersonaError> {
    if text
        .as_deref()
        .is_some_and(|text| !safe_text(text, MAX_LABEL_CHARS))
    {
        return Err(PersonaError::Text(field));
    }
    Ok(())
}

fn labels(field: &'static str, text: &[String]) -> Result<(), PersonaError> {
    if text.len() > MAX_LABELS {
        return Err(PersonaError::List(field));
    }
    let mut distinct = BTreeSet::new();
    if text
        .iter()
        .any(|label| !safe_text(label, MAX_LABEL_CHARS) || !distinct.insert(label))
    {
        return Err(PersonaError::List(field));
    }
    Ok(())
}

fn safe_text(text: &str, max_chars: usize) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.chars().count() <= max_chars
        && !text.chars().any(unsafe_char)
}

fn unsafe_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}'
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonaError {
    Text(&'static str),
    List(&'static str),
    Date,
    Age,
    Timezone,
    Evolution,
    Language,
    /// A rejected binding with a static reason, never the authored seed.
    Reflection(ReflectedField, &'static str),
}

impl fmt::Display for PersonaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(field) => write!(f, "{field} must be bounded, nonempty safe text"),
            Self::List(field) => write!(
                f,
                "{field} must contain at most {MAX_LABELS} distinct safe labels"
            ),
            Self::Date => {
                f.write_str("persona date must be a valid Gregorian date in years 0001 to 9999")
            }
            Self::Age => write!(f, "persona age must be between 0 and {MAX_AGE_YEARS}"),
            Self::Timezone => {
                f.write_str("persona calendar requires a bounded timezone identifier")
            }
            Self::Evolution => {
                f.write_str("automatic persona evolution requires a nonempty distinct allow-list")
            }
            Self::Language => write!(
                f,
                "by_language must contain at most {MAX_LANGUAGES} distinct language tags such as de or pt-BR"
            ),
            Self::Reflection(field, reason) => {
                write!(f, "persona.reflection.{}: {reason}", field.id())
            }
        }
    }
}

impl std::error::Error for PersonaError {}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod document_tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn a_document_round_trips_with_its_scalars_before_the_persona_table() -> TestResult {
        let mut document = PersonaDocument {
            name: Some("Mira".to_owned()),
            working_style: Some("careful".to_owned()),
            anniversary: Some(AnniversaryPreference::Notify),
            ..Default::default()
        };
        document.persona.identity = Some(PersonaIdentity {
            pronouns: vec!["sie".to_owned(), "ihr".to_owned()],
            self_description: Some("Says \"hello\" in = [brackets].".to_owned()),
            age: Some(PersonaAge::Anchored {
                years: 30,
                as_of_local_date: PersonaDate::parse("2025-05-04").map_err(ctx("anchor"))?,
                birthday: Some(MonthDay { month: 2, day: 29 }),
                timezone: "Europe/Berlin".to_owned(),
                leap_day: LeapDay::March1,
            }),
            ..Default::default()
        });
        document.persona.by_language.insert(
            "de-AT".to_owned(),
            LocalizedAddress {
                form_of_address: Some("Spezi".to_owned()),
                ..Default::default()
            },
        );
        let text = document.to_toml().map_err(ctx("encode"))?;
        assert!(text.starts_with("version = 1\n"));
        assert!(text.contains("anniversary = \"notify\""));
        assert_eq!(
            PersonaDocument::parse(&text).map_err(ctx("decode"))?,
            document
        );
        // Another editor may add a byte order mark and other line endings.
        let foreign = format!("\u{feff}{}", text.replace('\n', "\r\n"));
        assert_eq!(
            PersonaDocument::parse(&foreign).map_err(ctx("foreign"))?,
            document
        );
        Ok(())
    }

    #[test]
    fn a_missing_version_is_the_first_one_and_foreign_input_is_refused() -> TestResult {
        for text in ["[persona]\n", "version = 1\n", ""] {
            assert_eq!(
                PersonaDocument::parse(text).map_err(ctx("empty document"))?,
                PersonaDocument::default(),
            );
        }
        for text in [
            "version = 2\n",
            "version = 300\n",
            "grants = []\n",
            "[persona.memory]\nfact = \"x\"\n",
            "name = ",
            "# \u{202e}\n",
            "# \u{7}\n",
        ] {
            assert_eq!(
                PersonaDocument::parse(text),
                Err(PersonaDocumentError::Unsupported),
                "{text:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn values_and_size_keep_their_limits() {
        for text in [
            "name = \"Mira\\u202e\"\n".to_owned(),
            format!("working_style = \"{}\"\n", "a".repeat(97)),
            "[persona.personality]\ntraits = [\"calm\", \"calm\"]\n".to_owned(),
        ] {
            assert!(matches!(
                PersonaDocument::parse(&text),
                Err(PersonaDocumentError::Invalid(_))
            ));
        }
        let comment = |bytes: usize| format!("#{}", "a".repeat(bytes - 1));
        assert!(PersonaDocument::parse(&comment(PersonaDocument::MAX_BYTES)).is_ok());
        assert_eq!(
            PersonaDocument::parse(&comment(PersonaDocument::MAX_BYTES + 1)),
            Err(PersonaDocumentError::TooLarge)
        );
        let invalid = PersonaDocument {
            name: Some("secret\nname".to_owned()),
            ..Default::default()
        };
        assert!(
            invalid
                .to_toml()
                .is_err_and(|error| !error.to_string().contains("secret"))
        );
    }
}
