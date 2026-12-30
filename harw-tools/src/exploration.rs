//! Read-only projection of an actual Explorer JSON result. The revision
//! commits to the visible result, not a Git checkout or an atomic snapshot.
//! The caller must independently bind the tool invocation, scope and turn.
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCHEMA: &str = "harw.explorer.observation/v1";
/// Protocol requested by a read proposal. The enclosing capability pins
/// the tool, descriptor and catalog. Tree has no structured evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Demand {
    pub schema: &'static str,
    pub observation: Option<&'static str>,
    pub view: Option<View>,
}

impl Demand {
    pub fn for_name(name: &str) -> Option<Self> {
        let view = match name {
            "explore.tree" => None,
            "explore.projects" => Some(View::Projects),
            "explore.relations" => Some(View::Relations),
            "explore.find" => Some(View::Find),
            _ => return None,
        };
        Some(Self { schema: "harw.explorer.read/v1", observation: view.map(|_| SCHEMA), view })
    }
}

const MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    MetadataOnly,
    Unavailable,
    File { path: ContentDigest, digest: ContentDigest, bytes: u64 },
    /// One-based line number, zero-based half-open offsets excluding CR/LF.
    Line {
        path: ContentDigest, digest: ContentDigest, bytes: u64,
        line: u64, start: u64, end: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RelationKind { Member, PathDep, Dep, Nested, Link }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum View { Projects, Relations, Find }

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub path: ContentDigest,
    pub target: Option<ContentDigest>,
    /// Innermost project of a find hit, never inferred from its name.
    pub project: Option<ContentDigest>,
    pub members: Vec<ContentDigest>,
    pub relation: Option<RelationKind>,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Observation {
    pub schema: &'static str,
    pub view: View,
    pub revision: ContentDigest,
    pub truncated: bool,
    pub items: Vec<Item>,
}

/// Match only canonical, workspace-relative spellings emitted by Explorer.
pub fn path_pin(path: &str) -> Option<ContentDigest> {
    if path != "." && (path.contains(['\\', '\0', '\u{fffd}'])
        || path.as_bytes().get(1) == Some(&b':')
        || path.split('/').any(|part| matches!(part, "" | "." | "..")))
    {
        return None;
    }
    Some(ContentDigest::of(path.as_bytes()))
}

fn project(tool: &str, content: &Value) -> Option<Observation> {
    let (view, list, count) = match tool {
        "explore.projects" => (View::Projects, "projects", "total"),
        "explore.relations" => (View::Relations, "relations", "total"),
        "explore.find" => (View::Find, "matches", "count"),
        _ => return None,
    };
    let truncated = content.get("truncated")?.as_bool()?;
    let total = content.get(count)?.as_u64()?;
    let rows = content.get(list)?.as_array()?;
    if total < rows.len() as u64 || ((!truncated || list == "matches") && total != rows.len() as u64)
        || (list == "matches" && rows.len() > 500)
        || content.get("note").is_some_and(|v| !truncated || !v.is_string())
        || content.as_object()?.keys().any(|key| key != list && key != count
            && !matches!(key.as_str(), "truncated" | "note")
            && !(list == "projects" && key == "summary"))
        || (list == "projects" && !content.get("summary")?.is_string())
    {
        return None;
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let source: Source = serde_json::from_value(row.get("source")?.clone()).ok()?;
        if &serde_json::to_value(source).ok()? != row.get("source")? { return None; }
        let kind = row.get("kind")?;
        let len = row.as_object()?.len();
        let mut members = Vec::new();
        let mut project = None;
        let (path, target, relation) = match view {
            View::Projects => {
                if len != 6 || !row.get("name")?.is_string()
                    || !matches!(kind.as_str()?, "cargo-workspace" | "cargo-crate" | "node" | "python" | "go" | "git" | "documents")
                { return None; }
                for member in row.get("members")?.as_array()? {
                    members.push(path_pin(member.as_str()?)?);
                }
                let manifest = row.get("manifest")?;
                match source {
                    Source::File { path, digest, .. } if path == path_pin(manifest.as_str()?)?
                        && digest.as_bytes() != &[0; 32] => {}
                    Source::MetadataOnly if manifest.is_null() => {}
                    Source::Unavailable if path_pin(manifest.as_str()?).is_some() => {}
                    _ => return None,
                }
                (path_pin(row.get("root")?.as_str()?)?, None, None)
            }
            View::Relations => {
                let label = row.get("label")?;
                if len != 5 || !(label.is_null() || label.is_string()) { return None; }
                let from = path_pin(row.get("from")?.as_str()?)?;
                let to = path_pin(row.get("to")?.as_str()?)?;
                if from == to { return None; }
                let edge: RelationKind = serde_json::from_value(kind.clone()).ok()?;
                match (edge, source) {
                    (RelationKind::Link, Source::Line { path, digest, bytes, line, start, end })
                        if path == from && digest.as_bytes() != &[0; 32] && line > 0
                            && line - 1 <= start && start < end && end <= bytes => {}
                    (_, Source::Unavailable) => {}
                    (RelationKind::Nested, Source::MetadataOnly) => {}
                    (RelationKind::Dep | RelationKind::PathDep | RelationKind::Member,
                        Source::File { path, digest, .. })
                        if path.as_bytes() != &[0; 32] && digest.as_bytes() != &[0; 32] => {}
                    _ => return None,
                }
                (from, Some(to), Some(edge))
            }
            View::Find => {
                if len != 6 { return None; }
                match source {
                    Source::MetadataOnly if !kind.as_str()?.is_empty() && row.get("size")?.is_u64() => {}
                    Source::Unavailable if truncated && kind.is_null() && row.get("size")?.is_null() => {}
                    _ => return None,
                }
                match (row.get("project")?, row.get("project_name")?) {
                    (Value::Null, Value::Null) => {}
                    (Value::String(p), Value::String(_)) => { project = Some(path_pin(p)?); }
                    _ => return None,
                }
                (path_pin(row.get("path")?.as_str()?)?, None, None)
            }
        };
        items.push(Item { path, target, project, members, relation, source });
    }
    let revision = ContentDigest::of_domain_stream(SCHEMA, |w| {
        serde_json::to_writer(w, &(tool, content))
    }).ok()?;
    Some(Observation { schema: SCHEMA, view, revision, truncated, items })
}

/// Tag only a complete, structurally valid encoding of the visible subset.
pub fn seal(tool: &str, mut content: Value) -> Option<Value> {
    let snapshot = project(tool, &content)?;
    content["schema"] = Value::from(SCHEMA);
    content["revision"] = serde_json::to_value(snapshot.revision).ok()?;
    (serde_json::to_vec(&content).ok()?.len() <= MAX_BYTES).then_some(content)
}

/// Discard human-facing strings and reject a changed projection or tool.
/// A matching self-digest cannot by itself authenticate the source.
pub fn export(tool: &str, content: &Value) -> Option<Observation> {
    if content.get("schema")?.as_str()? != SCHEMA || serde_json::to_vec(content).ok()?.len() > MAX_BYTES {
        return None;
    }
    let mut visible = content.clone();
    let fields = visible.as_object_mut()?;
    fields.remove("schema")?;
    let revision: ContentDigest = serde_json::from_value(fields.remove("revision")?).ok()?;
    let snapshot = project(tool, &visible)?;
    (snapshot.revision == revision).then_some(snapshot)
}
