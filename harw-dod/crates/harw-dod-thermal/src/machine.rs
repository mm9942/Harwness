//! Ob dieses Gerät eine virtuelle Maschine ist — nur als kurze Begründung
//! dafür, dass Hardware wie ein Temperatursensor fehlt.
//!
//! # Verantwortungsbereich
//! [`is_virtual_machine`] liest zwei DMI-Felder und die Prozessorflags über
//! den Lesebereich des Aufrufers. Kein Beleg heißt „unbekannt", nie „echte
//! Hardware". Die DMI-Texte verlassen dieses Modul nicht und werden nicht
//! geloggt; Seriennummern und UUIDs werden nicht gelesen.
//!
//! # Fehler
//! Keine: eine fehlende, unlesbare oder zu große Datei ist schlicht kein
//! Beleg.

use std::path::Path;

use harw_dod_cap::ReadScope;

/// DMI-Hersteller (`sys_vendor`), die nur in virtuellen Maschinen stehen.
const VIRTUAL_VENDORS: [&str; 7] = [
    "QEMU",
    "VMware, Inc.",
    "innotek GmbH",
    "Xen",
    "Bochs",
    "BHYVE",
    "Parallels",
];

/// Anfänge des DMI-Produktnamens (`product_name`) virtueller Maschinen.
/// „Amazon EC2" und „Google Compute Engine" fehlen bewusst: beide gibt es
/// auch als echte Hardware.
const VIRTUAL_PRODUCT_PREFIXES: [&str; 8] = [
    "Standard PC (",
    "KVM",
    "VirtualBox",
    "VMware",
    "HVM domU",
    "Droplet",
    "OpenStack",
    "vServer",
];

/// Prozessorflag, das ein Hypervisor seinem Gast setzt.
const HYPERVISOR_FLAG: &str = "hypervisor";

/// Ob `/sys` oder `/proc` belegen, dass dieses Gerät eine virtuelle Maschine
/// ist.
///
/// # Description
/// Prüft `sys_vendor` und `product_name` unter `dmi_dir` gegen feste Listen
/// (ohne Groß-/Kleinschreibung) und die `flags`-Zeile von `cpuinfo` auf das
/// ganze Wort `hypervisor`. Microsoft zählt nur zusammen mit dem Produkt
/// „Virtual Machine", weil derselbe Hersteller auch Geräte baut.
///
/// # Arguments
/// - `scope` (`&ReadScope`): Lesebereich des Aufrufers; dieser Aufruf
///   erweitert ihn nicht.
/// - `dmi_dir` (`&Path`): real `/sys/devices/virtual/dmi/id`.
/// - `cpuinfo` (`&Path`): real `/proc/cpuinfo`.
///
/// # Returns
/// `true` nur mit Beleg; `false` heißt „kein Beleg", auch bei jedem
/// Lesefehler.
///
/// # Examples
/// ```rust
/// use harw_dod_cap::ReadScope;
/// use harw_dod_thermal::machine::is_virtual_machine;
/// use std::path::Path;
///
/// let nothing = ReadScope::from_roots([]);
/// assert!(!is_virtual_machine(
///     &nothing,
///     Path::new("/sys/devices/virtual/dmi/id"),
///     Path::new("/proc/cpuinfo"),
/// ));
/// ```
#[must_use]
pub fn is_virtual_machine(scope: &ReadScope, dmi_dir: &Path, cpuinfo: &Path) -> bool {
    dmi_names_a_virtual_machine(scope, dmi_dir) || cpu_reports_a_hypervisor(scope, cpuinfo)
}

fn dmi_names_a_virtual_machine(scope: &ReadScope, dmi_dir: &Path) -> bool {
    let field = |name: &str| {
        harw_dod_readfs::read_first_line(scope, &dmi_dir.join(name))
            .map(|line| line.trim().to_owned())
            .unwrap_or_default()
    };
    let vendor = field("sys_vendor");
    let product = field("product_name");
    VIRTUAL_VENDORS
        .iter()
        .any(|known| vendor.eq_ignore_ascii_case(known))
        || VIRTUAL_PRODUCT_PREFIXES
            .iter()
            .any(|known| starts_with_ignore_case(&product, known))
        || (vendor.eq_ignore_ascii_case("Microsoft Corporation")
            && product.eq_ignore_ascii_case("Virtual Machine"))
}

fn starts_with_ignore_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn cpu_reports_a_hypervisor(scope: &ReadScope, cpuinfo: &Path) -> bool {
    harw_dod_readfs::read_lines(scope, cpuinfo).is_ok_and(|lines| {
        lines
            .iter()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.trim() == "flags")
            .any(|(_, flags)| flags.split_whitespace().any(|flag| flag == HYPERVISOR_FLAG))
    })
}

#[cfg(test)]
mod tests {
    use harw_dod_cap::ReadScope;

    use super::is_virtual_machine;
    use crate::test_support::{TestResult, ctx};

    /// Legt die genannten Dateien in einem frischen Verzeichnis an und fragt
    /// sie ab; `None` lässt die Datei weg.
    fn detect(
        vendor: Option<&str>,
        product: Option<&str>,
        cpuinfo: Option<&str>,
    ) -> TestResult<bool> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        for (name, content) in [
            ("sys_vendor", vendor),
            ("product_name", product),
            ("cpuinfo", cpuinfo),
        ] {
            if let Some(content) = content {
                std::fs::write(dir.path().join(name), format!("{content}\n"))
                    .map_err(ctx("Testdatei schreiben"))?;
            }
        }
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        Ok(is_virtual_machine(
            &scope,
            dir.path(),
            &dir.path().join("cpuinfo"),
        ))
    }

    #[test]
    fn test_known_dmi_names_are_evidence() -> TestResult {
        for (vendor, product) in [
            (Some("QEMU"), Some("Standard PC (i440FX + PIIX, 1996)")),
            (Some("qemu"), None),
            (Some("Hetzner"), Some("vServer")),
            (None, Some("KVM")),
            (Some("Microsoft Corporation"), Some("Virtual Machine")),
        ] {
            assert!(detect(vendor, product, None)?, "{vendor:?} {product:?}");
        }
        Ok(())
    }

    #[test]
    fn test_hypervisor_flag_alone_is_evidence() -> TestResult {
        assert!(detect(
            Some("Amazon EC2"),
            Some("m7i.large"),
            Some("processor\t: 0\nflags\t\t: fpu vme hypervisor lahf_lm"),
        )?);
        Ok(())
    }

    #[test]
    fn test_real_hardware_and_ambiguous_names_are_no_evidence() -> TestResult {
        let flags = Some("flags\t\t: fpu vme lahf_lm");
        for (vendor, product) in [
            ("Dell Inc.", "PowerEdge R640"),
            ("Amazon EC2", "m7i.metal-24xl"),
            ("Google", "Google Compute Engine"),
            ("Microsoft Corporation", "Surface Laptop"),
        ] {
            assert!(!detect(Some(vendor), Some(product), flags)?, "{vendor}");
        }
        Ok(())
    }

    #[test]
    fn test_hypervisor_outside_the_flags_or_inside_a_word_is_no_evidence() -> TestResult {
        for cpuinfo in [
            "model name\t: hypervisor cpu",
            "vmx flags\t: hypervisor",
            "flags\t\t: fpu nohypervisor hypervisor_guest",
        ] {
            assert!(!detect(None, None, Some(cpuinfo))?, "{cpuinfo}");
        }
        Ok(())
    }

    #[test]
    fn test_missing_files_and_a_foreign_scope_are_no_evidence() -> TestResult {
        assert!(!detect(None, None, None)?);

        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::write(dir.path().join("sys_vendor"), "QEMU\n").map_err(ctx("sys_vendor"))?;
        let elsewhere = tempfile::tempdir().map_err(ctx("zweites tempdir"))?;
        let scope = ReadScope::from_roots([elsewhere.path().to_path_buf()]);
        assert!(!is_virtual_machine(
            &scope,
            dir.path(),
            &dir.path().join("cpuinfo"),
        ));
        Ok(())
    }
}
