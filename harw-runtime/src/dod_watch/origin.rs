//! Where a report comes from, for display only. Every value is escaped and
//! bounded. A missing fact names its reason and is never guessed.

use std::collections::HashMap;
use std::fs::File;

use harw_dod_client::findings::is_lower_hex;
use harw_dod_client::{FindingLine, ListenerOwner};
use harw_protocol::dod::{
    self as wire, FindingOrigin, OriginCertainty as Certainty, OriginFact, OriginKind as Kind,
    OriginReason as Reason,
};
use serde::Serialize;

/// All origins of one snapshot together, encoded.
pub(super) const MAX_ORIGINS: usize = 96 * 1024;
/// An encoded snapshot with origins. Stays below the 1 MiB session message limit.
pub(super) const MAX_SNAPSHOT: usize = 768 * 1024;
const MAX_PASSWD: usize = 1024 * 1024;
const MAX_NAME_BYTES: usize = 64;
const ORIGIN_KEY: &str = ",\"origin\":";

/// Rules about the watcher or the whole host. No user or process acted.
const HOST_WIDE: [&str; 5] = [
    "baseline-deviation",
    "sensor-degraded",
    "spool-degraded",
    "dispatch-starved",
    "structure-drift",
];

/// Names a runtime gives a container cgroup in front of its id.
const CONTAINERS: [&str; 3] = ["libpod-", "docker-", "crio-"];

/// The local account names of one read.
#[derive(Default)]
pub(super) struct Users(HashMap<u32, String>);

impl Users {
    /// A failed read leaves every uid without a name.
    pub(super) fn load() -> Self {
        let bytes = File::open("/etc/passwd")
            .and_then(|file| super::owner::bounded_read(&file, MAX_PASSWD))
            .unwrap_or_default();
        Self::parse(&String::from_utf8_lossy(&bytes))
    }

    fn parse(passwd: &str) -> Self {
        let mut names = HashMap::new();
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let name = fields.next().unwrap_or_default();
            let uid = fields.nth(1).and_then(|uid| uid.parse::<u32>().ok());
            if let Some(uid) = uid
                && !name.is_empty()
                && !name.starts_with('#')
            {
                names.entry(uid).or_insert_with(|| name.to_owned());
            }
        }
        Self(names)
    }

    fn label(&self, uid: u32) -> String {
        match self.0.get(&uid).and_then(|name| text(name, MAX_NAME_BYTES)) {
            Some(name) => format!("{name} (uid {uid})"),
            None => format!("uid {uid}"),
        }
    }
}

/// Escaped text of at most `max` bytes. The shared escaper bounds characters.
fn text(raw: &str, max: usize) -> Option<String> {
    let mut out = harw_ops::dod::bounded(raw);
    if out.len() > max {
        let mut end = max.saturating_sub('…'.len_utf8());
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    (!out.trim().is_empty()).then_some(out)
}

fn value(raw: &str) -> Option<String> {
    text(raw, wire::MAX_LABEL_BYTES)
}

fn unknown(kind: Kind, reason: Reason) -> OriginFact {
    OriginFact {
        kind,
        value: None,
        certainty: Certainty::Unknown,
        reason: Some(reason),
    }
}

fn observed(kind: Kind, value: Option<String>, missing: Reason) -> OriginFact {
    match value {
        Some(value) => OriginFact {
            kind,
            value: Some(value),
            certainty: Certainty::Observed,
            reason: None,
        },
        None => unknown(kind, missing),
    }
}

/// The innermost systemd service of a cgroup path.
fn service(scope: &str) -> Option<String> {
    scope
        .rsplit('/')
        .find(|part| {
            part.strip_suffix(".service")
                .is_some_and(|stem| !stem.is_empty())
        })
        .and_then(value)
}

/// The innermost container of a cgroup path, with a shortened id.
fn container(scope: &str) -> Option<String> {
    scope.rsplit('/').find_map(|part| {
        let part = part.strip_suffix(".scope").unwrap_or(part);
        CONTAINERS.iter().find_map(|prefix| {
            let id = part.strip_prefix(prefix)?;
            let short = id.get(..12).filter(|_| is_lower_hex(id, 64))?;
            Some(format!("{prefix}{short}"))
        })
    })
}

/// The origin of one export line. A fact that does not apply is left out. An
/// unverified line establishes nothing, so it only names which facts exist.
pub(super) fn of(line: &FindingLine, verified: bool, users: &Users) -> FindingOrigin {
    let origin = line.origin.as_ref();
    let absent = if origin.is_some_and(|origin| origin.several_sources) {
        Reason::SeveralSources
    } else {
        Reason::NotReported
    };
    let listener = origin.and_then(|origin| origin.listener.as_ref());
    // Process, service and container all come from the process that was found.
    let unresolved = match listener.and_then(|listener| listener.owner) {
        Some(ListenerOwner::NoPermission) => Reason::NoPermission,
        Some(ListenerOwner::NotFound) => Reason::ProcessEnded,
        Some(ListenerOwner::Resolved) | None => absent,
    };
    let card = line.evidence_card.as_ref();
    let saw = |event: &str| card.is_some_and(|card| card.event_counts.contains_key(event));
    let rule = line.rule_id.as_str();
    let destination = card.and_then(|card| card.destination);
    let path = card.and_then(|card| card.path.as_deref());
    let sensor = match origin {
        Some(origin) => origin.sensor.as_deref(),
        None => line
            .dispatch
            .as_ref()
            .filter(|_| line.schema_version == Some(4))
            .map(|dispatch| dispatch.sensor.as_str()),
    };
    let uid = listener
        .and_then(|listener| listener.socket_uid)
        .or_else(|| line.attributed_uid());
    let process = origin
        .and_then(|origin| origin.process.as_ref())
        .map(|process| (process.pid, process.name.as_deref()))
        .or_else(|| {
            line.attributed_process()
                .map(|process| (process.pid, Some(process.comm.as_str())))
        })
        .map(|(pid, name)| name.and_then(value).unwrap_or_else(|| format!("pid {pid}")));

    let listens = listener.is_some() || rule == "listener-new" || saw("listener-opened");
    let connects = destination.is_some() || rule == "egress-flow" || saw("egress-flow");
    let touches = path.is_some()
        || matches!(rule, "exec-writable-path" | "persistence-write")
        || saw("process-exec")
        || saw("file-write");
    let acts = listens
        || connects
        || touches
        || saw("auth-event")
        || uid.is_some()
        || process.is_some()
        || line.scope.is_some()
        || line.scope_obfuscated
        || (card.is_none() && !HOST_WIDE.contains(&rule));

    let mut facts = vec![
        observed(Kind::Host, value(line.host.as_str()), absent),
        observed(Kind::Sensor, sensor.and_then(value), absent),
    ];
    if acts {
        facts.push(observed(
            Kind::User,
            uid.map(|uid| users.label(uid)),
            absent,
        ));
        facts.push(observed(Kind::Process, process, unresolved));
    }
    if let Some(scope) = line.scope.as_deref() {
        // The path itself never leaves the server, only the names in it.
        let derived = |kind, name| OriginFact {
            kind,
            value: Some(name),
            certainty: Certainty::Derived,
            reason: None,
        };
        facts.extend(service(scope).map(|name| derived(Kind::Service, name)));
        facts.extend(container(scope).map(|name| derived(Kind::Container, name)));
    } else if acts {
        let reason = if line.scope_obfuscated {
            Reason::Withheld
        } else {
            unresolved
        };
        facts.push(unknown(Kind::Service, reason));
        facts.push(unknown(Kind::Container, reason));
    }
    if listens {
        let port = listener.and_then(|listener| listener.port);
        let protocol = listener.and_then(|listener| listener.protocol);
        let address = listener.and_then(|listener| listener.address);
        facts.push(observed(
            Kind::Port,
            port.map(|port| port.to_string()),
            absent,
        ));
        facts.push(observed(
            Kind::Protocol,
            protocol.map(|protocol| protocol.as_str().to_owned()),
            absent,
        ));
        // `::` can also stand for every IPv4 address. The reader explains that.
        facts.push(observed(
            Kind::BindAddress,
            address.map(|address| address.to_string()),
            absent,
        ));
    }
    if connects {
        facts.push(observed(
            Kind::RemoteAddress,
            destination.map(|destination| destination.to_string()),
            absent,
        ));
    }
    if touches {
        facts.push(observed(Kind::Path, path.and_then(value), absent));
    }
    if !verified {
        for fact in &mut facts {
            *fact = unknown(fact.kind, Reason::UnverifiedSource);
        }
    }
    FindingOrigin {
        facts,
        first_seen_unix: line
            .first_seen
            .map(|at| at.unix_timestamp())
            .filter(|at| verified && *at > 0),
        occurrences: line.occurrences.filter(|count| verified && *count != 0),
    }
}

/// A value that cannot be encoded counts as too large.
fn encoded<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Keep both encoded limits by leaving out the origins of the oldest rows.
/// Nothing else is dropped, so a report is never lost to its origin.
pub(super) fn bound(snapshot: &mut wire::Snapshot, max_origins: usize, max_snapshot: usize) {
    let mut total = encoded(&*snapshot);
    let feed = snapshot
        .feed
        .iter_mut()
        .flat_map(|page| page.rows.iter_mut());
    let mut rows: Vec<_> = snapshot
        .findings
        .iter_mut()
        .chain(feed)
        .filter_map(|row| {
            let size = encoded(row.origin.as_ref()?).saturating_add(ORIGIN_KEY.len());
            Some((row, size))
        })
        .collect();
    rows.sort_by_key(|(row, _)| (row.observed_unix, row.sequence));
    let mut origins = rows
        .iter()
        .fold(0usize, |sum, (_, size)| sum.saturating_add(*size));
    for (row, size) in rows {
        if origins <= max_origins && total <= max_snapshot {
            break;
        }
        row.origin = None;
        origins = origins.saturating_sub(size);
        total = total.saturating_sub(size);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{snapshot::project_finding, tests::line};
    use super::*;
    use serde_json::{Value, json};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\ndemo:x:1000:1000::/home/demo:/bin/sh\n";

    /// The common fixture line with some fields replaced.
    fn report(change: Value) -> TestResult<FindingLine> {
        let mut raw = serde_json::to_value(line(1, 4)?)?;
        let fields = raw.as_object_mut().ok_or("line")?;
        for (key, value) in change.as_object().ok_or("change")? {
            fields.insert(key.clone(), value.clone());
        }
        harw_dod_client::parse_finding_line(&raw.to_string())
            .ok_or_else(|| "refused fixture line".into())
    }

    fn view(line: &FindingLine, verified: bool, origin: &FindingOrigin) -> wire::Snapshot {
        let mut row = project_finding(line, verified, None);
        row.origin = Some(origin.clone());
        let mut view = wire::Snapshot::no_assignments();
        view.source = if verified {
            wire::ExportSource::System
        } else {
            wire::ExportSource::Unverified
        };
        view.findings_state = wire::ReadState::Readable;
        view.findings.push(row);
        view
    }

    /// The origin, which must also be acceptable inside a whole snapshot.
    fn origin(line: &FindingLine, verified: bool) -> TestResult<FindingOrigin> {
        let origin = of(line, verified, &Users::parse(PASSWD));
        view(line, verified, &origin).validate()?;
        Ok(origin)
    }

    fn known(kind: Kind, value: &str) -> OriginFact {
        observed(kind, Some(value.to_owned()), Reason::Other)
    }

    fn derived(kind: Kind, value: &str) -> OriginFact {
        OriginFact {
            certainty: Certainty::Derived,
            ..known(kind, value)
        }
    }

    fn reason(origin: &FindingOrigin, kind: Kind) -> Option<Reason> {
        origin
            .facts
            .iter()
            .find(|fact| fact.kind == kind)
            .and_then(|fact| fact.reason)
    }

    fn listener() -> Value {
        json!({
            "rule_id": "listener-new",
            "dispatch": {"sensor": "listener-0", "uid": null, "loopback": false},
            "scope": "/system.slice/demo.service",
            "first_seen": "1970-01-01T00:00:12Z",
            "occurrences": 3,
            "origin": {
                "sensor": "listener-0",
                "listener": {
                    "protocol": "tcp", "address": "::", "port": 8080,
                    "socket_uid": 1000, "owner": "resolved",
                },
                "process": {"pid": 42, "name": "demo"},
            },
        })
    }

    #[test]
    fn a_listener_line_shows_every_known_fact() -> TestResult {
        let shown = origin(&report(listener())?, true)?;
        assert_eq!(
            shown.facts,
            [
                known(Kind::Host, "host-a"),
                known(Kind::Sensor, "listener-0"),
                known(Kind::User, "demo (uid 1000)"),
                known(Kind::Process, "demo"),
                derived(Kind::Service, "demo.service"),
                known(Kind::Port, "8080"),
                known(Kind::Protocol, "tcp"),
                // One address can stand for IPv4 and IPv6. It is not rewritten.
                known(Kind::BindAddress, "::"),
            ]
        );
        assert_eq!(
            (shown.first_seen_unix, shown.occurrences),
            (Some(12), Some(3))
        );

        let mut unnamed = listener();
        unnamed["origin"]["process"] = json!({"pid": 42});
        assert!(
            origin(&report(unnamed)?, true)?
                .facts
                .contains(&known(Kind::Process, "pid 42"))
        );
        Ok(())
    }

    #[test]
    fn a_destination_and_a_path_come_from_the_evidence_card() -> TestResult {
        let shown = origin(
            &report(json!({
                "rule_id": "exec-writable-path",
                "evidence_card": {
                    "event_counts": {"process-exec": 1, "egress-flow": 1},
                    "uid": 1000, "destination": "192.0.2.7:443", "path": "/tmp/demo",
                },
            }))?,
            true,
        )?;
        assert_eq!(
            shown.facts,
            [
                known(Kind::Host, "host-a"),
                known(Kind::Sensor, "probe-bpf-0"),
                known(Kind::User, "demo (uid 1000)"),
                unknown(Kind::Process, Reason::NotReported),
                unknown(Kind::Service, Reason::NotReported),
                unknown(Kind::Container, Reason::NotReported),
                known(Kind::RemoteAddress, "192.0.2.7:443"),
                known(Kind::Path, "/tmp/demo"),
            ]
        );
        assert_eq!(shown.first_seen_unix, None);
        Ok(())
    }

    #[test]
    fn a_missing_fact_names_its_reason() -> TestResult {
        const OF_PROCESS: [Kind; 3] = [Kind::Process, Kind::Service, Kind::Container];
        // What the sensor says about the owner wins over differing sources.
        for (owner, several, expected) in [
            (Some("no_permission"), true, Reason::NoPermission),
            (Some("not_found"), false, Reason::ProcessEnded),
            (Some("resolved"), true, Reason::SeveralSources),
            (None, true, Reason::SeveralSources),
            (None, false, Reason::NotReported),
        ] {
            let shown = origin(
                &report(json!({
                    "rule_id": "listener-new",
                    "origin": {"listener": {"owner": owner}, "several_sources": several},
                }))?,
                true,
            )?;
            for kind in OF_PROCESS {
                assert_eq!(reason(&shown, kind), Some(expected));
            }
            let absent = if several {
                Reason::SeveralSources
            } else {
                Reason::NotReported
            };
            // The dispatch sensor does not fill in what the origin leaves open.
            for kind in [Kind::Sensor, Kind::Port, Kind::Protocol, Kind::BindAddress] {
                assert_eq!(reason(&shown, kind), Some(absent));
            }
        }

        // An older line has no origin. Its summary is never searched for one.
        let older = origin(
            &report(json!({
                "schema_version": 3, "rule_id": "listener-new", "dispatch": null,
                "summary": "new listener tcp 0.0.0.0:8080",
            }))?,
            true,
        )?;
        let (host, rest) = older.facts.split_first().ok_or("facts")?;
        assert_eq!(*host, known(Kind::Host, "host-a"));
        assert_eq!(rest.len(), 8);
        assert!(
            rest.iter()
                .all(|fact| *fact == unknown(fact.kind, Reason::NotReported))
        );

        let withheld = origin(&report(json!({"scope_obfuscated": true}))?, true)?;
        assert_eq!(reason(&withheld, Kind::Process), Some(Reason::NotReported));
        assert_eq!(reason(&withheld, Kind::Service), Some(Reason::Withheld));
        assert_eq!(reason(&withheld, Kind::Container), Some(Reason::Withheld));
        Ok(())
    }

    #[test]
    fn an_unverified_line_establishes_nothing() -> TestResult {
        let line = report(listener())?;
        let shown = origin(&line, false)?;
        let kinds = |origin: &FindingOrigin| -> Vec<Kind> {
            origin.facts.iter().map(|fact| fact.kind).collect()
        };
        assert_eq!(kinds(&shown), kinds(&origin(&line, true)?));
        assert!(
            shown
                .facts
                .iter()
                .all(|fact| *fact == unknown(fact.kind, Reason::UnverifiedSource))
        );
        assert_eq!((shown.first_seen_unix, shown.occurrences), (None, None));
        Ok(())
    }

    #[test]
    fn a_report_about_the_watcher_has_no_actor() -> TestResult {
        let shown = origin(
            &report(json!({
                "rule_id": "sensor-degraded",
                "dispatch": {"sensor": "thermal-0", "uid": null, "loopback": false},
            }))?,
            true,
        )?;
        assert_eq!(
            shown.facts,
            [
                known(Kind::Host, "host-a"),
                known(Kind::Sensor, "thermal-0"),
            ]
        );
        Ok(())
    }

    #[test]
    fn users_have_a_name_only_from_a_usable_entry() {
        let users = Users::parse(concat!(
            "root:x:0:0:root:/root:/bin/sh\n",
            "demo:x:1000:1000::/:/bin/sh\n",
            "alias:x:1000:1000::/:/bin/sh\n",
            "#old:x:7:7::/:/bin/sh\n",
            ":x:8:8::/:/bin/sh\n",
            "  :x:9:9::/:/bin/sh\n",
            "bad:x:-1:0::/:/bin/sh\n",
            "short\n",
            "\n",
        ));
        assert_eq!(users.label(0), "root (uid 0)");
        assert_eq!(users.label(1000), "demo (uid 1000)");
        for uid in [7, 8, 9, 4242] {
            assert_eq!(users.label(uid), format!("uid {uid}"));
        }
        assert_eq!(Users::default().label(0), "uid 0");
    }

    #[test]
    fn service_and_container_are_derived_from_whole_path_components() {
        let id = "0123456789abcdef".repeat(4);
        assert_eq!(
            service("/user.slice/user@1000.service/app.slice/demo.service/sub").as_deref(),
            Some("demo.service")
        );
        assert_eq!(service("/system.slice/.service"), None);
        assert_eq!(service("/system.slice/demo.service.d"), None);
        for prefix in ["libpod-", "docker-", "crio-"] {
            let short = format!("{prefix}0123456789ab");
            for path in [
                format!("/system.slice/{prefix}{id}.scope"),
                format!("/machine.slice/{prefix}{id}/container"),
            ] {
                assert_eq!(container(&path).as_deref(), Some(short.as_str()));
            }
        }
        for part in [
            format!("libpod-conmon-{id}.scope"),
            format!("docker-{}.scope", id.to_uppercase()),
            format!("docker-{id}0.scope"),
            "docker-compose.scope".to_owned(),
            "docker-0123456789ab.scope".to_owned(),
            id.clone(),
        ] {
            assert_eq!(container(&format!("/system.slice/{part}")), None);
        }
    }

    #[test]
    fn hostile_text_is_escaped_and_bounded_in_bytes() -> TestResult {
        let line = report(json!({
            "scope": format!("/system.slice/{}.service", "ü".repeat(300)),
            "origin": {"process": {"pid": 42, "name": "a\u{1b}[31m\u{202e}b"}},
            "evidence_card": {
                "event_counts": {"file-write": 1},
                "path": format!("/{}", "é".repeat(400)),
            },
        }))?;
        let users = Users::parse(&format!("{}\u{202e}\u{7}:x:1000:1000::/:/", "ß".repeat(80)));
        let shown = of(&line, true, &users);
        view(&line, true, &shown).validate()?;
        for kind in [Kind::User, Kind::Process, Kind::Service, Kind::Path] {
            let value = shown
                .facts
                .iter()
                .find(|fact| fact.kind == kind)
                .and_then(|fact| fact.value.as_deref())
                .ok_or("value")?;
            assert!(value.len() <= wire::MAX_LABEL_BYTES);
            assert!(!value.chars().any(|c| c.is_control() || c == '\u{202e}'));
        }
        // Up to three bytes stay unused in front of a wide character.
        for max in [5, 6, 7, 64] {
            let cut = text(&"é".repeat(300), max).ok_or("text")?;
            assert!(cut.len() <= max && cut.ends_with('…'));
        }
        assert_eq!(text(" \t", 64).as_deref(), Some(" \\u{0009}"));
        assert_eq!(text("  ", 64), None);
        assert_eq!(text("demo", 4).as_deref(), Some("demo"));
        Ok(())
    }

    /// Three reports in both lists, each in its own order.
    fn full() -> TestResult<(wire::Snapshot, usize)> {
        let line = report(listener())?;
        let origin = origin(&line, true)?;
        let size = encoded(&origin) + ORIGIN_KEY.len();
        let mut view = view(&line, true, &origin);
        let row = view.findings.pop().ok_or("row")?;
        let at = |observed_unix: i64| wire::FindingRow {
            observed_unix,
            sequence: u64::try_from(observed_unix).ok(),
            ..row.clone()
        };
        view.findings = vec![at(3), at(2), at(1)];
        view.feed = Some(wire::FeedPage {
            gap: false,
            more: false,
            next: None,
            rows: vec![at(1), at(2), at(3)],
        });
        Ok((view, size))
    }

    fn carried(view: &wire::Snapshot) -> (Vec<bool>, Vec<bool>) {
        let carried = |rows: &[wire::FindingRow]| -> Vec<bool> {
            rows.iter().map(|row| row.origin.is_some()).collect()
        };
        (
            carried(&view.findings),
            view.feed
                .as_ref()
                .map(|page| carried(&page.rows))
                .unwrap_or_default(),
        )
    }

    #[test]
    fn a_size_limit_costs_only_the_oldest_origins() -> TestResult {
        let (whole, size) = full()?;
        let total = encoded(&whole);
        let mut view = whole.clone();
        bound(&mut view, 6 * size, total);
        assert_eq!(view, whole);

        bound(&mut view, 4 * size, usize::MAX);
        assert_eq!(
            carried(&view),
            (vec![true, true, false], vec![false, true, true])
        );
        assert_eq!(encoded(&view), total - 2 * size);

        let mut view = whole.clone();
        bound(&mut view, usize::MAX, total - 2 * size - 1);
        assert_eq!(
            carried(&view),
            (vec![true, false, false], vec![false, true, true])
        );
        assert!(encoded(&view) < total - 2 * size);

        // No limit removes a report or changes anything else in it.
        bound(&mut view, usize::MAX, 0);
        let mut bare = whole;
        let feed = bare.feed.as_mut().ok_or("feed")?;
        for row in bare.findings.iter_mut().chain(&mut feed.rows) {
            row.origin = None;
        }
        assert_eq!(view, bare);
        Ok(())
    }
}
