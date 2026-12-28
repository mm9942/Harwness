use super::*;
use harw_job_core::{JobScopeId, NamespaceSegment};
use std::num::NonZeroUsize;

fn cap(value: usize) -> Result<NonZeroUsize, Box<dyn std::error::Error>> {
    NonZeroUsize::new(value).ok_or_else(|| "invalid test capacity".into())
}

#[test]
fn parent_retirement_fences_all_descendants_and_keeps_other_scopes()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = NamespaceRegistry::new(cap(8)?);
    let a = JobScopeId::new("tenant-a")?;
    let b = JobScopeId::new("tenant-b")?;
    let root = registry.register_root(a, NamespaceSegment::new("uia")?)?;
    let foreign = registry.register_root(b, NamespaceSegment::new("uia")?)?;
    let child = registry.register_child(&root, NamespaceSegment::new("root")?)?;
    let grandchild = registry.register_child(&child, NamespaceSegment::new("worker")?)?;
    assert!(registry.is_current(&child)?);
    let retired = registry.retire_subtree(&root)?;
    assert_eq!(
        retired,
        vec![grandchild.clone(), child.clone(), root.clone()]
    );
    assert!(matches!(
        registry.confirm_drained(&root),
        Err(NamespaceRegistryError::DescendantsStillDraining)
    ));
    for id in &retired {
        registry.confirm_drained(id)?;
    }
    assert!(!registry.is_current(&root)?);
    assert!(!registry.is_current(&child)?);
    assert!(!registry.is_current(&grandchild)?);
    assert!(registry.is_current(&foreign)?);
    assert!(matches!(
        registry.register_child(&root, NamespaceSegment::new("late")?),
        Err(NamespaceRegistryError::StaleNamespace)
    ));
    Ok(())
}

#[test]
fn recreated_path_has_new_generation_and_stale_parent_cannot_attach()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = NamespaceRegistry::new(cap(8)?);
    let scope = JobScopeId::new("tenant")?;
    let root = registry.register_root(scope.clone(), NamespaceSegment::new("uia")?)?;
    let child = registry.register_child(&root, NamespaceSegment::new("worker")?)?;
    let draining = registry.retire_subtree(&root)?;
    assert!(matches!(
        registry.register_root(scope.clone(), NamespaceSegment::new("uia")?),
        Err(NamespaceRegistryError::StillDraining)
    ));
    for id in &draining {
        registry.confirm_drained(id)?;
    }
    let replacement = registry.register_root(scope, NamespaceSegment::new("uia")?)?;
    let successor = registry.register_child(&replacement, NamespaceSegment::new("worker")?)?;
    assert!(replacement.generation() > root.generation());
    assert!(successor.generation() > child.generation());
    assert!(registry.is_current(&successor)?);
    assert!(matches!(
        registry.retire_subtree(&root),
        Err(NamespaceRegistryError::StaleNamespace)
    ));
    assert!(matches!(
        registry.register_child(&replacement, NamespaceSegment::new("worker")?),
        Err(NamespaceRegistryError::AlreadyActive)
    ));
    Ok(())
}

#[test]
fn bounded_tombstones_are_not_evicted_to_make_room() -> Result<(), Box<dyn std::error::Error>> {
    let registry = NamespaceRegistry::new(cap(2)?);
    let scope = JobScopeId::new("tenant")?;
    let root = registry.register_root(scope.clone(), NamespaceSegment::new("uia")?)?;
    let child = registry.register_child(&root, NamespaceSegment::new("worker")?)?;
    registry.retire_subtree(&child)?;
    assert!(matches!(
        registry.register_child(&root, NamespaceSegment::new("worker")?),
        Err(NamespaceRegistryError::StillDraining)
    ));
    registry.confirm_drained(&child)?;
    assert!(matches!(
        registry.register_child(&root, NamespaceSegment::new("different")?),
        Err(NamespaceRegistryError::CapacityExhausted)
    ));
    let replacement = registry.register_child(&root, NamespaceSegment::new("worker")?)?;
    assert!(replacement.generation() > child.generation());
    Ok(())
}
