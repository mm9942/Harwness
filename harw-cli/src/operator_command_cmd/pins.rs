//! Resolve a target without silently choosing among repeated pin rows.

pub(super) fn selected_pin<'a>(
    pins: &'a str,
    expected_node: &str,
) -> Result<&'a str, &'static str> {
    // Key encoding/identity validation stays with the existing peer parser.
    // Its pin table overwrites duplicate nodes, so inspect the original rows
    // before constructing the selected SDK profile.
    let mut selected = None;
    for (node, public_key) in pins
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('|'))
    {
        if node.trim() == expected_node && selected.replace(public_key.trim()).is_some() {
            return Err("Selected command host has duplicate peer pins in the enrolled profile");
        }
    }
    selected.ok_or("Selected command host has no pinned key in the enrolled profile")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_or_repeated_target_pin_is_refused() {
        for pins in ["node|first\nnode|second", "node|same\n node |same"] {
            assert!(selected_pin(pins, "node").is_err());
        }
    }

    #[test]
    fn unambiguous_enrollment_resolves_exact_target() {
        assert_eq!(
            selected_pin("# header\nother|different\n node | exact \n", "node"),
            Ok("exact")
        );
        assert!(selected_pin("other|different", "node").is_err());
    }
}
