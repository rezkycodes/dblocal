//! Tests for the sparse, real-world shape of MongoDB's `full.json`.
//!
//! Live `full.json` (1,263 releases, ~39k `downloads[]` entries) is not
//! uniform: ~1,400 `archive` objects have no `sha256` (release candidates,
//! enterprise `ppc64le`/`rhel10` builds, pre-3.x `linux_x86_64` bundles, ...).
//! A parse of the whole document must survive those entries, while the few
//! entries Localith actually ships must still be validated strictly.
//!
//! The offline tests use `tests/fixtures/mongodb-full-sparse.json`, a trimmed
//! document with the live shapes. One `#[ignore]`d test checks the real file.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::tests::FakeSource;
use super::*;
use crate::catalog::sources::HttpSource;

/// A trimmed document with the same shapes as live `full.json`.
const SPARSE_FULL_JSON: &str = include_str!("../../../../tests/fixtures/mongodb-full-sparse.json");

/// The SHA-256 of [`ARCHIVE_BYTES`], published for every shipped fixture entry.
const ARCHIVE_SHA256: &str = "0c982986710a026635603031674053ca851fc0e3ea760094a34f59b84f7f6da6";

/// The bytes every fake archive download returns.
const ARCHIVE_BYTES: &[u8] = b"archive-bytes";

/// The first (newest) selected release in the fixture, and the position of its
/// Windows entry in `downloads[]`: the last pinned build resolved for it.
const NEWEST_VERSION: &str = "9.0.9";
const WINDOWS_ENTRY: usize = 2;

fn sparse_value() -> Value {
    serde_json::from_str(SPARSE_FULL_JSON).expect("fixture is valid JSON")
}

fn parse(value: Value) -> MongodbFull {
    serde_json::from_value(value).expect("full.json must parse")
}

fn sparse_full() -> MongodbFull {
    parse(sparse_value())
}

/// A fake transport that serves [`ARCHIVE_BYTES`] for every URL in `full`.
fn source_for(full: &MongodbFull) -> FakeSource {
    let bytes: BTreeMap<String, Vec<u8>> = full
        .versions
        .iter()
        .flat_map(|release| &release.downloads)
        .filter_map(|download| download.archive.as_ref()?.url.clone())
        .map(|url| (url, ARCHIVE_BYTES.to_vec()))
        .collect();
    FakeSource {
        bytes,
        calls: AtomicUsize::new(0),
    }
}

/// The fixture with `edit` applied to the newest release's Windows entry, the
/// last build resolved for it (so every earlier build is valid).
fn full_with_edited_windows_entry(edit: impl FnOnce(&mut Value)) -> MongodbFull {
    let mut value = sparse_value();
    let entry = &mut value["versions"][0]["downloads"][WINDOWS_ENTRY];
    assert_eq!(entry["target"], "windows", "fixture layout changed");
    edit(entry);
    parse(value)
}

/// One way to damage the Windows entry, and the error it must produce.
struct Damage {
    name: &'static str,
    /// JSON pointer of the value to change, relative to the entry.
    pointer: &'static str,
    /// The replacement value, or `None` to remove the key altogether.
    value: Option<Value>,
    expected_error: &'static str,
}

impl Damage {
    fn new(
        name: &'static str,
        pointer: &'static str,
        value: Option<Value>,
        expected_error: &'static str,
    ) -> Self {
        Self {
            name,
            pointer,
            value,
            expected_error,
        }
    }

    /// Sets, or removes, the value at `self.pointer` inside `entry`.
    fn apply(&self, entry: &mut Value) {
        let (parent, key) = self.pointer.rsplit_once('/').expect("pointer has a key");
        let parent = entry.pointer_mut(parent).expect("parent exists");
        match &self.value {
            Some(value) => parent[key] = value.clone(),
            None => {
                parent.as_object_mut().unwrap().remove(key);
            }
        }
    }
}

/// Every way a pinned entry can lack, or carry an unusable, archive, URL or hash.
fn damages() -> Vec<Damage> {
    let sha = ARCHIVE_SHA256;
    let no_archive = "has no archive in full.json";
    let no_url = "has no archive url in full.json";
    let no_sha = "has no sha256 in full.json";
    let malformed = "malformed SHA-256";
    vec![
        Damage::new("archive key missing", "/archive", None, no_archive),
        Damage::new("archive null", "/archive", Some(Value::Null), no_archive),
        Damage::new("archive empty object", "/archive", Some(json!({})), no_url),
        Damage::new("url missing", "/archive/url", None, no_url),
        Damage::new("url null", "/archive/url", Some(Value::Null), no_url),
        Damage::new(
            "url empty",
            "/archive/url",
            Some(json!("")),
            "has an empty archive url in full.json",
        ),
        Damage::new(
            "url not https",
            "/archive/url",
            Some(json!("http://fastdl.mongodb.org/w.zip")),
            "refusing non-HTTPS URL",
        ),
        Damage::new("sha256 missing", "/archive/sha256", None, no_sha),
        Damage::new("sha256 null", "/archive/sha256", Some(Value::Null), no_sha),
        Damage::new(
            "sha256 empty",
            "/archive/sha256",
            Some(json!("")),
            "has an empty sha256 in full.json",
        ),
        Damage::new(
            "sha256 too short",
            "/archive/sha256",
            Some(json!(&sha[..63])),
            malformed,
        ),
        Damage::new(
            "sha256 too long",
            "/archive/sha256",
            Some(json!(format!("{sha}0"))),
            malformed,
        ),
        Damage::new(
            "sha256 not hex",
            "/archive/sha256",
            Some(json!(format!("z{}", &sha[1..]))),
            malformed,
        ),
        Damage::new(
            "sha256 padded with whitespace",
            "/archive/sha256",
            Some(json!(format!(" {}", &sha[1..]))),
            malformed,
        ),
    ]
}

#[test]
fn parses_real_shaped_full_json_where_many_archives_have_no_sha256() {
    let full = sparse_full();
    let versions: Vec<&str> = full.versions.iter().map(|r| r.version.as_str()).collect();
    assert_eq!(
        versions,
        ["9.0.9", "8.2.12-rc1", "8.0.40", "8.0.28", "7.0.50", "2.6.1"]
    );
    // Guard that the fixture really exercises the failure that broke the daily
    // catalog refresh: archives without a SHA-256 (CI: "missing field `sha256`").
    let without_sha = full
        .versions
        .iter()
        .flat_map(|release| &release.downloads)
        .filter(|download| {
            download
                .archive
                .as_ref()
                .is_some_and(|archive| archive.sha256.is_none())
        })
        .count();
    assert_eq!(without_sha, 10);
}

#[test]
fn fields_that_are_absent_or_null_on_unrelated_entries_still_parse() {
    let full = parse(json!({
        "versions": [
            {},
            { "version": null, "production_release": null, "downloads": null },
            { "version": "1.0.0", "downloads": [
                {},
                { "target": null, "arch": null, "edition": null, "archive": null },
                { "target": "t", "arch": "a", "edition": "e", "archive": {} },
                { "archive": { "url": null, "sha256": null } },
                { "archive": { "url": "https://x.test/y.tgz", "sha1": "abc" } }
            ] }
        ]
    }));
    assert_eq!(full.versions.len(), 3);
    // None of those entries is an LTS release, so selection fails cleanly
    // instead of the parse failing.
    let err = select_lts_versions(&full).expect_err("no LTS line present");
    assert!(err.to_string().contains("no production MongoDB release"));
}

#[test]
fn entries_without_sha256_never_block_the_pinned_lts_builds() {
    let full = sparse_full();
    let source = source_for(&full);

    let (versions, artifacts) = mongodb_from_full(&full, &source, None).expect("sparse build");

    let picked: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
    assert_eq!(picked, ["9.0.9", "8.0.40", "7.0.50"]);
    assert_eq!(artifacts.len(), 9);
    assert_eq!(source.calls.load(Ordering::SeqCst), 9);
    for artifact in &artifacts {
        assert_eq!(artifact.sha256, ARCHIVE_SHA256);
        assert!(artifact.url.starts_with("https://fastdl.mongodb.org/"));
        // Only the pinned ubuntu2204/windows builds ship: never the sha-less
        // rhel10, enterprise, rc or pre-3.x neighbours.
        assert!(
            ["ubuntu2204", "windows"]
                .iter()
                .any(|t| artifact.url.contains(t)),
            "{}",
            artifact.url
        );
        assert!(!artifact.url.contains("rc1"), "{}", artifact.url);
    }
}

#[test]
fn a_release_candidate_lacking_pinned_hashes_is_not_selected_over_the_lts_patch() {
    // 8.2.12-rc1 carries the pinned (target, arch, edition) tuples with no
    // SHA-256 at all, exactly like live data, but is not a production release.
    let picked = select_lts_versions(&sparse_full()).expect("select");
    assert!(picked.iter().all(|p| p.line != "8.2"));
    assert_eq!(picked[1].version, "8.0.40");
}

#[test]
fn a_pinned_build_that_is_missing_or_unusable_fails_loudly_before_any_download() {
    for damage in damages() {
        let name = damage.name;
        let full = full_with_edited_windows_entry(|entry| damage.apply(entry));
        let source = source_for(&full);

        let err = mongodb_from_full(&full, &source, None)
            .expect_err(&format!("{name}: a bad pinned entry must fail the build"));

        let message = err.to_string();
        assert!(message.contains(damage.expected_error), "{name}: {message}");
        // The error names the exact build, so the CI log points at the entry.
        assert!(
            message.contains(&format!("MongoDB {NEWEST_VERSION} windows/x86_64/base")),
            "{name}: {message}"
        );
        // Validation runs before the first download: the two valid Linux
        // archives of the same release are not fetched either.
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            0,
            "{name}: nothing may be downloaded when metadata is invalid"
        );
    }
}

#[test]
fn a_missing_pinned_build_names_the_target() {
    let full = full_with_edited_windows_entry(|entry| entry["target"] = json!("windows_i686"));
    let source = source_for(&full);
    let err = mongodb_from_full(&full, &source, None).expect_err("no windows build");
    assert!(
        err.to_string()
            .contains("MongoDB 9.0.9 has no windows/x86_64/base build"),
        "{err}"
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn an_uppercase_sha256_is_normalised_to_lowercase() {
    let full = full_with_edited_windows_entry(|entry| {
        entry["archive"]["sha256"] = json!(ARCHIVE_SHA256.to_ascii_uppercase());
    });
    let source = source_for(&full);
    let (_, artifacts) = mongodb_from_full(&full, &source, None).expect("build");
    assert!(artifacts.iter().all(|a| a.sha256 == ARCHIVE_SHA256));
}

#[test]
fn a_hash_that_does_not_match_the_download_still_fails() {
    // Well-formed but wrong: SHA-256 verification of the bytes is untouched.
    let full = full_with_edited_windows_entry(|entry| {
        entry["archive"]["sha256"] = json!("0".repeat(64));
    });
    let source = source_for(&full);
    let err = mongodb_from_full(&full, &source, None).expect_err("mismatch");
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
}

/// Live check against the real `full.json` (network, ~50 MB, no archive is
/// downloaded). Confirms the whole upstream document parses and that every
/// pinned LTS build resolves with an HTTPS URL and a well-formed SHA-256.
///
/// Run: `cargo test -p xtask live_full_json -- --ignored --nocapture`
#[test]
#[ignore = "e2e: fetches https://downloads.mongodb.org/full.json (~50 MB); run: cargo test -p xtask live_full_json -- --ignored --nocapture"]
fn live_full_json_parses_and_resolves_every_pinned_lts_build() {
    let source = HttpSource::new(None).expect("http client");
    let text = source.get_text(MONGODB_FULL_JSON).expect("fetch full.json");
    let full: MongodbFull = serde_json::from_str(&text).expect("live full.json must parse");

    let picked = select_lts_versions(&full).expect("three LTS lines");
    let builds = resolve_builds(&full, &picked).expect("pinned builds resolve");

    println!("releases in full.json: {}", full.versions.len());
    for build in &builds {
        println!(
            "{} {}/{} {} {}",
            build.version,
            build.spec.os.as_str(),
            build.spec.arch.as_str(),
            build.sha256,
            build.url
        );
    }
    assert_eq!(picked.len(), 3);
    assert_eq!(builds.len(), 9);
}
