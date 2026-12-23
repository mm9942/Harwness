//! The optional `origin` of a findings export line.
//!
//! # Purpose
//! Says where a finding comes from: the sensor, the listening socket and the
//! process that **all** events behind the finding share. The sentinel never
//! guesses: an absent fact is unknown, and with
//! [`several_sources`](ExportOrigin::several_sources) the sources differ in at
//! least one fact. [`socket_uid`](OriginListener::socket_uid) is the owner of
//! the socket, not proof of the program behind it.
//!
//! # Trust
//! Display evidence only. The `record_digest` of a line is the digest of the
//! stored record and does not cover the origin, so its trust is only that of
//! the verified export file (owner and pinned directory). It never feeds
//! dispatch, scope or process identity, or any grant.
//!
//! # Untrusted input
//! The values come from attacker-influenced observations. An origin above
//! [`MAX_ORIGIN_BYTES`], of the wrong JSON type or with an impossible value is
//! dropped as a whole; the finding line itself is kept. The program name is
//! escaped again and bounded. Unknown keys are ignored and not kept, and an
//! unknown protocol or owner word (newer writer) drops only that fact.
//!
//! # Concurrency
//! Plain data and pure functions; no shared state.

use std::net::IpAddr;

use harw_untrusted_text::escape_line;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::evidence::MAX_EVIDENCE_COMM_CHARS;
use crate::findings::is_sensor_name;

/// Largest accepted `origin`, serialized as compact JSON (2 KiB).
pub const MAX_ORIGIN_BYTES: usize = 2 * 1024;

/// Transport protocol of a listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerProtocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl ListenerProtocol {
    /// Parses the export spelling; `None` for anything else.
    ///
    /// # Examples
    /// ```
    /// use harw_dod_client::ListenerProtocol;
    ///
    /// assert_eq!(ListenerProtocol::from_wire("udp"), Some(ListenerProtocol::Udp));
    /// assert_eq!(ListenerProtocol::from_wire("UDP"), None);
    /// ```
    #[must_use]
    pub fn from_wire(text: &str) -> Option<Self> {
        match text {
            "tcp" => Some(Self::Tcp),
            "udp" => Some(Self::Udp),
            _ => None,
        }
    }

    /// The export spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// What the sensor knows about the process behind a listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenerOwner {
    /// The process is known.
    Resolved,
    /// No process was found, and at least one could not be inspected for lack
    /// of permission.
    NoPermission,
    /// No process was found, or it ended during the lookup.
    NotFound,
}

impl ListenerOwner {
    /// Parses the export spelling; `None` for anything else.
    ///
    /// # Examples
    /// ```
    /// use harw_dod_client::ListenerOwner;
    ///
    /// assert_eq!(
    ///     ListenerOwner::from_wire("no_permission"),
    ///     Some(ListenerOwner::NoPermission)
    /// );
    /// assert_eq!(ListenerOwner::from_wire("root"), None);
    /// ```
    #[must_use]
    pub fn from_wire(text: &str) -> Option<Self> {
        match text {
            "resolved" => Some(Self::Resolved),
            "no_permission" => Some(Self::NoPermission),
            "not_found" => Some(Self::NotFound),
            _ => None,
        }
    }

    /// The export spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::NoPermission => "no_permission",
            Self::NotFound => "not_found",
        }
    }
}

/// Where a finding comes from (see the module documentation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExportOrigin {
    /// Sensor that reported every event behind the finding (1 to 64 ASCII
    /// letters, digits, `-`, `_` or `.`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensor: Option<String>,
    /// The listening socket the finding is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listener: Option<OriginListener>,
    /// The observed process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<OriginProcess>,
    /// `true` when the sources differ in at least one fact.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub several_sources: bool,
}

/// The listening socket of an [`ExportOrigin`]. Every fact is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OriginListener {
    /// Transport protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ListenerProtocol>,
    /// Bound local address; `::` also stands for one service on every IPv4
    /// and IPv6 address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<IpAddr>,
    /// Bound port, never `0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// uid that owns the socket. **Not** proof of the program that opened it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_uid: Option<u32>,
    /// Whether the process behind the socket could be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<ListenerOwner>,
}

/// The observed process of an [`ExportOrigin`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginProcess {
    /// Process id at the observation, never `0`. Ids are reused.
    pub pid: u32,
    /// Escaped program name, at most [`MAX_EVIDENCE_COMM_CHARS`] characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

// Wire form of an origin. The nested objects stay maps here, because serde
// would also read a struct from an array.
#[derive(Deserialize)]
struct RawOrigin {
    #[serde(default)]
    sensor: Option<String>,
    #[serde(default)]
    listener: Option<Map<String, Value>>,
    #[serde(default)]
    process: Option<Map<String, Value>>,
    #[serde(default)]
    several_sources: Option<bool>,
}

// Wire form of a listener before validation.
#[derive(Deserialize)]
struct RawListener {
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    socket_uid: Option<u32>,
    #[serde(default)]
    owner: Option<String>,
}

// Wire form of a process before escaping and bounding.
#[derive(Deserialize)]
struct RawProcess {
    pid: u32,
    #[serde(default)]
    name: Option<String>,
}

impl ExportOrigin {
    /// The origin of an export line, from its raw JSON value.
    ///
    /// # Returns
    /// `None` when the value is not an object, larger than
    /// [`MAX_ORIGIN_BYTES`], or has a value of the wrong type or range.
    pub(crate) fn from_export_value(value: Value) -> Option<Self> {
        if !value.is_object() || serde_json::to_vec(&value).ok()?.len() > MAX_ORIGIN_BYTES {
            return None;
        }
        let raw: RawOrigin = serde_json::from_value(value).ok()?;
        if raw
            .sensor
            .as_deref()
            .is_some_and(|sensor| !is_sensor_name(sensor))
        {
            return None;
        }
        let listener = match raw.listener {
            Some(listener) => Some(OriginListener::from_export_map(listener)?),
            None => None,
        };
        let process = match raw.process {
            Some(process) => Some(OriginProcess::from_export_map(process)?),
            None => None,
        };
        Some(Self {
            sensor: raw.sensor,
            listener,
            process,
            several_sources: raw.several_sources.unwrap_or(false),
        })
    }
}

impl OriginListener {
    fn from_export_map(map: Map<String, Value>) -> Option<Self> {
        let raw: RawListener = serde_json::from_value(Value::Object(map)).ok()?;
        if raw.port == Some(0) {
            return None;
        }
        let address = match raw.address {
            Some(text) => Some(text.parse::<IpAddr>().ok()?),
            None => None,
        };
        Some(Self {
            protocol: raw
                .protocol
                .as_deref()
                .and_then(ListenerProtocol::from_wire),
            address,
            port: raw.port,
            socket_uid: raw.socket_uid,
            owner: raw.owner.as_deref().and_then(ListenerOwner::from_wire),
        })
    }
}

impl OriginProcess {
    fn from_export_map(map: Map<String, Value>) -> Option<Self> {
        let raw: RawProcess = serde_json::from_value(Value::Object(map)).ok()?;
        (raw.pid != 0).then(|| Self {
            pid: raw.pid,
            name: raw
                .name
                .map(|name| escape_line(&name, MAX_EVIDENCE_COMM_CHARS))
                .filter(|name| !name.is_empty()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn full() -> Value {
        json!({
            "sensor": "listener-0",
            "listener": {
                "protocol": "udp",
                "address": "2001:db8::7",
                "port": 5353,
                "socket_uid": 0,
                "owner": "not_found"
            },
            "process": {"pid": 4711, "name": "demo"},
            "several_sources": true
        })
    }

    #[test]
    fn a_complete_origin_keeps_every_fact_and_its_spelling() -> TestResult {
        let origin = ExportOrigin::from_export_value(full()).ok_or("origin")?;
        assert_eq!(
            origin,
            ExportOrigin {
                sensor: Some("listener-0".to_owned()),
                listener: Some(OriginListener {
                    protocol: Some(ListenerProtocol::Udp),
                    address: Some("2001:db8::7".parse()?),
                    port: Some(5353),
                    socket_uid: Some(0),
                    owner: Some(ListenerOwner::NotFound),
                }),
                process: Some(OriginProcess {
                    pid: 4711,
                    name: Some("demo".to_owned()),
                }),
                several_sources: true,
            }
        );
        assert_eq!(serde_json::to_value(&origin)?, full());

        for protocol in [ListenerProtocol::Tcp, ListenerProtocol::Udp] {
            assert_eq!(serde_json::to_value(protocol)?, protocol.as_str());
            assert_eq!(
                ListenerProtocol::from_wire(protocol.as_str()),
                Some(protocol)
            );
        }
        for owner in [
            ListenerOwner::Resolved,
            ListenerOwner::NoPermission,
            ListenerOwner::NotFound,
        ] {
            assert_eq!(serde_json::to_value(owner)?, owner.as_str());
            assert_eq!(ListenerOwner::from_wire(owner.as_str()), Some(owner));
        }
        Ok(())
    }

    #[test]
    fn unknown_facts_stay_absent() -> TestResult {
        let value = json!({"listener": {"port": 8080}});
        let origin = ExportOrigin::from_export_value(value.clone()).ok_or("origin")?;
        assert_eq!(origin.sensor, None);
        assert_eq!(origin.process, None);
        assert!(!origin.several_sources);
        let listener = origin.listener.as_ref().ok_or("listener")?;
        assert_eq!(listener.port, Some(8080));
        assert_eq!(listener.socket_uid, None, "unknown is not uid 0");
        assert_eq!(serde_json::to_value(&origin)?, value);
        assert_eq!(
            ExportOrigin::from_export_value(json!({})),
            Some(ExportOrigin::default())
        );
        Ok(())
    }

    #[test]
    fn a_newer_writer_may_add_keys_and_words() -> TestResult {
        let value = json!({
            "sensor": "listener-0",
            "region": "x",
            "listener": {
                "protocol": "sctp",
                "address": "::1",
                "port": 9,
                "owner": "sandboxed",
                "backlog": 128
            },
            "process": {"pid": 1, "exe": "/usr/bin/demo"}
        });
        let origin = ExportOrigin::from_export_value(value).ok_or("origin")?;
        assert_eq!(
            serde_json::to_value(&origin)?,
            json!({
                "sensor": "listener-0",
                "listener": {"address": "::1", "port": 9},
                "process": {"pid": 1}
            })
        );
        Ok(())
    }

    #[test]
    fn malformed_and_oversized_origins_are_dropped_whole() {
        for bad in [
            Value::Null,
            json!([]),
            json!(["listener-0"]),
            json!("listener-0"),
            json!({"sensor": 7}),
            json!({"sensor": ""}),
            json!({"sensor": "bad sensor"}),
            json!({"sensor": "s".repeat(65)}),
            json!({"several_sources": "yes"}),
            json!({"listener": []}),
            json!({"listener": ["tcp"]}),
            json!({"listener": {"protocol": 6}}),
            json!({"listener": {"address": "localhost"}}),
            json!({"listener": {"address": "127.0.0.1:80"}}),
            json!({"listener": {"port": 0}}),
            json!({"listener": {"port": 65536}}),
            json!({"listener": {"port": "80"}}),
            json!({"listener": {"socket_uid": -1}}),
            json!({"process": [1]}),
            json!({"process": {}}),
            json!({"process": {"pid": 0}}),
            json!({"process": {"pid": 1, "name": 2}}),
            json!({"sensor": "listener-0", "later": "x".repeat(MAX_ORIGIN_BYTES)}),
        ] {
            assert_eq!(
                ExportOrigin::from_export_value(bad.clone()),
                None,
                "accepted: {bad}"
            );
        }
    }

    #[test]
    fn a_program_name_is_escaped_bounded_and_stable() -> TestResult {
        let name = |raw: &str| {
            ExportOrigin::from_export_value(json!({"process": {"pid": 1, "name": raw}}))
                .and_then(|origin| origin.process)
                .and_then(|process| process.name)
        };
        let hostile = name("a\n\u{1b}\u{202e}b").ok_or("name")?;
        assert_eq!(hostile, "a\\u{000a}\\u{001b}\\u{202e}b");
        assert_eq!(name(&hostile), Some(hostile.clone()));

        let long = name(&"\u{7}".repeat(200)).ok_or("long name")?;
        assert!(harw_untrusted_text::is_clean(&long));
        assert!(long.chars().count() <= MAX_EVIDENCE_COMM_CHARS);
        assert_eq!(name(&long), Some(long.clone()));
        assert_eq!(name(""), None);
        Ok(())
    }
}
