//! Host-filtered read model built from a snapshot.
//!
//! The catalog is engine-agnostic data; the UI needs a list it can render
//! without re-implementing filtering (CONTRACT, `CatalogView`). This module is
//! the single place that decides what "installable on this host" means.
//!
//! Rules, straight from the PRD:
//!
//! - Only versions that have an artifact for the host `(os, arch)` are listed
//!   as installable (F-CAT-02 AC1).
//! - An engine with no artifact at all for this host is still listed, marked
//!   unavailable with a textual reason, never hidden and never an error
//!   (F-CAT-02 AC2, D-24).
//! - Versions are ordered newest first, and major lines are grouped so the
//!   picker can render `18.x` and `17.x` sections.

use std::collections::BTreeSet;

use semver::Version;

use crate::catalog::select::select_artifact;
use crate::model::{Artifact, CatalogSnapshot, CatalogStatus, EngineKey};
use crate::platform::{Arch, Os};
use crate::service::{CatalogView, EngineEntry, VersionEntry};
use crate::strings;

/// How many older patches of one release line the "all versions" list keeps.
///
/// Only used when the picker's "latest only" toggle is off; the newest patch of
/// a line is always shown. A single constant so the ceiling is one edit.
pub const MAX_PATCHES_PER_LINE: usize = 3;

/// Which versions the picker lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VersionFilter {
    /// One row per release line: its newest patch.
    #[default]
    LatestOnly,
    /// Up to [`MAX_PATCHES_PER_LINE`] newest patches per release line.
    All,
}

/// Reason shown for an engine that has no build on this host.
///
/// The wording is the PRD's ("not available on this platform", F-CAT-02 AC2).
/// It lives here rather than in `strings` only because that module belongs to
/// another worker this wave; see the W1-B report.
pub const UNAVAILABLE_ON_PLATFORM: &str = "Not available on this platform";

/// Reason shown when a CPU lacks the instruction set MongoDB's x86_64 build
/// requires (AVX). The engine is otherwise available here; only this host cannot
/// run it, so the card is greyed with this sentence, like Redis on Windows.
///
/// Kept short on purpose: the create dialog's engine card is narrow, and at the
/// 900 px layout the text has to stay within two lines.
pub const UNAVAILABLE_NO_AVX: &str = "Needs a CPU with AVX support";

/// Host CPU capabilities the catalog view needs but the pure builder does not.
///
/// Passed in so tests inject either value; production fills it from the real
/// [`crate::engine::cpu_supports_mongodb`] probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapabilities {
    /// Whether this x86_64 CPU has AVX (always true off x86_64).
    pub x86_avx: bool,
}

impl HostCapabilities {
    /// The capabilities of the running host.
    pub fn detect() -> Self {
        Self {
            x86_avx: crate::engine::cpu_supports_mongodb(),
        }
    }

    /// Capabilities for a host that can run everything this build knows about.
    pub const fn full() -> Self {
        Self { x86_avx: true }
    }
}

/// Greys the MongoDB card (with a reason) when this host cannot run it.
///
/// The catalog builder is pure and platform-agnostic; AVX is a property of the
/// running CPU, not of the artifact, so it is applied here, after the snapshot
/// view is built, rather than baked into the committed catalog.
pub fn apply_host_capabilities(mut view: CatalogView, host: HostCapabilities) -> CatalogView {
    if !host.x86_avx {
        for entry in &mut view.engines {
            if entry.engine == EngineKey::Mongodb {
                entry.available = false;
                entry.unavailable_reason = Some(UNAVAILABLE_NO_AVX.to_owned());
            }
        }
    }
    view
}

/// Versions already installed locally, as `(engine, version)` pairs.
///
/// Install state lives in the store, which the catalog does not depend on, so
/// the caller passes it in and the catalog only marks rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstalledVersions {
    pairs: BTreeSet<(EngineKey, String)>,
}

impl InstalledVersions {
    /// No installed runtimes.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds the set from `(engine, version)` pairs.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (EngineKey, String)>) -> Self {
        Self {
            pairs: pairs.into_iter().collect(),
        }
    }

    /// Marks one installed runtime.
    pub fn with(mut self, engine: EngineKey, version: impl Into<String>) -> Self {
        self.pairs.insert((engine, version.into()));
        self
    }

    /// Whether this exact runtime is installed.
    pub fn contains(&self, engine: EngineKey, version: &str) -> bool {
        self.pairs
            .iter()
            .any(|(key, tag)| *key == engine && tag == version)
    }
}

/// Builds the platform-filtered view the GUI and CLI render.
pub fn build_catalog_view(
    snapshot: &CatalogSnapshot,
    os: Os,
    arch: Arch,
    installed: &InstalledVersions,
    host_glibc: Option<(u32, u32)>,
) -> CatalogView {
    let status = snapshot.status();
    let available: Vec<&Artifact> = snapshot.artifacts_for(os, arch);

    let engines = EngineKey::ALL
        .iter()
        .map(|engine| engine_entry(snapshot, *engine, &available, installed, host_glibc))
        .collect();

    CatalogView {
        status,
        banner: banner_for(status),
        engines,
    }
}

/// Banner text for a freshness state, if any.
pub fn banner_for(status: CatalogStatus) -> Option<String> {
    match status {
        CatalogStatus::Fresh => None,
        CatalogStatus::Stale => Some(strings::CATALOG_STALE.to_owned()),
        CatalogStatus::Offline => Some(strings::CATALOG_OFFLINE.to_owned()),
    }
}

fn engine_entry(
    snapshot: &CatalogSnapshot,
    engine: EngineKey,
    available: &[&Artifact],
    installed: &InstalledVersions,
    host_glibc: Option<(u32, u32)>,
) -> EngineEntry {
    let mut versions = Vec::new();
    let mut versioned = snapshot
        .versions()
        .iter()
        .filter(|entry| entry.engine() == engine)
        .collect::<Vec<_>>();

    // Newest first. Semver is the tie breaker inside a major line; a tag that
    // is not semver sorts last instead of failing the whole view.
    versioned.sort_by(
        |left, right| match (parse(left.version()), parse(right.version())) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => right.version().cmp(left.version()),
        },
    );

    for entry in versioned {
        let Some(artifact) = select_artifact(available, engine, entry.version(), host_glibc) else {
            continue;
        };
        versions.push(VersionEntry {
            version: entry.version().to_owned(),
            line: entry.line().to_owned(),
            eol: entry.is_eol(),
            status: entry.status(),
            installed: installed.contains(engine, entry.version()),
            size_bytes: artifact.size_bytes(),
        });
    }

    let available_here = !versions.is_empty();
    EngineEntry {
        engine,
        available: available_here,
        unavailable_reason: (!available_here).then(|| UNAVAILABLE_ON_PLATFORM.to_owned()),
        versions,
    }
}

/// One major line of one engine, newest version first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MajorLineGroup {
    /// Major line, for example `18`.
    pub major_line: String,
    /// Versions in that line, newest first.
    pub versions: Vec<VersionEntry>,
}

/// Groups an engine's versions by major line, keeping newest-first order.
pub fn major_line_groups(entry: &EngineEntry) -> Vec<MajorLineGroup> {
    let mut groups: Vec<MajorLineGroup> = Vec::new();
    for version in &entry.versions {
        let major = version
            .version
            .split('.')
            .next()
            .unwrap_or(&version.version)
            .to_owned();
        match groups.last_mut() {
            Some(group) if group.major_line == major => group.versions.push(version.clone()),
            _ => groups.push(MajorLineGroup {
                major_line: major,
                versions: vec![version.clone()],
            }),
        }
    }
    groups
}

/// Applies the picker's "latest only" choice to one engine's version list.
///
/// Rules, from the owner's sketch of Laravel Herd's dialog:
///
/// - Latest only (`LatestOnly`): one row per release line, its newest patch.
///   EOL lines stay visible; they are the newest of their line and carry the
///   EOL badge, so hiding them would hide a line the user may still need.
/// - All (`All`): up to [`MAX_PATCHES_PER_LINE`] newest patches per line, so a
///   line with twenty patches does not fill the dialog.
/// - An already installed version is always kept, whatever the filter, so an
///   instance created earlier can always be picked again.
///
/// EOL rows are never dropped by the per-line cap: the newest patch of an EOL
/// line is its only offered row, and older patches of it are not shown.
pub fn filter_versions(versions: &[VersionEntry], filter: VersionFilter) -> Vec<VersionEntry> {
    let keep = match filter {
        VersionFilter::LatestOnly => 1,
        VersionFilter::All => MAX_PATCHES_PER_LINE,
    };
    let mut seen_per_line = std::collections::BTreeMap::<&str, usize>::new();
    let mut out = Vec::with_capacity(versions.len());
    for version in versions {
        let count = seen_per_line.entry(version.line.as_str()).or_default();
        let within_cap = *count < keep;
        if within_cap {
            *count += 1;
        }
        if within_cap || version.installed {
            out.push(version.clone());
        }
    }
    out
}

fn parse(tag: &str) -> Option<Version> {
    Version::parse(tag).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_no_avx_reason_fits_a_narrow_card_and_names_the_requirement() {
        // About 22 characters fit on one line of the 218 px engine card; two
        // lines is the budget at the 900 px layout.
        const TWO_LINES: usize = 44;
        assert!(
            UNAVAILABLE_NO_AVX.len() <= TWO_LINES,
            "{UNAVAILABLE_NO_AVX}"
        );
        assert!(UNAVAILABLE_NO_AVX.contains("AVX"));
        assert!(UNAVAILABLE_NO_AVX.contains("CPU"));
    }

    use super::*;
    use crate::model::{ArchiveFormat, CatalogSnapshot};
    use std::time::SystemTime;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn pg_version(tag: &str, eol: bool) -> crate::model::EngineVersion {
        crate::model::EngineVersion::new(EngineKey::Postgresql, tag, None, eol).expect("version")
    }

    fn artifact(engine: EngineKey, tag: &str, os: Os, arch: Arch, size: u64) -> Artifact {
        Artifact::new(
            format!("{}-{tag}-{os}-{arch}", engine.as_str()),
            engine,
            tag,
            os,
            arch,
            format!("https://example.test/{engine}-{tag}.tar.gz"),
            SHA,
            size,
            ArchiveFormat::TarGz,
        )
        .expect("artifact")
    }

    fn snapshot(status: CatalogStatus) -> CatalogSnapshot {
        CatalogSnapshot::new(
            "s1",
            SystemTime::UNIX_EPOCH,
            "https://example.test/catalog.json",
            1,
            vec![
                pg_version("18.7.0", false),
                pg_version("17.12.0", true),
                crate::model::EngineVersion::new(EngineKey::Valkey, "9.2.0", None, false)
                    .expect("version"),
            ],
            vec![
                artifact(
                    EngineKey::Postgresql,
                    "18.7.0",
                    Os::Linux,
                    Arch::X86_64,
                    100,
                ),
                artifact(
                    EngineKey::Postgresql,
                    "17.12.0",
                    Os::Linux,
                    Arch::X86_64,
                    90,
                ),
                artifact(EngineKey::Valkey, "9.2.0", Os::Linux, Arch::Aarch64, 70),
            ],
            status,
        )
    }

    #[test]
    fn lists_only_versions_installable_here() {
        let view = build_catalog_view(
            &snapshot(CatalogStatus::Fresh),
            Os::Linux,
            Arch::X86_64,
            &InstalledVersions::empty(),
            None,
        );
        let postgres = &view.engines[0];
        assert_eq!(postgres.engine, EngineKey::Postgresql);
        assert!(postgres.available);
        assert_eq!(postgres.versions.len(), 2);
        assert_eq!(postgres.versions[0].version, "18.7.0");
        assert_eq!(postgres.versions[1].version, "17.12.0");
        assert!(postgres.versions[1].eol);
        assert_eq!(postgres.versions[0].size_bytes, 100);
        assert!(postgres.unavailable_reason.is_none());
    }

    #[test]
    fn missing_engine_is_visible_and_disabled() {
        let view = build_catalog_view(
            &snapshot(CatalogStatus::Fresh),
            Os::Windows,
            Arch::X86_64,
            &InstalledVersions::empty(),
            None,
        );
        assert_eq!(view.engines.len(), EngineKey::ALL.len());
        for entry in &view.engines {
            assert!(!entry.available, "{} should be unavailable", entry.engine);
            assert_eq!(
                entry.unavailable_reason.as_deref(),
                Some(UNAVAILABLE_ON_PLATFORM)
            );
            assert!(entry.versions.is_empty());
        }
    }

    #[test]
    fn one_engine_can_be_available_while_another_is_not() {
        let view = build_catalog_view(
            &snapshot(CatalogStatus::Fresh),
            Os::Linux,
            Arch::Aarch64,
            &InstalledVersions::empty(),
            None,
        );
        let postgres = &view.engines[0];
        let valkey = &view.engines[3];
        assert!(!postgres.available);
        assert!(valkey.available);
        assert_eq!(valkey.versions[0].size_bytes, 70);
    }

    #[test]
    fn installed_versions_are_marked() {
        let installed = InstalledVersions::empty().with(EngineKey::Postgresql, "17.12.0");
        let view = build_catalog_view(
            &snapshot(CatalogStatus::Fresh),
            Os::Linux,
            Arch::X86_64,
            &installed,
            None,
        );
        let versions = &view.engines[0].versions;
        assert!(!versions[0].installed);
        assert!(versions[1].installed);
        assert!(installed.contains(EngineKey::Postgresql, "17.12.0"));
        assert!(!installed.contains(EngineKey::Postgresql, "18.7.0"));
    }

    #[test]
    fn banner_tracks_freshness() {
        for (status, expected) in [
            (CatalogStatus::Fresh, None),
            (CatalogStatus::Stale, Some(strings::CATALOG_STALE)),
            (CatalogStatus::Offline, Some(strings::CATALOG_OFFLINE)),
        ] {
            let view = build_catalog_view(
                &snapshot(status),
                Os::Linux,
                Arch::X86_64,
                &InstalledVersions::empty(),
                None,
            );
            assert_eq!(view.status, status);
            assert_eq!(view.banner.as_deref(), expected);
        }
    }

    #[test]
    fn major_lines_group_newest_first() {
        let view = build_catalog_view(
            &snapshot(CatalogStatus::Fresh),
            Os::Linux,
            Arch::X86_64,
            &InstalledVersions::empty(),
            None,
        );
        let groups = major_line_groups(&view.engines[0]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].major_line, "18");
        assert_eq!(groups[1].major_line, "17");
        assert_eq!(groups[0].versions[0].version, "18.7.0");
    }

    fn entry(version: &str, line: &str, installed: bool, eol: bool) -> VersionEntry {
        VersionEntry {
            version: version.to_owned(),
            line: line.to_owned(),
            eol,
            status: None,
            installed,
            size_bytes: 1,
        }
    }

    fn tags(versions: &[VersionEntry]) -> Vec<&str> {
        versions.iter().map(|v| v.version.as_str()).collect()
    }

    #[test]
    fn latest_only_keeps_one_patch_per_line_and_keeps_eol_lines() {
        let versions = vec![
            entry("19.0.0", "19", false, false),
            entry("18.7.0", "18", false, false),
            entry("18.6.0", "18", false, false),
            entry("17.12.0", "17", false, false),
            entry("14.25.0", "14", false, true),
        ];
        let filtered = filter_versions(&versions, VersionFilter::LatestOnly);
        assert_eq!(tags(&filtered), ["19.0.0", "18.7.0", "17.12.0", "14.25.0"]);
        // EOL stays visible whatever the checkbox says.
        assert!(filtered.iter().any(|v| v.version == "14.25.0" && v.eol));
    }

    #[test]
    fn all_keeps_at_most_three_patches_per_line() {
        let versions = vec![
            entry("8.4.13", "8.4", false, false),
            entry("8.4.12", "8.4", false, false),
            entry("8.4.11", "8.4", false, false),
            entry("8.4.10", "8.4", false, false),
            entry("8.0.46", "8.0", false, true),
        ];
        let filtered = filter_versions(&versions, VersionFilter::All);
        assert_eq!(tags(&filtered), ["8.4.13", "8.4.12", "8.4.11", "8.0.46"]);
        assert_eq!(MAX_PATCHES_PER_LINE, 3);
    }

    #[test]
    fn installed_versions_stay_visible_under_either_filter() {
        let versions = vec![
            entry("8.4.13", "8.4", false, false),
            entry("8.4.12", "8.4", false, false),
            entry("8.4.11", "8.4", false, false),
            entry("8.4.9", "8.4", true, false),
        ];
        for filter in [VersionFilter::LatestOnly, VersionFilter::All] {
            let filtered = filter_versions(&versions, filter);
            assert!(
                filtered.iter().any(|v| v.version == "8.4.9" && v.installed),
                "installed 8.4.9 dropped by {filter:?}"
            );
        }
        // Outside the cap but installed: still there, in place, newest first.
        let filtered = filter_versions(&versions, VersionFilter::All);
        assert_eq!(tags(&filtered), ["8.4.13", "8.4.12", "8.4.11", "8.4.9"]);
    }

    #[test]
    fn glibc_choice_controls_the_reported_size() {
        let valkey = |variant: &str, floor: &str, size: u64| {
            artifact(EngineKey::Valkey, "9.2.0", Os::Linux, Arch::X86_64, size)
                .with_variant(variant)
                .with_min_glibc(floor)
        };
        let snapshot = CatalogSnapshot::new(
            "s2",
            SystemTime::UNIX_EPOCH,
            "https://example.test/catalog.json",
            1,
            vec![
                crate::model::EngineVersion::new(EngineKey::Valkey, "9.2.0", None, false)
                    .expect("version"),
            ],
            vec![valkey("noble", "2.38", 456), valkey("jammy", "2.34", 467)],
            CatalogStatus::Fresh,
        );
        let modern = build_catalog_view(
            &snapshot,
            Os::Linux,
            Arch::X86_64,
            &InstalledVersions::empty(),
            Some((2, 39)),
        );
        let old = build_catalog_view(
            &snapshot,
            Os::Linux,
            Arch::X86_64,
            &InstalledVersions::empty(),
            Some((2, 34)),
        );
        assert_eq!(modern.engines[3].versions[0].size_bytes, 456);
        assert_eq!(old.engines[3].versions[0].size_bytes, 467);
    }
}
