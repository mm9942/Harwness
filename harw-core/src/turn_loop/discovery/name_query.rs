//! Search spelling is not an execution identity or grant.

pub(super) fn matches(name: &str, query: &str) -> bool {
    let canonical = name.to_ascii_lowercase();
    canonical.contains(query)
        || (query.contains('_') && canonical.replace('.', "_").contains(query))
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn finds_canonical_name_from_provider_spelling() {
        assert!(matches("palace.recall", "palace_recall"));
        assert!(matches("diary.read", "diary_read"));
        assert!(matches("mcp.fixture.lookup", "mcp_fixture"));
    }

    #[test]
    fn keeps_original_name_search_and_does_not_match_unrelated_terms() {
        assert!(matches("Palace.Recall", "palace.recall"));
        assert!(matches("palace.recall", "recall"));
        assert!(matches("palace.recall", ""));
        assert!(!matches("palace.recall", "diary_read"));
        assert!(!matches("palace.recall", "palace-recall"));
    }

    #[test]
    fn collision_spellings_remain_search_matches_not_identity_resolution() {
        assert!(matches("a.b", "a_b"));
        assert!(matches("a_b", "a_b"));
    }
}
