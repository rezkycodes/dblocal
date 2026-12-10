//! MongoDB Community Server builds from `downloads.mongodb.org/full.json`.
//!
//! `full.json` lists every release with its `downloads[]` entries, each naming
//! `target`, `arch`, `edition`, and an `archive.url` + `archive.sha256`. Localith
//! offers only the **latest patch of the three LTS lines** (9.0, 8.0, 7.0),
//! newest first, on the lowest-glibc `ubuntu2204` Linux build plus the Windows
//! `base` zip. macOS is deferred, so no `macos` artifacts are emitted.
//!
//! Upstream publishes a SHA-256 but no size, so the builder downloads each
//! archive once to record its size and to cross-check that the bytes really hash
//! to the published SHA-256 (the same "trust but verify" the other sources use).
//!
//! `full.json` is **not uniform**: release candidates, enterprise-only targets
//! and pre-3.x bundles routinely omit `archive.sha256` (and live data can drop
//! any other field the same way). Deserialization therefore treats every field
//! as optional, and strictness is enforced only on the handful of entries
//! Localith ships: [`resolve_builds`] requires an HTTPS `archive.url` and a
//! well-formed `archive.sha256` for those, and fails the build loudly otherwise.
//! A missing hash is never papered over.
//!
//! SSPL is the upstream licence; Localith never redistributes the archive (it is
//! downloaded from mongodb.com on the user's request), but the version row
//! records the licence for the dialog note.

use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

use super::helpers::{is_sha256_hex, require_https};
use super::{
    Arch, ArchiveFormat, CatalogArtifact, CatalogDocument, CatalogVersion, Os, Source, SourceError,
};

/// The `full.json` release index.
pub const MONGODB_FULL_JSON: &str = "https://downloads.mongodb.org/full.json";

/// Licence expression shown for MongoDB Community Server.
pub const MONGODB_LICENSE: &str = "SSPL-1.0";

/// The LTS lines Localith offers, newest first.
pub const MONGODB_LINES: &[(u64, u64)] = &[(9, 0), (8, 0), (7, 0)];

/// Reads a JSON `null` as `T::default()`; with `#[serde(default)]` an absent key
/// does too. Used for every field of entries Localith may not ship, so a stray
/// `null` upstream cannot fail the whole document.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One `versions[]` entry in `full.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct MongodbRelease {
    /// Version tag, for example `8.0.38`. Empty when upstream omits it, which
    /// never parses as a version, so such an entry is simply never selected.
    #[serde(default, deserialize_with = "null_as_default")]
    pub version: String,
    /// Whether MongoDB marks this as a production (stable) release.
    #[serde(default, deserialize_with = "null_as_default")]
    pub production_release: bool,
    /// Every build attached to this release.
    #[serde(default, deserialize_with = "null_as_default")]
    pub downloads: Vec<MongodbDownload>,
}

/// One `downloads[]` entry: a build for one target, arch and edition.
///
/// Missing identity fields read as empty strings, which match none of the
/// builds Localith pins.
#[derive(Debug, Clone, Deserialize)]
pub struct MongodbDownload {
    /// Build target, for example `ubuntu2204` or `windows`.
    #[serde(default, deserialize_with = "null_as_default")]
    pub target: String,
    /// CPU architecture, for example `x86_64` or `aarch64`.
    #[serde(default, deserialize_with = "null_as_default")]
    pub arch: String,
    /// Edition: `base`, `targeted` or `enterprise`. Only `base`/`targeted` are used.
    #[serde(default, deserialize_with = "null_as_default")]
    pub edition: String,
    /// The archive and its upstream SHA-256, when upstream lists them.
    pub archive: Option<MongodbArchive>,
}

/// The archive descriptor inside a download entry.
///
/// Upstream omits `sha256` on many entries (release candidates, enterprise-only
/// targets, pre-3.x bundles), so both fields are optional here. Entries Localith
/// ships are checked strictly by [`validated_archive`], never by serde.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MongodbArchive {
    /// HTTPS archive URL.
    pub url: Option<String>,
    /// Upstream lowercase-hex SHA-256 of the archive.
    pub sha256: Option<String>,
}

/// The whole `full.json` document.
#[derive(Debug, Clone, Deserialize)]
pub struct MongodbFull {
    /// Every release.
    #[serde(default)]
    pub versions: Vec<MongodbRelease>,
}

/// A `(version, line)` pair chosen from `full.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedMongodbVersion {
    /// Version tag, for example `8.0.38`.
    pub version: String,
    /// Major line, for example `8.0`.
    pub line: String,
}

/// Splits `1.2.3` into `(1, 2, 3)`, ignoring any suffix after the patch.
fn parse_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // A patch like `8` or `12` (no suffix) is required; prerelease tags are not
    // offered anyway because `production_release` gates them.
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Selects the latest production patch of each offered LTS line, newest first.
///
/// Only `production_release` entries count, so rapid/development lines that
/// accidentally share a line prefix (e.g. 8.2, 8.3) never leak in: they are not
/// in [`MONGODB_LINES`]. A missing line is an error, not a silently smaller
/// catalog, so an upstream rename fails the build loudly.
pub fn select_lts_versions(full: &MongodbFull) -> Result<Vec<PickedMongodbVersion>, SourceError> {
    let mut picked = Vec::with_capacity(MONGODB_LINES.len());
    for &(want_major, want_minor) in MONGODB_LINES {
        let mut best: Option<(u64, u64, u64)> = None;
        for release in &full.versions {
            if !release.production_release {
                continue;
            }
            let Some((major, minor, patch)) = parse_triple(&release.version) else {
                continue;
            };
            if (major, minor) != (want_major, want_minor) {
                continue;
            }
            if best.is_none_or(|current| (major, minor, patch) > current) {
                best = Some((major, minor, patch));
            }
        }
        let Some((major, minor, patch)) = best else {
            return Err(SourceError::new(format!(
                "no production MongoDB release on the {want_major}.{want_minor} line in full.json"
            )));
        };
        picked.push(PickedMongodbVersion {
            version: format!("{major}.{minor}.{patch}"),
            line: format!("{major}.{minor}"),
        });
    }
    Ok(picked)
}

/// The Linux target Localith pins (lowest glibc; the archive is dynamically
/// linked against libcurl4 + libssl3).
const LINUX_TARGET: &str = "ubuntu2204";

/// Builds MongoDB catalog versions and artifacts from a parsed `full.json`.
///
/// For each offered line: the `ubuntu2204` `x86_64` and `aarch64` targeted
/// builds (Linux) and the Windows `x86_64` `base` zip. Every selected entry is
/// validated first ([`resolve_builds`]), so a missing or malformed hash fails
/// the build before the first (hundreds of MB) download. Each archive is then
/// downloaded once to record its size and confirm the published SHA-256, unless
/// an identical verified entry already exists in `existing`.
pub fn mongodb_from_full(
    full: &MongodbFull,
    source: &dyn Source,
    existing: Option<&CatalogDocument>,
) -> Result<(Vec<CatalogVersion>, Vec<CatalogArtifact>), SourceError> {
    let picked = select_lts_versions(full)?;
    let builds = resolve_builds(full, &picked)?;

    let versions = picked.iter().map(catalog_version).collect();
    let mut artifacts = Vec::with_capacity(builds.len());
    for build in builds {
        let size_bytes = verify_size(&build.url, &build.sha256, &build.version, source, existing)?;
        artifacts.push(catalog_artifact(build, size_bytes));
    }
    Ok((versions, artifacts))
}

/// A selected build whose `full.json` entry passed validation. Nothing has been
/// downloaded yet.
struct ResolvedBuild {
    version: String,
    spec: ArtifactSpec,
    /// HTTPS archive URL.
    url: String,
    /// Lowercase 64-hex SHA-256 published by upstream.
    sha256: String,
}

/// Finds and validates the archive of every build Localith offers for `picked`.
///
/// Only the pinned `(target, arch, edition)` entries of the picked releases are
/// inspected, so the many unrelated entries that lack a SHA-256 upstream are
/// never looked at. A pinned entry that is absent, or whose archive, URL or
/// SHA-256 is missing, empty or malformed, is an error: the catalog must never
/// carry an artifact whose hash upstream did not publish.
fn resolve_builds(
    full: &MongodbFull,
    picked: &[PickedMongodbVersion],
) -> Result<Vec<ResolvedBuild>, SourceError> {
    let mut builds = Vec::new();
    for choice in picked {
        let release = full
            .versions
            .iter()
            .find(|release| release.version == choice.version && release.production_release)
            .ok_or_else(|| {
                SourceError::new(format!(
                    "MongoDB {} vanished between select and build",
                    choice.version
                ))
            })?;
        for spec in artifact_specs(&choice.version) {
            let download = find_download(release, &spec).ok_or_else(|| {
                SourceError::new(format!(
                    "MongoDB {} has no {}/{}/{} build",
                    choice.version, spec.target, spec.arch, spec.edition
                ))
            })?;
            let (url, sha256) = validated_archive(&choice.version, &spec, download)?;
            builds.push(ResolvedBuild {
                version: choice.version.clone(),
                spec,
                url,
                sha256,
            });
        }
    }
    Ok(builds)
}

/// The `downloads[]` entry of `release` that matches `spec` exactly.
fn find_download<'a>(
    release: &'a MongodbRelease,
    spec: &ArtifactSpec,
) -> Option<&'a MongodbDownload> {
    release.downloads.iter().find(|entry| {
        entry.target == spec.target
            && entry.arch == spec.arch.as_str()
            && entry.edition == spec.edition
    })
}

/// Returns the HTTPS URL and lowercase SHA-256 of a pinned download, or a
/// descriptive error naming the exact entry and what is wrong with it.
fn validated_archive(
    version: &str,
    spec: &ArtifactSpec,
    download: &MongodbDownload,
) -> Result<(String, String), SourceError> {
    let label = format!(
        "MongoDB {version} {}/{}/{}",
        spec.target, spec.arch, spec.edition
    );
    let archive = download
        .archive
        .as_ref()
        .ok_or_else(|| SourceError::new(format!("{label} has no archive in full.json")))?;
    let url = require_field(archive.url.as_deref(), &label, "archive url")?;
    require_https(url).map_err(|err| SourceError::new(format!("{label}: {err}")))?;
    let published = require_field(archive.sha256.as_deref(), &label, "sha256")?;
    let sha256 = published.to_ascii_lowercase();
    if !is_sha256_hex(&sha256) {
        return Err(SourceError::new(format!(
            "{label} ({url}) has a malformed SHA-256: {published:?}"
        )));
    }
    Ok((url.to_owned(), sha256))
}

/// Distinguishes an absent field from an empty one in the error message.
fn require_field<'a>(
    value: Option<&'a str>,
    label: &str,
    field: &str,
) -> Result<&'a str, SourceError> {
    match value {
        None => Err(SourceError::new(format!(
            "{label} has no {field} in full.json; refusing to publish an unverified archive"
        ))),
        Some("") => Err(SourceError::new(format!(
            "{label} has an empty {field} in full.json; refusing to publish an unverified archive"
        ))),
        Some(value) => Ok(value),
    }
}

/// The catalog version row for a picked LTS release.
fn catalog_version(choice: &PickedMongodbVersion) -> CatalogVersion {
    CatalogVersion {
        engine: "mongodb".to_owned(),
        version: choice.version.clone(),
        major_line: choice
            .version
            .split('.')
            .next()
            .unwrap_or(&choice.version)
            .to_owned(),
        release_date: None,
        eol: false,
        line: Some(choice.line.clone()),
        status: Some("lts".to_owned()),
        license: Some(MONGODB_LICENSE.to_owned()),
    }
}

/// The catalog artifact row for a validated, size-verified build.
fn catalog_artifact(build: ResolvedBuild, size_bytes: u64) -> CatalogArtifact {
    let spec = &build.spec;
    CatalogArtifact {
        id: format!(
            "mongodb-{}-{}-{}",
            build.version,
            spec.os.as_str(),
            spec.arch
        ),
        engine: "mongodb".to_owned(),
        version: build.version.clone(),
        os: spec.os.as_str().to_owned(),
        arch: spec.arch.as_str().to_owned(),
        size_bytes,
        format: spec.format.as_str().to_owned(),
        strip_prefix: spec.strip_prefix(&build.version),
        min_glibc: None,
        variant: None,
        url: build.url,
        sha256: build.sha256,
    }
}

/// One artifact Localith emits for a version.
struct ArtifactSpec {
    os: Os,
    arch: Arch,
    target: &'static str,
    edition: &'static str,
    format: ArchiveFormat,
}

impl ArtifactSpec {
    /// The top-level directory the MongoDB archive unpacks, which extraction
    /// strips so the runtime root is `bin/`, `LICENSE`, and so on.
    fn strip_prefix(&self, version: &str) -> Option<String> {
        Some(match (self.os, self.arch) {
            (Os::Linux, Arch::X86_64) => {
                format!("mongodb-linux-x86_64-{LINUX_TARGET}-{version}")
            }
            (Os::Linux, Arch::Aarch64) => {
                format!("mongodb-linux-aarch64-{LINUX_TARGET}-{version}")
            }
            (Os::Windows, _) => format!("mongodb-win32-x86_64-windows-{version}"),
            (Os::Macos, _) => format!("mongodb-macos-{version}"),
            // `Os`/`Arch` are `#[non_exhaustive]`; a future variant keeps the
            // deterministic archive root Localith would expect.
            _ => format!("mongodb-{version}"),
        })
    }
}

/// The exact builds Localith offers for every line.
fn artifact_specs(_version: &str) -> Vec<ArtifactSpec> {
    vec![
        ArtifactSpec {
            os: Os::Linux,
            arch: Arch::X86_64,
            target: LINUX_TARGET,
            edition: "targeted",
            format: ArchiveFormat::TarGz,
        },
        ArtifactSpec {
            os: Os::Linux,
            arch: Arch::Aarch64,
            target: LINUX_TARGET,
            edition: "targeted",
            format: ArchiveFormat::TarGz,
        },
        ArtifactSpec {
            os: Os::Windows,
            arch: Arch::X86_64,
            target: "windows",
            edition: "base",
            format: ArchiveFormat::Zip,
        },
    ]
}

/// Returns the archive size, downloading once to verify unless reused.
fn verify_size(
    url: &str,
    expected_sha: &str,
    version: &str,
    source: &dyn Source,
    existing: Option<&CatalogDocument>,
) -> Result<u64, SourceError> {
    if let Some(prev) = existing.and_then(|doc| {
        doc.artifacts.iter().find(|artifact| {
            artifact.engine == "mongodb"
                && artifact.version == version
                && artifact.url == url
                && artifact.sha256 == expected_sha
                && artifact.size_bytes > 0
        })
    }) {
        return Ok(prev.size_bytes);
    }
    let bytes = source.get_bytes(url)?;
    let actual = sha256_hex(&bytes);
    if actual != expected_sha {
        return Err(SourceError::new(format!(
            "MongoDB {url} SHA-256 mismatch: full.json says {expected_sha}, downloaded bytes hash to {actual}"
        )));
    }
    Ok(bytes.len() as u64)
}

/// Lowercase hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod full_json_tests;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    pub(super) struct FakeSource {
        pub(super) bytes: BTreeMap<String, Vec<u8>>,
        pub(super) calls: AtomicUsize,
    }

    impl Source for FakeSource {
        fn get_bytes(&self, url: &str) -> Result<Vec<u8>, SourceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.bytes
                .get(url)
                .cloned()
                .ok_or_else(|| SourceError::new(format!("no bytes for {url}")))
        }
        fn get_text_with(&self, _url: &str, _encoding: &str) -> Result<String, SourceError> {
            Err(SourceError::new("unexpected get_text"))
        }
        fn head_size(&self, _url: &str, _encoding: &str) -> Result<u64, SourceError> {
            Err(SourceError::new("unexpected head_size"))
        }
    }

    fn full_json() -> MongodbFull {
        // The three LTS lines plus a rapid line (8.2) that must be ignored, and
        // an older patch that must lose to the newest on each line.
        let json = r#"{
          "versions": [
            { "version": "9.0.7", "production_release": true, "downloads": [] },
            { "version": "9.0.8", "production_release": true, "downloads": [
              { "target": "ubuntu2204", "arch": "x86_64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-9.0.8.tgz", "sha256": "SHA_X64_90" } },
              { "target": "ubuntu2204", "arch": "aarch64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-9.0.8.tgz", "sha256": "SHA_ARM_90" } },
              { "target": "windows", "arch": "x86_64", "edition": "base",
                "archive": { "url": "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-9.0.8.zip", "sha256": "SHA_WIN_90" } }
            ] },
            { "version": "8.0.38", "production_release": true, "downloads": [
              { "target": "ubuntu2204", "arch": "x86_64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-8.0.38.tgz", "sha256": "SHA_X64_80" } },
              { "target": "ubuntu2204", "arch": "aarch64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-8.0.38.tgz", "sha256": "SHA_ARM_80" } },
              { "target": "windows", "arch": "x86_64", "edition": "base",
                "archive": { "url": "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-8.0.38.zip", "sha256": "SHA_WIN_80" } }
            ] },
            { "version": "8.2.5", "production_release": true, "downloads": [] },
            { "version": "7.0.48", "production_release": true, "downloads": [
              { "target": "ubuntu2204", "arch": "x86_64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-7.0.48.tgz", "sha256": "SHA_X64_70" } },
              { "target": "ubuntu2204", "arch": "aarch64", "edition": "targeted",
                "archive": { "url": "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-7.0.48.tgz", "sha256": "SHA_ARM_70" } },
              { "target": "windows", "arch": "x86_64", "edition": "base",
                "archive": { "url": "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-7.0.48.zip", "sha256": "SHA_WIN_70" } }
            ] },
            { "version": "7.0.44", "production_release": true, "downloads": [] }
          ]
        }"#;
        serde_json::from_str(json).expect("full json")
    }

    fn real_sha(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    #[test]
    fn selects_the_latest_patch_of_each_lts_line_newest_first() {
        let full = full_json();
        let picked = select_lts_versions(&full).expect("select");
        let versions: Vec<&str> = picked.iter().map(|p| p.version.as_str()).collect();
        assert_eq!(versions, ["9.0.8", "8.0.38", "7.0.48"]);
        assert_eq!(picked[0].line, "9.0");
        // The rapid 8.2 line is never offered.
        assert!(picked.iter().all(|p| p.line != "8.2"));
    }

    #[test]
    fn a_missing_lts_line_is_an_error() {
        let json = r#"{ "versions": [ { "version": "9.0.8", "production_release": true, "downloads": [] } ] }"#;
        let full: MongodbFull = serde_json::from_str(json).expect("json");
        assert!(select_lts_versions(&full).is_err());
    }

    #[test]
    fn builds_three_artifacts_per_version_and_verifies_sha() {
        let full = full_json();
        // Serve bytes whose real SHA-256 the fixture records, so verification passes.
        let mut bytes = BTreeMap::new();
        for url in [
            "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-9.0.8.tgz",
            "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-9.0.8.tgz",
            "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-9.0.8.zip",
            "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-8.0.38.tgz",
            "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-8.0.38.tgz",
            "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-8.0.38.zip",
            "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-7.0.48.tgz",
            "https://fastdl.mongodb.org/linux/mongodb-linux-aarch64-ubuntu2204-7.0.48.tgz",
            "https://fastdl.mongodb.org/windows/mongodb-windows-x86_64-7.0.48.zip",
        ] {
            bytes.insert(url.to_owned(), url.as_bytes().to_vec());
        }
        // Rebuild the fixture with the *computed* SHA-256 so verification matches.
        let mut full = full;
        for release in &mut full.versions {
            for download in &mut release.downloads {
                let archive = download.archive.as_mut().expect("archive");
                let url = archive.url.clone().expect("url");
                archive.sha256 = Some(real_sha(&bytes[&url]));
            }
        }
        let source = FakeSource {
            bytes,
            calls: AtomicUsize::new(0),
        };
        let (versions, artifacts) = mongodb_from_full(&full, &source, None).expect("build");
        assert_eq!(versions.len(), 3);
        // 3 versions × 3 targets.
        assert_eq!(artifacts.len(), 9);
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            9,
            "one download per archive"
        );
        let v80: Vec<&CatalogArtifact> =
            artifacts.iter().filter(|a| a.version == "8.0.38").collect();
        assert_eq!(v80.len(), 3);
        let linux = v80
            .iter()
            .find(|a| a.os == "linux" && a.arch == "x86_64")
            .expect("linux x86_64");
        assert_eq!(linux.format, "tar.gz");
        assert_eq!(
            linux.strip_prefix.as_deref(),
            Some("mongodb-linux-x86_64-ubuntu2204-8.0.38")
        );
        let win = v80.iter().find(|a| a.os == "windows").expect("windows");
        assert_eq!(win.format, "zip");
    }

    #[test]
    fn a_sha_mismatch_fails_the_build() {
        let mut full = full_json();
        // Give the first 9.0.8 archive a well-formed but wrong SHA-256, and the
        // other two their correct bytes, so the build reaches the download and
        // rejects the mismatch rather than the (valid) SHA format.
        let good = b"archive-bytes".to_vec();
        let mut bytes = BTreeMap::new();
        for release in &mut full.versions {
            for download in &mut release.downloads {
                let archive = download.archive.as_mut().expect("archive");
                let url = archive.url.clone().expect("url");
                archive.sha256 = Some(
                    if url
                        == "https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-9.0.8.tgz"
                    {
                        "0".repeat(64)
                    } else {
                        real_sha(&good)
                    },
                );
                bytes.insert(url, good.clone());
            }
        }
        let source = FakeSource {
            bytes,
            calls: AtomicUsize::new(0),
        };
        let err = mongodb_from_full(&full, &source, None).expect_err("sha mismatch must fail");
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    }
}
