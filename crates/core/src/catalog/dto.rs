//! JSON shape of `catalog/engines.json` and the conversion into domain types.
//!
//! The document is deliberately flat: one list of versions and one list of
//! artifacts. Grouping per engine and major line happens in
//! [`crate::catalog::view`], so a reader never has to walk a nested tree, and
//! the builder only has to sort two arrays.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::DblError;
use crate::error::Result;
use crate::model::{
    ArchiveFormat, Artifact, CatalogSnapshot, CatalogStatus, EngineKey, EngineVersion,
};
use crate::platform::{Arch, Os};

/// Schema version this build understands.
///
/// A payload advertising anything else is rejected: a higher version may carry
/// semantics we do not know, a lower one is no longer produced (F-CAT-01 AC4).
///
/// Bumped to 3 alongside the move to `catalog/engines-v3.json`: released
/// v0.1.3/v0.1.4 clients read `catalog/engines-v2.json` (`schema_version: 2`)
/// and reject unknown engine keys (`redis`) and unknown archive formats (`deb`),
/// so Redis is published exclusively in v3 while v1 and v2 stay frozen.
pub const CATALOG_SCHEMA_VERSION: u32 = 3;

/// One released engine version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogVersion {
    /// Engine identifier, for example `postgresql`.
    pub engine: String,
    /// Version tag, for example `18.7.0`.
    pub version: String,
    /// Major line, for example `18`.
    ///
    /// Kept as the first tag component: v0.1.x readers derive the same value and
    /// cross-check it, so changing it would make them reject the catalog.
    pub major_line: String,
    /// Upstream release date, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    /// Whether upstream no longer supports this version.
    #[serde(default)]
    pub eol: bool,
    /// Release line the picker groups by, for example `18` or `8.4`.
    ///
    /// Additive: an older reader without this field ignores it (no
    /// `deny_unknown_fields`), and a missing value falls back to
    /// [`version_line`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// Advertised support status: `lts`, `innovation` or `rolling`.
    ///
    /// Additive and optional, as `line` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Upstream license expression (e.g. `RSALv2 / SSPLv1` for Redis 7.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
}

/// One downloadable build for one `(os, arch)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogArtifact {
    /// Stable identifier, unique inside the document.
    pub id: String,
    /// Engine identifier.
    pub engine: String,
    /// Version tag this build belongs to.
    pub version: String,
    /// Target OS.
    pub os: String,
    /// Target architecture.
    pub arch: String,
    /// HTTPS download URL.
    pub url: String,
    /// Lowercase hex SHA-256 of the archive.
    pub sha256: String,
    /// Archive size in bytes.
    pub size_bytes: u64,
    /// Archive format, for example `tar.gz`.
    pub format: String,
    /// Top-level directory to strip while extracting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<String>,
    /// glibc floor the build was linked against, for example `2.38`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_glibc: Option<String>,
    /// Upstream build variant, for example Valkey's `jammy`/`noble`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The whole catalog document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDocument {
    /// Payload schema version.
    pub schema_version: u32,
    /// When the builder produced the file, RFC 3339 UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<String>,
    /// Where the runtime refreshes this document from.
    pub source_url: String,
    /// Every released version, grouped per engine and sorted newest first.
    pub versions: Vec<CatalogVersion>,
    /// Every downloadable build, sorted by engine, version, OS and arch.
    pub artifacts: Vec<CatalogArtifact>,
}

/// Number of forward-compatible entries skipped while reading a schema-3 catalog.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CatalogSkipCounts {
    skipped_versions: usize,
    skipped_artifacts: usize,
}

impl CatalogSkipCounts {
    /// Constructs a skip count record.
    pub fn new(skipped_versions: usize, skipped_artifacts: usize) -> Self {
        Self {
            skipped_versions,
            skipped_artifacts,
        }
    }

    /// Number of version entries skipped due to an unknown engine key.
    pub fn skipped_versions(&self) -> usize {
        self.skipped_versions
    }

    /// Number of artifact entries skipped due to an unknown engine, format, or skipped version.
    pub fn skipped_artifacts(&self) -> usize {
        self.skipped_artifacts
    }

    /// Total number of skipped entries.
    pub fn total(&self) -> usize {
        self.skipped_versions + self.skipped_artifacts
    }
}

impl CatalogDocument {
    /// Converts the document into a validated [`CatalogSnapshot`] strictly.
    ///
    /// Unknown engine keys and archive formats are rejected. Use this in
    /// authoring and CI validation; runtime readers should use
    /// [`Self::into_snapshot_tolerant`].
    pub fn into_snapshot(
        &self,
        fetched_at: SystemTime,
        status: CatalogStatus,
    ) -> Result<CatalogSnapshot> {
        self.convert_snapshot(fetched_at, status, false)
            .map(|(snapshot, _)| snapshot)
    }

    /// Converts the document into a validated [`CatalogSnapshot`], skipping
    /// entries whose engine key or archive format this build does not know
    /// (and artifacts belonging to a skipped version).
    ///
    /// Malformed entries for known engines still return an error.
    pub fn into_snapshot_tolerant(
        &self,
        fetched_at: SystemTime,
        status: CatalogStatus,
    ) -> Result<(CatalogSnapshot, CatalogSkipCounts)> {
        let (snapshot, counts) = self.convert_snapshot(fetched_at, status, true)?;
        if counts.total() > 0 {
            tracing::warn!(
                skipped_versions = counts.skipped_versions(),
                skipped_artifacts = counts.skipped_artifacts(),
                "skipped unknown catalog entries while loading schema 3 catalog"
            );
        }
        Ok((snapshot, counts))
    }

    fn convert_snapshot(
        &self,
        fetched_at: SystemTime,
        status: CatalogStatus,
        tolerant: bool,
    ) -> Result<(CatalogSnapshot, CatalogSkipCounts)> {
        crate::catalog::validate::check_schema_version(self.schema_version)?;
        crate::catalog::validate::check_source_url(&self.source_url)?;

        let mut versions = Vec::with_capacity(self.versions.len());
        let mut skipped_version_keys: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut skipped_versions = 0usize;

        for entry in &self.versions {
            let engine = match parse_engine(&entry.engine) {
                Ok(engine) => engine,
                Err(_) if tolerant => {
                    skipped_versions += 1;
                    skipped_version_keys.insert((entry.engine.as_str(), entry.version.as_str()));
                    continue;
                }
                Err(err) => return Err(err),
            };
            versions.push(domain_version(entry, engine)?);
        }

        let mut artifacts = Vec::with_capacity(self.artifacts.len());
        let mut skipped_artifacts = 0usize;

        for entry in &self.artifacts {
            if tolerant
                && (entry.engine.parse::<EngineKey>().is_err()
                    || skipped_version_keys
                        .contains(&(entry.engine.as_str(), entry.version.as_str()))
                    || entry.format.parse::<ArchiveFormat>().is_err())
            {
                skipped_artifacts += 1;
                continue;
            }
            artifacts.push(domain_artifact(entry)?);
        }

        let snapshot = CatalogSnapshot::new(
            self.id(),
            fetched_at,
            self.source_url.clone(),
            self.schema_version,
            versions,
            artifacts,
            status,
        );
        Ok((
            snapshot,
            CatalogSkipCounts::new(skipped_versions, skipped_artifacts),
        ))
    }

    /// Stable snapshot identifier derived from the document contents.
    pub fn id(&self) -> String {
        match &self.generated_at {
            Some(stamp) => format!("catalog-{stamp}"),
            None => "catalog".to_owned(),
        }
    }
}

fn domain_version(entry: &CatalogVersion, engine: EngineKey) -> Result<EngineVersion> {
    let status = match &entry.status {
        Some(value) => Some(value.parse::<crate::model::VersionStatus>()?),
        None => None,
    };
    let version = EngineVersion::new(
        engine,
        entry.version.clone(),
        entry.release_date.clone(),
        entry.eol,
    )?
    .with_status(status)
    .with_license(entry.license.clone());
    if version.major_line() != entry.major_line {
        return Err(invalid(
            "major_line",
            format!(
                "{} {} declares major line {} but derives {}",
                entry.engine,
                entry.version,
                entry.major_line,
                version.major_line()
            ),
        ));
    }
    if entry
        .line
        .as_deref()
        .is_some_and(|line| line != version.line())
    {
        return Err(invalid(
            "line",
            format!(
                "{} {} declares line {:?} but belongs to {}",
                entry.engine,
                entry.version,
                entry.line.as_deref().unwrap_or_default(),
                version.line()
            ),
        ));
    }
    Ok(version)
}

fn domain_artifact(entry: &CatalogArtifact) -> Result<Artifact> {
    let engine = parse_engine(&entry.engine)?;
    let os = entry.os.parse::<Os>()?;
    let arch = entry.arch.parse::<Arch>()?;
    let format = entry.format.parse::<ArchiveFormat>()?;
    let mut artifact = Artifact::new(
        entry.id.clone(),
        engine,
        entry.version.clone(),
        os,
        arch,
        entry.url.clone(),
        entry.sha256.clone(),
        entry.size_bytes,
        format,
    )?;
    if let Some(prefix) = &entry.strip_prefix {
        artifact = artifact.with_strip_prefix(prefix.clone());
    }
    if let Some(glibc) = &entry.min_glibc {
        artifact = artifact.with_min_glibc(glibc.clone());
    }
    if let Some(variant) = &entry.variant {
        artifact = artifact.with_variant(variant.clone());
    }
    Ok(artifact)
}

fn parse_engine(value: &str) -> Result<EngineKey> {
    value.parse::<EngineKey>().map_err(|_| {
        invalid(
            "engine",
            format!(
                "unknown engine {value:?}, expected one of postgresql, mysql, mariadb, valkey, redis, rustfs, mongodb"
            ),
        )
    })
}

pub(crate) fn invalid(field: &'static str, reason: impl Into<String>) -> DblError {
    DblError::InvalidInput {
        field,
        reason: reason.into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sha() -> String {
        "0123456789abcdef".repeat(4)
    }

    pub(crate) fn sample_document() -> CatalogDocument {
        CatalogDocument {
            schema_version: CATALOG_SCHEMA_VERSION,
            generated_at: Some("2026-11-20T00:00:00Z".to_owned()),
            source_url: "https://example.test/catalog/engines.json".to_owned(),
            versions: vec![CatalogVersion {
                engine: "postgresql".to_owned(),
                version: "18.7.0".to_owned(),
                major_line: "18".to_owned(),
                release_date: Some("2026-11-12".to_owned()),
                eol: false,
                line: Some("18".to_owned()),
                status: None,
                license: None,
            }],
            artifacts: vec![CatalogArtifact {
                id: "postgresql-18.7.0-linux-x86_64".to_owned(),
                engine: "postgresql".to_owned(),
                version: "18.7.0".to_owned(),
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                url: "https://example.test/postgresql-18.7.0.tar.gz".to_owned(),
                sha256: sha(),
                size_bytes: 42,
                format: "tar.gz".to_owned(),
                strip_prefix: Some("postgresql-18.7.0/".to_owned()),
                min_glibc: None,
                variant: None,
            }],
        }
    }

    #[test]
    fn document_round_trips_through_json() {
        let document = sample_document();
        let text = serde_json::to_string(&document).expect("serialize");
        let parsed: CatalogDocument = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(parsed, document);
    }

    /// The v0.1.x shape of one version: no `line`, no `status`.
    #[derive(serde::Deserialize)]
    struct V01Version {
        version: String,
        major_line: String,
        #[serde(default)]
        eol: bool,
    }

    #[derive(serde::Deserialize)]
    struct V01Document {
        schema_version: u32,
        versions: Vec<V01Version>,
    }

    #[test]
    fn a_v01_reader_ignores_the_new_fields() {
        // What a released v0.1.x client does: deserialize with its own structs,
        // which have no `line`/`status` and no `deny_unknown_fields`. The new
        // catalog must still parse and keep `major_line` matching its derive.
        let mut document = sample_document();
        document.versions.push(CatalogVersion {
            engine: "postgresql".to_owned(),
            version: "19.0.0".to_owned(),
            major_line: "19".to_owned(),
            release_date: None,
            eol: false,
            line: Some("19".to_owned()),
            status: Some("innovation".to_owned()),
            license: None,
        });
        let text = serde_json::to_string(&document).expect("serialize");

        let parsed: V01Document = serde_json::from_str(&text).expect("v0.1.x reader parses it");
        assert_eq!(parsed.schema_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(parsed.versions.len(), 2);
        let new = parsed
            .versions
            .iter()
            .find(|v| v.version == "19.0.0")
            .expect("new version present");
        assert_eq!(new.major_line, "19");
        assert!(!new.eol);
    }

    #[test]
    fn line_and_status_are_validated_when_present() {
        let mut document = sample_document();
        document.versions[0].line = Some("19".to_owned());
        let err = document
            .into_snapshot(std::time::SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
            .expect_err("wrong line");
        assert!(err.to_string().contains("line"));

        let mut document = sample_document();
        document.versions[0].status = Some("beta".to_owned());
        assert!(
            document
                .into_snapshot(std::time::SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
                .is_err()
        );
    }

    #[test]
    fn missing_line_and_status_are_accepted() {
        // Bundled/cached catalogs written before these fields existed.
        let mut document = sample_document();
        document.versions[0].line = None;
        document.versions[0].status = None;
        let snapshot = document
            .into_snapshot(std::time::SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
            .expect("valid");
        assert_eq!(snapshot.versions()[0].line(), "18");
        assert_eq!(snapshot.versions()[0].status(), None);
    }

    #[test]
    fn conversion_builds_domain_types() {
        let snapshot = sample_document()
            .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
            .expect("valid document");
        assert_eq!(snapshot.schema_version(), CATALOG_SCHEMA_VERSION);
        assert_eq!(snapshot.versions().len(), 1);
        assert_eq!(snapshot.artifacts().len(), 1);
        assert_eq!(snapshot.artifacts()[0].variant(), None);
        assert_eq!(
            snapshot.artifacts()[0].strip_prefix(),
            Some("postgresql-18.7.0/")
        );
        assert_eq!(snapshot.id(), "catalog-2026-11-20T00:00:00Z");
    }

    #[test]
    fn conversion_rejects_bad_fields() {
        let mut document = sample_document();
        document.artifacts[0].sha256 = "nope".to_owned();
        assert!(
            document
                .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
                .is_err()
        );

        let mut document = sample_document();
        document.artifacts[0].url = "http://example.test/a.tar.gz".to_owned();
        assert!(
            document
                .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
                .is_err()
        );

        let mut document = sample_document();
        document.versions[0].major_line = "19".to_owned();
        assert!(
            document
                .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
                .is_err()
        );

        let mut document = sample_document();
        document.artifacts[0].engine = "sqlite".to_owned();
        assert!(
            document
                .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Fresh)
                .is_err()
        );
    }
}
