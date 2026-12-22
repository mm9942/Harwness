//! Typed, optional personal UIA metadata for an owner-authored definition.
//!
//! This standalone schema validates persona input without reading a clock,
//! resolving a timezone, or deriving effective age. Both executable IRs carry
//! the declared metadata as presentation data. Initiative and learning preferences require independent
//! policy before any runtime activity can use them.

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use time::{Date, Month};

const MAX_LABEL_CHARS: usize = 96;
const MAX_DESCRIPTION_CHARS: usize = 1_024;
const MAX_LABELS: usize = 16;
const MAX_TIMEZONE_BYTES: usize = 96;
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
        && text.chars().all(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonaError {
    Text(&'static str),
    List(&'static str),
    Date,
    Age,
    Timezone,
    Evolution,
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
        }
    }
}

impl std::error::Error for PersonaError {}

#[cfg(test)]
mod tests;
