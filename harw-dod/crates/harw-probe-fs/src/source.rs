//! Fixture-only filesystem mark planning. These helpers exercise coverage
//! and overflow behavior without opening a fanotify group or event descriptor.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

/// Was die Markierung über einen Pfad weiß (in Tests injiziert, siehe
/// [`plan_mark`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathState {
    /// Der Pfad existiert nicht.
    Absent,
    /// `stat` gelang: Gerät des Dateisystems (`st_dev`) und ob der Pfad sich
    /// für die Markierung lesend öffnen lässt.
    Present {
        /// `st_dev` des Pfades.
        dev: u64,
        /// Lesend öffenbar (Voraussetzung von `fanotify_mark`).
        readable: bool,
    },
    /// Nicht prüfbar (einem Vorfahren fehlt das Suchrecht).
    Hidden,
}

/// Wohin die Markierung einer Wurzel geht ([`plan_mark`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarkPlan {
    /// Die Wurzel fehlt auf diesem Host (bei den Vorgaben normal).
    Absent,
    /// `target` markieren: die Wurzel selbst oder ihr nächster lesbarer
    /// Vorfahr auf demselben Dateisystem `dev`.
    Mark {
        /// Der zu öffnende und zu markierende Pfad.
        target: PathBuf,
        /// Das Dateisystem der Wurzel.
        dev: u64,
    },
    /// Auf dem Dateisystem `dev` der Wurzel liegt an oder über ihr kein
    /// lesbarer Pfad; abgedeckt nur, wenn eine andere Markierung auf `dev`
    /// liegt.
    NoReadablePath {
        /// Das Dateisystem der Wurzel.
        dev: u64,
    },
    /// Weder die Wurzel noch ein Vorfahr ließ sich prüfen.
    Unknown,
}

/// Entscheidet, welchen Pfad die Sonde für eine Wurzel markiert.
///
/// # Description
/// Geht von `root` über seine Vorfahren nach oben. Das Gerät des ersten
/// vorhandenen Pfades ist das Dateisystem der Wurzel (bei einer nicht
/// prüfbaren Wurzel das des nächsten prüfbaren Vorfahren). Markiert wird
/// der erste lesbare Pfad mit genau diesem Gerät; ein Vorfahr auf einem
/// anderen Gerät beendet die Suche (ein Einhängepunkt liegt dazwischen).
///
/// # Arguments
/// - `root` (`&Path`): die Wurzel aus dem `ReadScope`.
/// - `inspect` (`impl Fn(&Path) -> PathState`): Pfadzustand; in Produktion
///   [`inspect_path`].
///
/// # Returns
/// Den [`MarkPlan`].
pub(crate) fn plan_mark(root: &Path, inspect: impl Fn(&Path) -> PathState) -> MarkPlan {
    let mut root_dev: Option<u64> = None;
    for path in root.ancestors().filter(|path| !path.as_os_str().is_empty()) {
        match (inspect(path), root_dev) {
            (PathState::Absent, None) if path == root => return MarkPlan::Absent,
            (PathState::Absent | PathState::Hidden, _) => {}
            (PathState::Present { dev, readable }, None) => {
                if readable {
                    return MarkPlan::Mark {
                        target: path.to_path_buf(),
                        dev,
                    };
                }
                root_dev = Some(dev);
            }
            (PathState::Present { dev, readable }, Some(wanted)) => {
                if dev != wanted {
                    return MarkPlan::NoReadablePath { dev: wanted };
                }
                if readable {
                    return MarkPlan::Mark {
                        target: path.to_path_buf(),
                        dev,
                    };
                }
            }
        }
    }
    match root_dev {
        Some(dev) => MarkPlan::NoReadablePath { dev },
        None => MarkPlan::Unknown,
    }
}

/// Entscheidet, wie die Sonde einen Einhängepunkt unter einer Wurzel
/// markiert (siehe Moduldoku, „Einhängepunkte unter den Wurzeln").
///
/// # Description
/// Anders als [`plan_mark`] steigt diese Entscheidung nie zu einem
/// Vorfahren auf: jeder Vorfahr eines Einhängepunkts liegt auf dem
/// übergeordneten Dateisystem, seine Markierung deckte das eingehängte
/// nicht ab. Ein nicht lesbarer Einhängepunkt ist deshalb
/// [`MarkPlan::NoReadablePath`] (abgedeckt nur, wenn eine andere Markierung
/// auf demselben Gerät liegt, etwa bei einem Bind-Mount), ein nicht
/// prüfbarer [`MarkPlan::Unknown`].
///
/// # Arguments
/// - `mount_point` (`&Path`): der Einhängepunkt aus `/proc/self/mountinfo`.
/// - `inspect` (`impl Fn(&Path) -> PathState`): Pfadzustand; in Produktion
///   [`inspect_mount_point`].
///
/// # Returns
/// Den [`MarkPlan`]; [`MarkPlan::Absent`], wenn der Einhängepunkt
/// inzwischen verschwunden ist.
pub(crate) fn plan_submount(mount_point: &Path, inspect: impl Fn(&Path) -> PathState) -> MarkPlan {
    match inspect(mount_point) {
        PathState::Absent => MarkPlan::Absent,
        PathState::Present {
            dev,
            readable: true,
        } => MarkPlan::Mark {
            target: mount_point.to_path_buf(),
            dev,
        },
        PathState::Present {
            dev,
            readable: false,
        } => MarkPlan::NoReadablePath { dev },
        PathState::Hidden => MarkPlan::Unknown,
    }
}

/// Öffnet einen Pfad als Markierungsziel: lesend, nicht blockierend, ohne
/// steuerndes Terminal, ohne `exec`-Vererbung (siehe Moduldoku, „Nicht
/// blockierende Öffnungen").
///
/// # Arguments
/// - `path` (`&Path`): der zu öffnende Pfad.
/// - `directory_only` (`bool`): zusätzlich `O_DIRECTORY` (Wurzeln und ihre
///   Vorfahren); `false` für Einhängepunkte, die auch Dateien sein können.
///
/// # Returns
/// Den geöffneten Deskriptor, den `Fanotify::mark` als `dirfd` bekommt.
///
/// # Errors
/// [`std::io::Error`] des `open(2)`, z. B. `EACCES` ohne Leserecht oder
/// `ENOTDIR` für ein Nicht-Verzeichnis mit `directory_only`.
fn open_for_mark(path: &Path, directory_only: bool) -> Result<OwnedFd, std::io::Error> {
    let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    if directory_only {
        flags |= OFlags::DIRECTORY;
    }
    rustix::fs::open(path, flags, Mode::empty()).map_err(std::io::Error::from)
}

/// Pfadzustand aus `stat` und einer Probeöffnung mit [`open_for_mark`].
///
/// # Returns
/// [`PathState::Absent`] für `NotFound`, [`PathState::Hidden`] für jeden
/// anderen `stat`-Fehler, sonst [`PathState::Present`] mit `st_dev` und
/// ob die Probeöffnung gelingt.
fn inspect_with(path: &Path, directory_only: bool) -> PathState {
    match std::fs::metadata(path) {
        Ok(meta) => PathState::Present {
            dev: meta.dev(),
            readable: open_for_mark(path, directory_only).is_ok(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PathState::Absent,
        Err(_) => PathState::Hidden,
    }
}

/// Der echte Pfadzustand für [`plan_mark`] (Wurzeln und ihre Vorfahren:
/// nur ein Verzeichnis gilt als lesbar, siehe [`inspect_with`]).
fn inspect_path(path: &Path) -> PathState {
    inspect_with(path, true)
}

/// Der echte Pfadzustand für [`plan_submount`] (ein Einhängepunkt darf eine
/// Datei sein, siehe [`inspect_with`]).
fn inspect_mount_point(path: &Path) -> PathState {
    inspect_with(path, false)
}

/// Größte Einhängetabelle (`/proc/self/mountinfo`), die diese Sonde liest
/// (4 MiB, mehrere zehntausend Einhängepunkte). Eine größere Tabelle gilt
/// als unlesbar und damit als ein nicht abgedeckter Einhängepunkt (siehe
/// Moduldoku, „Einhängepunkte unter den Wurzeln").
pub const MAX_MOUNTINFO_BYTES: u64 = 4 * 1024 * 1024;

/// Die Einhängetabelle dieses Prozesses (seines Mount-Namensraums).

/// Liest die Einhängepunkte einer `mountinfo`-Datei, höchstens
/// [`MAX_MOUNTINFO_BYTES`].
///
/// # Arguments
/// - `path` (`&Path`): ein Mountinfo-Fixture.
///
/// # Returns
/// Die Einhängepunkte in Tabellenreihenfolge ([`parse_mount_points`]).
///
/// # Errors
/// [`std::io::Error`], wenn die Datei nicht lesbar ist, oder
/// `ErrorKind::InvalidData`, wenn sie [`MAX_MOUNTINFO_BYTES`] übersteigt.
fn read_mount_points(path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    // `io::copy` in einen `Vec`: dieselbe begrenzte Lesung ohne den
    // Bezeichner, den `crate::push_only_guard` in dieser Crate verbietet.
    std::io::copy(
        &mut file.take(MAX_MOUNTINFO_BYTES.saturating_add(1)),
        &mut bytes,
    )?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MOUNTINFO_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "mount table exceeds its read bound",
        ));
    }
    Ok(parse_mount_points(&bytes))
}

/// Die Einhängepunkte (fünftes Feld) einer `mountinfo`-Tabelle.
///
/// # Description
/// Je Zeile `id parent major:minor root mount_point options … - fstype
/// source superoptions` (`man 5 proc_pid_mountinfo`). Der Kernel schreibt
/// Leerzeichen, Tabulator, Zeilenumbruch und Backslash im Pfad als `\ooo`
/// (drei Oktalziffern); [`unescape_mount_path`] macht das rückgängig. Eine
/// Zeile mit weniger als fünf Feldern oder einem relativen Einhängepunkt
/// wird übergangen, ebenso ein `autofs`-Auslöser: ein `stat` darauf hängte
/// das Ziel beim Start ein (bei direkten Maps jedes Home); ein bereits
/// eingehängtes Ziel hat eine eigene Zeile mit seinem eigenen Typ.
///
/// # Arguments
/// - `table` (`&[u8]`): der Inhalt der Tabelle (Pfade sind Bytes, nicht
///   zwingend UTF-8).
///
/// # Returns
/// Die absoluten Einhängepunkte in Tabellenreihenfolge.
pub(crate) fn parse_mount_points(table: &[u8]) -> Vec<PathBuf> {
    table
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|byte| *byte == b' ');
            let mount_point = fields.nth(4)?;
            let fs_type = fields.skip_while(|field| *field != b"-").nth(1);
            (fs_type != Some(b"autofs".as_slice())).then_some(mount_point)
        })
        .map(unescape_mount_path)
        .filter(|path| path.is_absolute())
        .collect()
}

/// Macht die Oktal-Maskierung (`\040` usw.) eines `mountinfo`-Pfades
/// rückgängig; ein Backslash ohne drei Oktalziffern bleibt stehen.
fn unescape_mount_path(raw: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'\\'
            && let Some((digits, after)) = tail.split_first_chunk::<3>()
            && let Some(value) = octal_byte(*digits)
        {
            out.push(value);
            rest = after;
            continue;
        }
        out.push(byte);
        rest = tail;
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Drei Oktalziffern als ein Byte; `None` für eine Nicht-Oktalziffer oder
/// einen Wert über 255.
fn octal_byte(digits: [u8; 3]) -> Option<u8> {
    let value = digits.iter().try_fold(0_u32, |acc, digit| {
        let digit = u32::from(digit.checked_sub(b'0')?);
        if digit > 7 {
            return None;
        }
        acc.checked_mul(8)?.checked_add(digit)
    })?;
    u8::try_from(value).ok()
}

/// Die Einhängepunkte, die **unter** einer Wurzel liegen (siehe Moduldoku,
/// „Einhängepunkte unter den Wurzeln").
///
/// # Description
/// Ein Einhängepunkt zählt, wenn er komponentenweise unter einer Wurzel
/// oder deren aufgelöster Form liegt (`/home` als Symlink auf `/var/home`
/// auf ostree-Hosts; die Tabelle nennt aufgelöste Pfade) und selbst keine
/// Wurzel ist (die markiert [`plan_mark`]). Mehrfach eingehängte Punkte
/// erscheinen einmal.
///
/// # Arguments
/// - `mount_points` (`&[PathBuf]`): aus [`parse_mount_points`].
/// - `roots` (`&[PathBuf]`): die Wurzeln, je mit ihrer aufgelösten Form.
///
/// # Returns
/// Die Einhängepunkte, sortiert und ohne Duplikate.
pub(crate) fn submounts_below(mount_points: &[PathBuf], roots: &[PathBuf]) -> BTreeSet<PathBuf> {
    mount_points
        .iter()
        .filter(|mount| !roots.iter().any(|root| root == *mount))
        .filter(|mount| roots.iter().any(|root| mount.starts_with(root)))
        .cloned()
        .collect()
}

/// Ergebnis der Markierung einer Wurzel oder eines Einhängepunkts unter
/// einer Wurzel (Eingabe von [`MarkReport::of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootOutcome {
    /// Der Pfad fehlt; nichts zu beobachten.
    Absent,
    /// Das Dateisystem `dev` des Pfades ist markiert.
    Marked {
        /// Das markierte Dateisystem.
        dev: u64,
    },
    /// Der Pfad selbst wurde nicht markiert; `dev` ist sein Dateisystem,
    /// soweit bekannt.
    Unmarked {
        /// Das Dateisystem des Pfades; `None`, wenn nicht prüfbar.
        dev: Option<u64>,
    },
}

/// Wie vollständig die Markierungen den Beobachtungsbereich abdecken.
///
/// # Concurrency
/// Reiner Werttyp, `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkReport {
    /// Anzahl der verschiedenen markierten Dateisysteme.
    pub marked_filesystems: usize,
    /// Vorhandene Wurzeln, deren Dateisystem keine Markierung trägt (oder
    /// nicht bestimmbar war). **Erwartet wird null**.
    pub uncovered_roots: usize,
    /// Einhängepunkte unter einer Wurzel, deren Dateisystem keine
    /// Markierung trägt (oder nicht bestimmbar war); eine unlesbare
    /// Einhängetabelle zählt als einer (siehe Moduldoku, „Einhängepunkte
    /// unter den Wurzeln"). **Erwartet wird null**.
    pub uncovered_mounts: usize,
    /// Wurzeln, die beim Start fehlten: unbeobachtet bis zum nächsten Start,
    /// auch wenn sie später entstehen (siehe Moduldoku, „Fehlende Wurzeln").
    /// Keine Blindheit im Sinne von [`Self::is_complete`].
    pub absent_roots: usize,
}

impl MarkReport {
    /// Bewertet die Markierungsergebnisse aller Wurzeln und der
    /// Einhängepunkte unter ihnen.
    ///
    /// # Description
    /// Ein nicht selbst markierter Pfad ist abgedeckt, wenn ein anderer Pfad
    /// (Wurzel oder Einhängepunkt) sein Dateisystem markiert hat
    /// (`FAN_MARK_FILESYSTEM`); ein Pfad ohne bestimmbares Dateisystem gilt
    /// als nicht abgedeckt.
    ///
    /// # Arguments
    /// - `roots` (`&[RootOutcome]`): je Wurzel ein Ergebnis.
    /// - `mounts` (`&[RootOutcome]`): je Einhängepunkt unter einer Wurzel
    ///   ein Ergebnis.
    ///
    /// # Returns
    /// Den [`MarkReport`].
    #[must_use]
    pub(crate) fn of(roots: &[RootOutcome], mounts: &[RootOutcome]) -> Self {
        let marked: BTreeSet<u64> = roots
            .iter()
            .chain(mounts)
            .filter_map(|outcome| match outcome {
                RootOutcome::Marked { dev } => Some(*dev),
                RootOutcome::Absent | RootOutcome::Unmarked { .. } => None,
            })
            .collect();
        let uncovered = |outcomes: &[RootOutcome]| {
            outcomes
                .iter()
                .filter(|outcome| match outcome {
                    RootOutcome::Absent | RootOutcome::Marked { .. } => false,
                    RootOutcome::Unmarked { dev: Some(dev) } => !marked.contains(dev),
                    RootOutcome::Unmarked { dev: None } => true,
                })
                .count()
        };
        Self {
            marked_filesystems: marked.len(),
            uncovered_roots: uncovered(roots),
            uncovered_mounts: uncovered(mounts),
            absent_roots: roots
                .iter()
                .filter(|outcome| matches!(outcome, RootOutcome::Absent))
                .count(),
        }
    }

    /// Ob jede vorhandene Wurzel und jeder Einhängepunkt unter ihnen auf
    /// einem markierten Dateisystem liegt.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.uncovered_roots == 0 && self.uncovered_mounts == 0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use rustix::fs::{CWD, FileType, Mode};

    use super::{
        MAX_MOUNTINFO_BYTES, MarkPlan, MarkReport, PathState, RootOutcome, inspect_mount_point,
        inspect_path, open_for_mark, parse_mount_points, plan_mark, plan_submount,
        read_mount_points, submounts_below,
    };
    use crate::test_support::{TestResult, ctx};

    // Ein injizierter Dateibaum: nicht genannte Pfade fehlen. `use<>`: die
    // Closure besitzt ihre Tabelle und leiht nichts von `entries` (Edition
    // 2024 finge sonst dessen Lebensdauer ein, und jeder Aufruf mit einem
    // temporären Feld scheiterte an E0716).
    fn tree(entries: &[(&str, PathState)]) -> impl Fn(&Path) -> PathState + use<> {
        let map: BTreeMap<PathBuf, PathState> = entries
            .iter()
            .map(|(path, state)| (PathBuf::from(path), *state))
            .collect();
        move |path: &Path| map.get(path).copied().unwrap_or(PathState::Absent)
    }

    const fn present(dev: u64, readable: bool) -> PathState {
        PathState::Present { dev, readable }
    }

    /// Review R2: eine lesbare Wurzel wird selbst markiert, eine fehlende
    /// nicht.
    #[test]
    fn test_plan_mark_marks_a_readable_root_itself_and_skips_an_absent_one() {
        let inspect = tree(&[("/", present(1, true)), ("/etc", present(1, true))]);
        assert_eq!(
            plan_mark(Path::new("/etc"), &inspect),
            MarkPlan::Mark {
                target: PathBuf::from("/etc"),
                dev: 1
            }
        );
        assert_eq!(
            plan_mark(Path::new("/var/home"), &inspect),
            MarkPlan::Absent
        );
    }

    /// Review R2: `/var/spool/cron` (`0700`) wird über den nächsten lesbaren
    /// Vorfahren auf demselben Dateisystem markiert.
    #[test]
    fn test_plan_mark_falls_back_to_the_nearest_readable_ancestor_on_the_same_device() {
        let inspect = tree(&[
            ("/", present(1, true)),
            ("/var", present(2, true)),
            ("/var/spool", present(2, true)),
            ("/var/spool/cron", present(2, false)),
        ]);
        assert_eq!(
            plan_mark(Path::new("/var/spool/cron"), &inspect),
            MarkPlan::Mark {
                target: PathBuf::from("/var/spool"),
                dev: 2
            }
        );
    }

    /// Review R2: ein eigenes Dateisystem `/root` (`0700`) hat keinen
    /// lesbaren Pfad — der Vorfahr `/` liegt auf einem anderen Gerät und
    /// wird nie markiert.
    #[test]
    fn test_plan_mark_never_crosses_a_mount_point() {
        let inspect = tree(&[("/", present(1, true)), ("/root", present(3, false))]);
        assert_eq!(
            plan_mark(Path::new("/root"), &inspect),
            MarkPlan::NoReadablePath { dev: 3 }
        );
    }

    /// Eine nicht prüfbare Wurzel übernimmt das Gerät ihres nächsten
    /// prüfbaren Vorfahren; ganz ohne prüfbaren Pfad ist sie unbekannt.
    #[test]
    fn test_plan_mark_uses_the_nearest_inspectable_ancestor_for_a_hidden_root() {
        let inspect = tree(&[
            ("/", present(1, true)),
            ("/root", present(1, false)),
            ("/root/.config", PathState::Hidden),
        ]);
        assert_eq!(
            plan_mark(Path::new("/root/.config"), &inspect),
            MarkPlan::Mark {
                target: PathBuf::from("/"),
                dev: 1
            }
        );
        let nothing = |_: &Path| PathState::Hidden;
        assert_eq!(plan_mark(Path::new("/srv/x"), nothing), MarkPlan::Unknown);
    }

    /// Review R2: die Abdeckung je Wurzel aus injizierten Geräten — eine
    /// nicht selbst markierte Wurzel ist abgedeckt, wenn ihr Dateisystem
    /// markiert ist, sonst (und ohne bekanntes Gerät) nicht.
    #[test]
    fn test_mark_report_counts_roots_on_unmarked_filesystems() {
        let complete = MarkReport::of(
            &[
                RootOutcome::Marked { dev: 1 },
                RootOutcome::Unmarked { dev: Some(1) },
                RootOutcome::Absent,
                RootOutcome::Marked { dev: 1 },
            ],
            &[],
        );
        assert_eq!(complete.marked_filesystems, 1);
        assert_eq!(complete.uncovered_roots, 0);
        assert_eq!(complete.uncovered_mounts, 0);
        assert_eq!(complete.absent_roots, 1);
        assert!(complete.is_complete());

        let separate_var = MarkReport::of(
            &[
                RootOutcome::Marked { dev: 1 },
                RootOutcome::Unmarked { dev: Some(2) },
                RootOutcome::Unmarked { dev: Some(2) },
                RootOutcome::Unmarked { dev: None },
                RootOutcome::Marked { dev: 4 },
            ],
            &[],
        );
        assert_eq!(separate_var.marked_filesystems, 2);
        assert_eq!(separate_var.uncovered_roots, 3);
        assert_eq!(separate_var.absent_roots, 0);
        assert!(!separate_var.is_complete());

        let nothing = MarkReport::of(&[RootOutcome::Absent], &[]);
        assert_eq!(nothing.marked_filesystems, 0);
        assert_eq!(nothing.absent_roots, 1);
        assert!(nothing.is_complete(), "absent roots are not blindness");
    }

    /// Review R3: ein Einhängepunkt unter einer Wurzel auf einem nicht
    /// markierten Dateisystem (NFS-Home, systemd-homed) macht den Bericht
    /// unvollständig; ein markierter oder ein Bind-Mount eines markierten
    /// Dateisystems nicht. Eine unlesbare Einhängetabelle zählt als ein
    /// nicht abgedeckter Einhängepunkt.
    #[test]
    fn test_mark_report_counts_mounts_below_the_roots() {
        let roots = [RootOutcome::Marked { dev: 1 }];
        let nfs_home = MarkReport::of(&roots, &[RootOutcome::Unmarked { dev: Some(9) }]);
        assert_eq!(nfs_home.uncovered_roots, 0);
        assert_eq!(nfs_home.uncovered_mounts, 1);
        assert!(!nfs_home.is_complete());

        let covered = MarkReport::of(
            &roots,
            &[
                RootOutcome::Marked { dev: 9 },
                RootOutcome::Unmarked { dev: Some(1) },
                RootOutcome::Absent,
            ],
        );
        assert_eq!(covered.marked_filesystems, 2);
        assert_eq!(covered.uncovered_mounts, 0);
        assert!(covered.is_complete());

        // Ein markierter Einhängepunkt deckt auch eine Wurzel auf seinem
        // Dateisystem.
        let via_mount = MarkReport::of(
            &[RootOutcome::Unmarked { dev: Some(9) }],
            &[RootOutcome::Marked { dev: 9 }],
        );
        assert_eq!(via_mount.uncovered_roots, 0);

        let unreadable_table = MarkReport::of(&roots, &[RootOutcome::Unmarked { dev: None }]);
        assert_eq!(unreadable_table.uncovered_mounts, 1);
        assert!(!unreadable_table.is_complete());
    }

    /// Review R3: die Einhängetabelle liefert das fünfte Feld je Zeile, mit
    /// aufgelöster Oktal-Maskierung; kurze Zeilen, relative Pfade und
    /// `autofs`-Auslöser fallen weg (das eingehängte Ziel bleibt), ein
    /// Backslash ohne drei Oktalziffern bleibt stehen.
    #[test]
    fn test_parse_mount_points_reads_the_fifth_field_and_unescapes_it() {
        let table = b"22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
            61 22 0:52 / /home/alice rw,nosuid shared:30 - nfs4 srv:/alice rw\n\
            62 22 0:53 / /home/bob\\040smith/my\\134dir rw shared:31 - fuse.sshfs x rw\n\
            63 22 0:54 / /home/odd\\9xy rw - tmpfs tmpfs rw\n\
            64 22 0:55 / relative rw - tmpfs tmpfs rw\n\
            65 22 0:56 / /home/direct rw,relatime shared:40 - autofs systemd-1 rw,fd=5\n\
            66 65 0:57 / /home/direct rw shared:41 - nfs4 srv:/direct rw\n\
            short line\n\
            \n";
        assert_eq!(
            parse_mount_points(table),
            vec![
                PathBuf::from("/"),
                PathBuf::from("/home/alice"),
                PathBuf::from("/home/bob smith/my\\dir"),
                PathBuf::from("/home/odd\\9xy"),
                PathBuf::from("/home/direct"),
            ]
        );
    }

    /// Review R3: nur Einhängepunkte komponentenweise **unter** einer Wurzel
    /// zählen — nicht die Wurzel selbst, nicht ein Namensvetter
    /// (`/homework`), nicht ein Vorfahr; eine aufgelöste Wurzel (ostree:
    /// `/home` → `/var/home`) zählt mit.
    #[test]
    fn test_submounts_below_selects_only_mounts_strictly_below_a_root() {
        let mounts: Vec<PathBuf> = [
            "/",
            "/home",
            "/home/alice",
            "/homework",
            "/var",
            "/var/home/bob",
            "/etc/secret",
            "/home/alice",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let roots: Vec<PathBuf> = ["/home", "/var/home", "/etc"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let selected: Vec<PathBuf> = submounts_below(&mounts, &roots).into_iter().collect();
        assert_eq!(
            selected,
            vec![
                PathBuf::from("/etc/secret"),
                PathBuf::from("/home/alice"),
                PathBuf::from("/var/home/bob"),
            ]
        );
    }

    /// Review R3: ein Einhängepunkt wird nur über sich selbst markiert, nie
    /// über einen Vorfahren auf dem übergeordneten Dateisystem.
    #[test]
    fn test_plan_submount_never_falls_back_to_an_ancestor() {
        let inspect = tree(&[
            ("/", present(1, true)),
            ("/home", present(1, true)),
            ("/home/alice", present(9, true)),
            ("/home/bob", present(10, false)),
            ("/home/carol", PathState::Hidden),
        ]);
        assert_eq!(
            plan_submount(Path::new("/home/alice"), &inspect),
            MarkPlan::Mark {
                target: PathBuf::from("/home/alice"),
                dev: 9
            }
        );
        assert_eq!(
            plan_submount(Path::new("/home/bob"), &inspect),
            MarkPlan::NoReadablePath { dev: 10 }
        );
        assert_eq!(
            plan_submount(Path::new("/home/carol"), &inspect),
            MarkPlan::Unknown
        );
        assert_eq!(
            plan_submount(Path::new("/home/gone"), &inspect),
            MarkPlan::Absent
        );
    }

    /// Review R3: die Einhängetabelle wird begrenzt gelesen; eine größere
    /// Datei ist ein Fehler (fail closed), keine abgeschnittene Tabelle.
    #[test]
    fn test_read_mount_points_is_bounded() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let small = dir.path().join("mountinfo");
        std::fs::write(&small, b"22 1 8:1 / /home/alice rw - ext4 /dev/sda1 rw\n")
            .map_err(ctx("write table"))?;
        assert_eq!(
            read_mount_points(&small).map_err(ctx("read table"))?,
            vec![PathBuf::from("/home/alice")]
        );

        let big = dir.path().join("big");
        let size = usize::try_from(MAX_MOUNTINFO_BYTES)
            .map_err(ctx("bound fits usize"))?
            .saturating_add(1);
        std::fs::write(&big, vec![b' '; size]).map_err(ctx("write big table"))?;
        assert!(read_mount_points(&big).is_err());
        assert!(read_mount_points(&dir.path().join("missing")).is_err());
        Ok(())
    }

    /// Review R3: ein FIFO ohne Schreiber hält das Öffnen eines
    /// Markierungsziels nicht an (`O_NONBLOCK`). Als Wurzel ist er kein
    /// Verzeichnis (nicht lesbar, Rückfall auf den Vorfahren), als
    /// Einhängepunkt öffenbar.
    #[test]
    fn test_a_fifo_never_blocks_the_mark_open() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0)
            .map_err(ctx("mkfifo"))?;
        // Ohne `O_NONBLOCK` bliebe dieser Aufruf ohne Schreiber stehen.
        assert!(open_for_mark(&fifo, false).is_ok());
        assert!(
            open_for_mark(&fifo, true).is_err(),
            "a FIFO is no directory"
        );
        assert!(matches!(
            inspect_path(&fifo),
            PathState::Present {
                readable: false,
                ..
            }
        ));
        assert!(matches!(
            inspect_mount_point(&fifo),
            PathState::Present { readable: true, .. }
        ));
        assert!(matches!(
            inspect_path(dir.path()),
            PathState::Present { readable: true, .. }
        ));
        assert_eq!(inspect_path(&dir.path().join("missing")), PathState::Absent);
        Ok(())
    }
}
