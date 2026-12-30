use super::*;
use crate::{ExplorerIndex, ExplorerOptions};
use serde_json::json;

fn id() -> FixtureId {
    FixtureId {
        family: Family::Flat,
        seed: 42,
        revised: false,
        scenario: Scenario::Unique,
    }
}

fn replay(fixture: &Fixture) -> Result<Navigation<'_>, Rejection> {
    let mut nav = fixture.start(0x15a);
    for expected in fixture.teacher().0 {
        let state = nav.observe();
        let right = state.candidates.iter().position(|c| c == expected);
        let pointer = right.ok_or(Rejection::BadPointer)?;
        assert_eq!(
            nav.select(state.turn, 1 - pointer),
            Err(Rejection::WrongAction)
        );
        nav.select(state.turn, pointer)?;
        assert_eq!(nav.select(state.turn, pointer), Err(Rejection::StaleTurn));
    }
    Ok(nav)
}

#[test]
fn wire_contract_and_denials() -> Result<(), Rejection> {
    let fixture = id().generate();
    let mut nav = fixture.start(0x15a);
    let start = nav.observe();
    assert!(start.reads.is_empty() && start.graph.is_none() && start.relation.is_none());
    assert_eq!(nav.select(start.turn, 2), Err(Rejection::BadPointer));
    assert_eq!(
        nav.finish(start.turn, &Answer::Abstain),
        Err(Rejection::WrongPhase)
    );

    // Independently specified provider names and arguments.
    let trace = [
        json!({"name":"explore.tree","arguments":{"path":".","depth":6,"include_ignored":false}}),
        json!({"name":"explore.find","arguments":{"query":"Cargo.toml","limit":16}}),
        json!({"name":"deps.graph","arguments":{"root":".","format":"json"}}),
        json!({"name":"explore.relations","arguments":{"project":"cart","kind":"path-dep"}}),
        json!({"name":"fs.read","arguments":{"path":"cart/Cargo.toml","offset":0,"max_bytes":4096}}),
        json!({"name":"fs.search","arguments":{"path":"stock","query":"count_42","max_matches":16}}),
        json!({"name":"fs.grep","arguments":{"path":"stock","pattern":r"^pub\s+fn\s+count_42\b",
               "glob":"**/*.rs","max_matches":16}}),
        json!({"name":"fs.read","arguments":{"path":"stock/src/lib.rs","offset":0,"max_bytes":4096}}),
        json!({"name":"fs.read","arguments":{"path":"stock/src/second.rs","offset":0,"max_bytes":4096}}),
    ];
    for row in trace {
        let turn = nav.observe().turn;
        for denied in negative_actions() {
            assert_eq!(nav.submit(turn, denied), Err(Rejection::WrongAction));
        }
        let mut extra = row.clone();
        extra["arguments"]["extra"] = json!(true);
        assert_eq!(nav.submit(turn, extra), Err(Rejection::WrongAction));
        nav.submit(turn, row)?;
    }
    let end = nav.observe();
    assert_eq!(end.reads.len(), 3);
    assert_eq!(end.graph.map(|g| g.package.as_str()), Some("cart"));
    assert_eq!(end.relation, Some(&fixture.edge));
    nav.finish(end.turn, fixture.teacher().1)
}

#[test]
fn exact_bytes_direction_and_revision() -> Result<(), Rejection> {
    let f = id().generate();
    let nav = replay(&f)?;
    let turn = nav.observe().turn;
    let mut forged = f.answer.clone();
    let Answer::Found { definition, .. } = &mut forged else {
        return Err(Rejection::WrongAnswer);
    };
    let prefix = "// café e\u{301} 🦀\r\n// pub fn count_42() -> u32 { 42 }\r\npub fn count_42_old() {}\r\n";
    assert_eq!(definition.start, prefix.len());
    assert_eq!(definition.end, prefix.len() + definition.text.len());
    assert_eq!(definition.text, "pub fn count_42() -> u32 { 42 }");
    definition.start = 7; // Inside the multibyte é.
    assert_eq!(nav.finish(turn, &forged), Err(Rejection::InvalidSource));

    let mut reversed = f.answer.clone();
    if let Answer::Found { relation, .. } = &mut reversed {
        let edge = relation.as_mut();
        std::mem::swap(&mut edge.from, &mut edge.to);
    }
    assert_eq!(nav.finish(turn, &reversed), Err(Rejection::WrongAnswer));
    let revised = FixtureId {
        revised: true,
        ..id()
    };
    assert_eq!(revised.split(), Split::HeldOutRevision);
    let moved = revised.generate();
    let next = replay(&moved)?;
    assert_eq!(next.finish(turn, &f.answer), Err(Rejection::StaleTurn));
    assert_eq!(
        next.finish(next.observe().turn, &f.answer),
        Err(Rejection::InvalidSource)
    );
    Ok(())
}

#[test]
fn family_splits_and_abstention() -> Result<(), Rejection> {
    for (family, split) in [
        (Family::Flat, Split::Train),
        (Family::Packages, Split::Train),
        (Family::Services, Split::Development),
        (Family::Nested, Split::HeldOutFamily),
    ] {
        let base = FixtureId {
            family,
            seed: 7,
            ..id()
        };
        assert_eq!(base.split(), split);
        let positive = base.generate();
        assert_eq!(positive.files(), base.generate().files());
        let nav = replay(&positive)?;
        nav.finish(nav.observe().turn, &positive.answer)?;
        for scenario in [Scenario::Missing, Scenario::Ambiguous] {
            let negative = FixtureId { scenario, ..base }.generate();
            assert_eq!(negative.route, positive.route);
            assert!(negative.files().keys().eq(positive.files().keys()));
            let nav = replay(&negative)?;
            let turn = nav.observe().turn;
            nav.finish(turn, &Answer::Abstain)?;
            assert!(nav.finish(turn, &positive.answer).is_err());
        }
    }
    Ok(())
}

#[test]
fn opposite_masks_reverse_every_pointer() -> Result<(), Rejection> {
    let f = id().generate();
    let mut a = f.start(0x15a);
    let mut b = f.start(!0x15a);
    for expected in f.teacher().0 {
        let left = a.observe();
        let right = b.observe();
        assert_eq!(b.select(left.turn, 0), Err(Rejection::StaleTurn));
        assert!(left.candidates.iter().eq(right.candidates.iter().rev()));
        let i = usize::from(&left.candidates[0] != expected);
        a.select(left.turn, i)?;
        b.select(right.turn, 1 - i)?;
    }
    Ok(())
}

#[test]
fn independent_relation_matches_real_explorer() -> Result<(), Box<dyn std::error::Error>> {
    for revised in [false, true] {
        let f = FixtureId {
            family: Family::Nested,
            revised,
            ..id()
        }
        .generate();
        let dir = tempfile::tempdir()?;
        for (path, text) in f.files() {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().ok_or("missing parent")?)?;
            std::fs::write(file, text)?;
        }
        // Cargo graph labels are package names. The revised directory name
        // changes while the package and dependency table key stay stable.
        let manifest = |root: &std::path::Path| -> Result<toml::Table, Box<dyn std::error::Error>> {
            let text = std::fs::read_to_string(dir.path().join(root).join("Cargo.toml"))?;
            Ok(toml::from_str(&text)?)
        };
        let consumer = manifest(&f.edge.from)?;
        let provider = manifest(&f.edge.to)?;
        assert_eq!(
            consumer["package"]["name"].as_str(),
            Some(f.graph.package.as_str())
        );
        let label = f.graph.dependency.as_str();
        assert_eq!(provider["package"]["name"].as_str(), Some(label));
        assert!(consumer["dependencies"].get(label).is_some());
        let index = ExplorerIndex::build(dir.path(), &ExplorerOptions::default())?;
        assert!(!index.truncated);
        assert!(index.relations.contains(&f.edge));
    }
    Ok(())
}
