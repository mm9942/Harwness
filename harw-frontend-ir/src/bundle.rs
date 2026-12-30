//! Inputs come from one authorized immutable snapshot. No I/O or scheduler.
use std::collections::{BTreeMap, BTreeSet};
use super::Plan;

pub struct Unit<'a> { pub id: u32, pub inputs: &'a [u32] }
#[derive(Debug, PartialEq, Eq)]
pub enum GraphError { Bounds, Missing, Duplicate, Cycle }

/// A changed set and its transitive consumers in deterministic dependency order.
pub fn dirty(graph: &[Unit<'_>], changed: &[u32]) -> Result<Vec<u32>, GraphError> {
    use GraphError::*;
    if graph.len() > 1024 || changed.len() > 1024 { return Err(Bounds); }
    let mut degree = BTreeMap::new();
    let mut consumers = BTreeMap::<u32, Vec<u32>>::new();
    for u in graph {
        if u.inputs.len() > 64 { return Err(Bounds); }
        if degree.insert(u.id, u.inputs.len()).is_some() { return Err(Duplicate); }
        let mut seen = BTreeSet::new();
        for &input in u.inputs {
            if !seen.insert(input) { return Err(Duplicate); }
            consumers.entry(input).or_default().push(u.id);
        }
    }
    if consumers.keys().chain(changed.iter()).any(|x| !degree.contains_key(x)) {
        return Err(Missing);
    }
    let mut affected: BTreeSet<u32> = changed.iter().copied().collect();
    let mut ready: BTreeSet<u32> = degree.iter()
        .filter_map(|(&id, &n)| (n == 0).then_some(id)).collect();
    let mut order = Vec::new();
    let mut visited = 0;
    while let Some(id) = ready.pop_first() {
        visited += 1;
        let included = affected.contains(&id);
        if included { order.push(id); }
        for &user in consumers.get(&id).into_iter().flatten() {
            if included { affected.insert(user); }
            let n = degree.get_mut(&user).ok_or(Missing)?;
            *n -= 1;
            if *n == 0 { ready.insert(user); }
        }
    }
    if visited != graph.len() { return Err(Cycle); }
    Ok(order)
}

pub mod required;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target { Html, ReactData }

/// Version 1, target, owner-supplied digests, big-endian byte count, payload.
/// Only original app templates may enter the offline build artifact.
pub fn pack(p: &Plan, target: Target, source: [u8; 32], policy: [u8; 32]) -> Vec<u8> {
    let mut bytes = b"harw.frontend\0\x01".to_vec();
    let (kind, body) = match target {
        Target::Html => (1u8, p.original().html()),
        Target::ReactData => (2u8, p.original().react_data()),
    };
    bytes.push(kind);
    bytes.extend_from_slice(&source);
    bytes.extend_from_slice(&policy);
    bytes.extend_from_slice(&(body.len() as u64).to_be_bytes());
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

/// Structural check only. Verify the complete artifact digest against the
/// trusted manifest and recheck scope before calling this function.
pub fn payload<'a>(bytes: &'a [u8], target: Target, source: &[u8; 32],
                   policy: &[u8; 32]) -> Option<&'a [u8]> {
    let tail = bytes.strip_prefix(b"harw.frontend\0\x01")?;
    let (&kind, tail) = tail.split_first()?;
    let expected = match target { Target::Html => 1, Target::ReactData => 2 };
    if kind != expected { return None; }
    let tail = tail.strip_prefix(&source[..])?.strip_prefix(&policy[..])?;
    let len = u64::from_be_bytes(tail.get(..8)?.try_into().ok()?);
    let body = tail.get(8..)?;
    if len != body.len() as u64 || len > 262144 { return None; }
    std::str::from_utf8(body).ok()?;
    Some(body)
}
