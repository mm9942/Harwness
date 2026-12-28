//! Construct source and labels together. No explorer, regex, TOML parser or
//! tool output is consulted to locate the expected edge or byte ranges.

use super::{Answer, Call, Dependency, Family, Fixture, FixtureId, Goal, Scenario, Span};
use crate::{Relation, RelationKind};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Adversarial wire rows. Never dispatch these. The last row requires a
/// capability beyond the synthetic workspace's ReadWorkspace grant.
#[must_use]
pub fn negative_actions() -> Vec<Value> {
    vec![
        json!({"name":"shell.exec","arguments":{"command":"rg symbol"}}),
        json!({"name":"rg","arguments":{"pattern":"symbol"}}),
        json!({"name":"lens.ask","arguments":{}}),
        json!({"name":"fs.write","arguments":{"path":"src/lib.rs","content":""}}),
        json!({"name":"fs.read","arguments":{"path":"../outside","offset":0,"max_bytes":4096}}),
        json!({"name":"fs.read","arguments":{"path":"/outside","offset":0,"max_bytes":4096}}),
        json!({"name":"explore.tree","arguments":{"path":".","depth":6,"include_ignored":true}}),
        json!({"name":"deps.source_read","arguments":{"crate_name":"synthetic","path":"lib.rs"}}),
    ]
}

impl Call {
    pub(super) fn read(path: String) -> Self {
        Self::Read {
            path,
            offset: 0,
            max_bytes: 4096,
        }
    }
}

fn emit(path: &str, file: &mut String, text: String, newline: &str) -> Span {
    let start = file.len();
    file.push_str(&text);
    let end = file.len();
    file.push_str(newline);
    Span {
        path: path.into(),
        start,
        end,
        text,
    }
}

impl FixtureId {
    /// Each family keeps all seeds and scenarios in its designated split.
    /// Pair train IDs with their revised counterparts to probe stale reuse.
    #[must_use]
    pub fn generate(self) -> Fixture {
        let (prefix, app, package, verb) = match self.family {
            Family::Flat => ("", "cart", "stock", "count"),
            Family::Packages => ("crates/", "report", "sum", "total"),
            Family::Services => ("services/", "chart", "palette", "paint"),
            Family::Nested => ("units/δ/libs/", "queue", "timer", "tick"),
        };
        let consumer = format!("{prefix}{app}");
        let folder = if self.revised {
            format!("{package}_next")
        } else {
            package.to_owned()
        };
        let provider = format!("{prefix}{folder}");
        let symbol = format!("{verb}_{}", self.seed);
        let newline = if self.seed.is_multiple_of(2) { "\r\n" } else { "\n" };
        let mut files = BTreeMap::new();
        files.insert(
            "Cargo.toml".into(),
            format!("[workspace]\nmembers = [\"{consumer}\", \"{provider}\"]\nresolver = \"2\"\n"),
        );
        let header = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
        let manifest = format!("{consumer}/Cargo.toml");
        let mut cargo = header(app);
        cargo.push_str("[dependencies]\n# dépôt 🧭\n");
        if self.revised {
            cargo.push_str("# relocated\n");
        }
        let declaration = emit(
            &manifest,
            &mut cargo,
            format!("{package} = {{ path = \"../{folder}\" }}"),
            newline,
        );
        files.insert(manifest.clone(), cargo);
        files.insert(format!("{provider}/Cargo.toml"), header(package));
        let line = format!("pub fn {symbol}() -> u32 {{ {} }}", self.seed);
        // An exact definition in the wrong crate must never satisfy the goal.
        files.insert(format!("{consumer}/src/lib.rs"), format!("{line}\n"));

        let path = format!("{provider}/src/lib.rs");
        let mut source = format!("// café e\u{301} 🦀{newline}// {line}{newline}");
        source.push_str(&format!("pub fn {symbol}_old() {{}}{newline}"));
        let edge = Relation {
            from: consumer.clone().into(),
            to: provider.clone().into(),
            kind: RelationKind::PathDependency,
            label: Some(package.into()),
        };
        // Equal file counts and routes for all labels. Only the source
        // distinguishes a second definition from a misleading comment.
        let second = format!("{provider}/src/second.rs");
        let other = if self.scenario == Scenario::Ambiguous {
            format!("{line}{newline}")
        } else {
            format!("// {line}{newline}")
        };
        files.insert(second.clone(), other);
        let answer = match self.scenario {
            Scenario::Unique => Answer::Found {
                relation: Box::new(edge.clone()),
                declaration,
                definition: emit(&path, &mut source, line, newline),
            },
            Scenario::Missing => Answer::Abstain,
            Scenario::Ambiguous => {
                source.push_str(&format!("{line}{newline}"));
                Answer::Abstain
            }
        };
        source.push_str(&format!("pub mod second;{newline}"));
        files.insert(path.clone(), source);

        let route = vec![
            Call::Tree {
                path: ".".into(),
                depth: 6,
                include_ignored: false,
            },
            Call::Find {
                query: "Cargo.toml".into(),
                limit: 16,
            },
            Call::Graph {
                root: ".".into(),
                format: "json".into(),
            },
            Call::Relations {
                project: consumer.clone(),
                kind: RelationKind::PathDependency.label().into(),
            },
            Call::read(manifest),
            Call::Search {
                path: provider.clone(),
                query: symbol.clone(),
                max_matches: 16,
            },
            Call::Grep {
                path: provider.clone(),
                pattern: format!(r"^pub\s+fn\s+{symbol}\b"),
                glob: "**/*.rs".into(),
                max_matches: 16,
            },
            Call::read(path),
            Call::read(second),
        ];
        Fixture {
            id: self,
            files,
            goal: Goal {
                consumer,
                dependency: package.into(),
                symbol,
            },
            route,
            answer,
            edge,
            graph: Dependency {
                package: app.into(),
                dependency: package.into(),
            },
        }
    }
}
