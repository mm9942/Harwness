use super::*;

#[test]
fn namespace_segments_reject_ambiguous_and_unsafe_names() {
    for invalid in ["", ".", "..", "a/b", "a\\b", " a", "a\n", "é", "a:b"] {
        assert!(NamespaceSegment::new(invalid).is_err(), "{invalid:?}");
    }
    assert!(NamespaceSegment::new("uia-root_42").is_ok());
    assert!(NamespaceSegment::new("a".repeat(MAX_NAMESPACE_SEGMENT_BYTES + 1)).is_err());
}

#[test]
fn hierarchy_compares_segments_not_text_prefixes() -> Result<(), NamespaceError> {
    let root = NamespacePath::root(NamespaceSegment::new("uia")?);
    let owner = root.child(NamespaceSegment::new("root")?)?;
    let worker = owner.child(NamespaceSegment::new("worker")?)?;
    let sibling = root.child(NamespaceSegment::new("root-other")?)?;
    assert!(root.is_ancestor_of(&worker));
    assert!(owner.is_ancestor_of(&worker));
    assert!(!owner.is_ancestor_of(&sibling));
    assert!(!owner.is_ancestor_of(&owner));
    assert!(owner.contains(&owner));
    assert_eq!(worker.parent(), Some(owner.clone()));
    assert_eq!(worker.to_string(), "uia/root/worker");
    assert!(root.parent().is_none());
    Ok(())
}

#[test]
fn depth_is_bounded_before_allocating_another_child() -> Result<(), NamespaceError> {
    let segment = NamespaceSegment::new("x")?;
    let mut path = NamespacePath::root(segment.clone());
    for _ in 1..MAX_NAMESPACE_DEPTH {
        path = path.child(segment.clone())?;
    }
    assert!(matches!(
        path.child(segment),
        Err(NamespaceError::DepthLimit)
    ));
    assert_eq!(path.depth(), MAX_NAMESPACE_DEPTH);
    Ok(())
}

#[test]
fn generation_is_nonzero_and_never_wraps() {
    assert!(NamespaceGeneration::new(0).is_none());
    assert_eq!(
        NamespaceGeneration::INITIAL
            .next()
            .map(NamespaceGeneration::get),
        Some(2)
    );
    assert!(
        NamespaceGeneration::new(u64::MAX)
            .and_then(NamespaceGeneration::next)
            .is_none()
    );
}

#[test]
fn serde_roundtrip_revalidates_all_path_segments_and_generation()
-> Result<(), Box<dyn std::error::Error>> {
    let path: NamespacePath = "system/onion/client-01".parse()?;
    let encoded = serde_json::to_string(&path)?;
    assert_eq!(encoded, "\"system/onion/client-01\"");
    assert_eq!(serde_json::from_str::<NamespacePath>(&encoded)?, path);
    for invalid in ["\"\"", "\"a//b\"", "\"a/../b\"", "\"/a\"", "\"a/\""] {
        assert!(serde_json::from_str::<NamespacePath>(invalid).is_err());
    }
    assert!(serde_json::from_str::<NamespaceGeneration>("0").is_err());
    assert_eq!(
        serde_json::from_str::<NamespaceGeneration>("1")?,
        NamespaceGeneration::INITIAL
    );
    Ok(())
}

#[test]
fn runtime_namespace_reference_never_crosses_job_scopes() -> Result<(), Box<dyn std::error::Error>>
{
    let scope_a = crate::JobScopeId::new("tenant-a")?;
    let scope_b = crate::JobScopeId::new("tenant-b")?;
    let parent = RuntimeNamespace::new(
        scope_a.clone(),
        "uia/root".parse()?,
        NamespaceGeneration::INITIAL,
    );
    let child = RuntimeNamespace::new(
        scope_a,
        "uia/root/worker".parse()?,
        NamespaceGeneration::INITIAL,
    );
    let foreign = RuntimeNamespace::new(
        scope_b,
        "uia/root/worker".parse()?,
        NamespaceGeneration::INITIAL,
    );
    assert!(parent.is_ancestor_path_of(&child));
    assert!(!parent.is_ancestor_path_of(&foreign));
    let next = RuntimeNamespace::new(
        child.scope().clone(),
        child.path().clone(),
        child.generation().next().ok_or("generation exhausted")?,
    );
    assert_ne!(child, next);
    assert_eq!(
        serde_json::from_str::<RuntimeNamespace>(&serde_json::to_string(&child)?)?,
        child
    );
    Ok(())
}
