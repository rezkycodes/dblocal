//! Loading the bundled snapshot and the cache, and refreshing silently.

use std::time::{Duration, SystemTime};

use crate::catalog::cache::{CachedDocument, catalog_cache_path, read_cache, write_cache};
use crate::catalog::dto::CatalogDocument;
use crate::catalog::fetch::{CatalogFetcher, RefreshOutcome};
use crate::catalog::validate::validate_document_tolerant;
use crate::error::Result;
use crate::model::{CatalogSnapshot, CatalogStatus};
use crate::paths::DblPaths;

pub use crate::catalog::cache::CATALOG_CACHE_FILE;

/// Timeout for one catalog refresh request.
pub const CATALOG_REFRESH_TIMEOUT_SECS: u64 = 15;

/// How long a refreshed snapshot stays fresh.
///
/// `consts::CATALOG_TTL_HOURS` is the single source of truth (PRD D-19); this is
/// the `Duration` form the refresh takes.
pub fn catalog_ttl() -> Duration {
    Duration::from_secs(crate::consts::CATALOG_TTL_HOURS * 60 * 60)
}

/// The snapshot in use plus the document it came from.
///
/// Keeping the document lets a refresh rewrite the cache and keeps
/// `generated_at` available for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogState {
    document: CatalogDocument,
    snapshot: CatalogSnapshot,
}

impl CatalogState {
    /// Wraps a validated document and its domain projection.
    pub fn new(document: CatalogDocument, snapshot: CatalogSnapshot) -> Self {
        Self { document, snapshot }
    }

    /// Snapshot used to build read models.
    pub fn snapshot(&self) -> &CatalogSnapshot {
        &self.snapshot
    }

    /// Raw document, for caching and inspection.
    pub fn document(&self) -> &CatalogDocument {
        &self.document
    }

    /// Freshness of the snapshot in use.
    pub fn status(&self) -> CatalogStatus {
        self.snapshot.status()
    }

    /// Whether the snapshot should be refreshed at `now`.
    pub fn needs_refresh(&self, now: SystemTime, ttl: Duration, force: bool) -> bool {
        force || self.snapshot.is_stale_at(now, ttl)
    }

    /// Returns a copy with a different freshness.
    pub fn with_status(&self, status: CatalogStatus) -> Self {
        Self {
            document: self.document.clone(),
            snapshot: self.snapshot.clone().with_status(status),
        }
    }
}

/// Parses and validates the snapshot compiled into the binary.
///
/// The bundled snapshot is stamped `UNIX_EPOCH`, not "now": it was never
/// fetched, so it must always read as stale and trigger the first refresh on a
/// fresh install (F-CAT-01 AC2). Stamping it with `SystemTime::now()` made
/// `needs_refresh` answer "no" for a brand-new install and the online catalog
/// was never fetched. The toolchain catalog's `load_bundled` does the same.
///
/// A corrupt bundled file is a build failure caught by a test, never a runtime
/// panic: this returns a `DblError` and the caller still has the cache.
pub fn load_bundled_snapshot() -> Result<CatalogState> {
    let document: CatalogDocument = serde_json::from_str(crate::catalog::BUNDLED_CATALOG_JSON)
        .map_err(|err| crate::DblError::Storage {
            reason: format!("bundled catalog is not valid JSON: {err}"),
        })?;
    validate_document_tolerant(&document)?;
    let (snapshot, _) =
        document.into_snapshot_tolerant(SystemTime::UNIX_EPOCH, CatalogStatus::Stale)?;
    Ok(CatalogState::new(document, snapshot))
}

/// The bundled snapshot as a domain value.
pub fn bundled_snapshot() -> Result<CatalogSnapshot> {
    Ok(load_bundled_snapshot()?.snapshot)
}

/// Loads the best snapshot available without touching the network.
///
/// Order: a valid, unexpired cache; a valid but expired cache; the bundled
/// snapshot. Any problem with the cache is silent (D-19).
///
/// A cache older than the bundled catalog must not hide newer bundled engines
/// (typical after an app update while offline). When both carry a
/// `generated_at`, the newer one wins; the bundled snapshot is stamped
/// `UNIX_EPOCH`, so it stays stale and still refreshes once online.
pub fn load_or_bundled(paths: &DblPaths, now: SystemTime, ttl: Duration) -> Result<CatalogState> {
    if let Some(cached) = read_cache(&catalog_cache_path(paths)) {
        let bundled = load_bundled_snapshot().ok();
        if let Some(bundled) = bundled
            && is_strictly_newer(bundled.document(), &cached.document)
        {
            return Ok(bundled);
        }
        let status = if cached.is_expired_at(now, ttl) {
            CatalogStatus::Stale
        } else {
            CatalogStatus::Fresh
        };
        let (snapshot, _) = cached
            .document
            .into_snapshot_tolerant(cached.fetched_at(), status)?;
        return Ok(CatalogState::new(cached.document, snapshot));
    }
    load_bundled_snapshot()
}

/// Whether `candidate` was generated strictly after `current`.
///
/// Both must carry a parseable `generated_at`; anything else is "not newer", so
/// a document without the stamp is never silently preferred.
fn is_strictly_newer(candidate: &CatalogDocument, current: &CatalogDocument) -> bool {
    match (generated_at_time(candidate), generated_at_time(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

/// Parses an RFC 3339 `generated_at` into an instant, or `None` when absent.
fn generated_at_time(document: &CatalogDocument) -> Option<SystemTime> {
    let stamp = document.generated_at.as_deref()?;
    let parsed: jiff::Timestamp = stamp.parse().ok()?;
    SystemTime::try_from(parsed).ok()
}

/// Where the next refresh goes: the bundled document's `source_url`.
///
/// The bundled catalog is compiled into the binary and is the trust root for
/// every SHA-256. A fetched document may name any `source_url`, so trusting it
/// to pick the next fetch target would let one server move later refreshes to
/// another host. `state` is used only when the bundled file cannot be read.
fn refresh_url(state: &CatalogState) -> String {
    match load_bundled_snapshot() {
        Ok(bundled) => bundled.document.source_url.clone(),
        Err(_) => state.document.source_url.clone(),
    }
}

/// Refreshes the catalog, silently.
///
/// This never reports an HTTP or parse failure to the caller: a timeout, a
/// malformed payload or an unwritable cache only downgrades the status and the
/// previous snapshot stays in use (F-CAT-01 AC3, D-19). An error is returned
/// only for a programmatic mistake (a `force` refresh of state that cannot be
/// re-projected), which cannot happen for a validated snapshot.
pub async fn refresh<F: CatalogFetcher>(
    state: &CatalogState,
    paths: &DblPaths,
    fetcher: &F,
    force: bool,
    now: SystemTime,
    ttl: Duration,
) -> Result<CatalogState> {
    if !state.needs_refresh(now, ttl, force) {
        return Ok(state.clone());
    }

    let url = refresh_url(state);
    let etag = state.snapshot.etag().map(str::to_owned);

    match fetcher.fetch(&url, etag.as_deref()).await {
        Ok(RefreshOutcome::NotModified) => {
            // A `304` still proves the server is reachable, so the snapshot is
            // fresh now: the cache stores `fetched_at = now` and the in-memory
            // state is re-stamped, otherwise a non-forced refresh inside the TTL
            // would hit the network on every user event.
            let cached = CachedDocument::new(state.document.clone(), now, etag);
            record(cache_write(paths, &cached), "refresh time");
            Ok(fresh_at(state, now))
        }
        Ok(RefreshOutcome::Modified { etag, body }) => {
            let document = match serde_json::from_str::<CatalogDocument>(&body) {
                Ok(document) if validate_document_tolerant(&document).is_ok() => document,
                Ok(_) => {
                    tracing::debug!("catalog refresh returned a payload that failed validation");
                    return Ok(degrade(state));
                }
                Err(err) => {
                    tracing::debug!(%err, "catalog refresh returned malformed JSON");
                    return Ok(degrade(state));
                }
            };
            // A fetched document older than the one in use must not downgrade
            // it: the server can lag behind the bundled file after an update.
            if generated_at_time(state.document()).is_some_and(|current| {
                generated_at_time(&document).is_some_and(|fetched| fetched < current)
            }) {
                tracing::debug!(
                    "catalog refresh returned an older document; keeping the current one"
                );
                return Ok(fresh_at(state, now));
            }
            let cached = CachedDocument::new(document.clone(), now, etag);
            record(cache_write(paths, &cached), "catalog cache");
            let (mut snapshot, _) = document.into_snapshot_tolerant(now, CatalogStatus::Fresh)?;
            if let Some(etag) = &cached.etag {
                snapshot = snapshot.with_etag(etag.clone());
            }
            Ok(CatalogState::new(document, snapshot))
        }
        Err(err) => {
            tracing::debug!(%err, "catalog refresh failed");
            Ok(degrade(state))
        }
    }
}

fn cache_write(paths: &DblPaths, cached: &CachedDocument) -> Result<()> {
    write_cache(&catalog_cache_path(paths), cached)
}

/// Re-stamps an existing snapshot as fresh at `now`, keeping document and etag.
///
/// Used after a `304` and after a fetched document that is older than the one
/// in use: the server answered, so the snapshot is current, but its content and
/// ETag stay exactly as they were.
fn fresh_at(state: &CatalogState, now: SystemTime) -> CatalogState {
    let Ok((snapshot, _)) = state
        .document
        .into_snapshot_tolerant(now, CatalogStatus::Fresh)
    else {
        // A validated state cannot fail to re-project; keep it if it somehow did.
        return state.with_status(CatalogStatus::Fresh);
    };
    let snapshot = match state.snapshot.etag() {
        Some(etag) => snapshot.with_etag(etag),
        None => snapshot,
    };
    CatalogState::new(state.document.clone(), snapshot)
}

/// A cache we cannot write is a diagnostic, not a failed refresh: the fetched
/// document is still usable for this session.
fn record(result: Result<()>, what: &str) {
    if let Err(err) = result {
        tracing::debug!(%err, "catalog could not write the {what}");
    }
}

fn degrade(state: &CatalogState) -> CatalogState {
    match state.status() {
        CatalogStatus::Fresh => state.with_status(CatalogStatus::Stale),
        CatalogStatus::Stale => state.with_status(CatalogStatus::Offline),
        CatalogStatus::Offline => state.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::dto::tests::sample_document;
    use std::sync::Mutex;
    use tempfile::tempdir;

    enum FakeResponse {
        Ok(RefreshOutcome),
        Network,
    }

    struct FakeFetcher {
        response: FakeResponse,
        calls: Mutex<Vec<Option<String>>>,
        urls: Mutex<Vec<String>>,
    }

    impl FakeFetcher {
        fn new(response: Result<RefreshOutcome>) -> Self {
            let response = match response {
                Ok(outcome) => FakeResponse::Ok(outcome),
                Err(_) => FakeResponse::Network,
            };
            Self {
                response,
                calls: Mutex::new(Vec::new()),
                urls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Option<String>> {
            self.calls.lock().expect("lock").clone()
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().expect("urls lock").clone()
        }
    }

    impl CatalogFetcher for FakeFetcher {
        fn fetch(
            &self,
            url: &str,
            etag: Option<&str>,
        ) -> impl std::future::Future<Output = Result<RefreshOutcome>> + Send {
            self.calls
                .lock()
                .expect("lock")
                .push(etag.map(str::to_owned));
            self.urls.lock().expect("urls lock").push(url.to_owned());
            let response = match &self.response {
                FakeResponse::Ok(outcome) => Ok(outcome.clone()),
                FakeResponse::Network => Err(crate::DblError::Network {
                    reason: "timeout".to_owned(),
                }),
            };
            async move { response }
        }
    }

    fn state(status: CatalogStatus) -> CatalogState {
        let document = sample_document();
        let fetched_at = match status {
            CatalogStatus::Fresh => SystemTime::now(),
            _ => SystemTime::UNIX_EPOCH,
        };
        let snapshot = document.into_snapshot(fetched_at, status).expect("valid");
        CatalogState::new(document, snapshot)
    }

    /// A `generated_at` one year after the bundled snapshot's own stamp.
    ///
    /// Derived from the bundled file so the test keeps working whatever date a
    /// future catalog refresh carries: the cache must win over the bundled one.
    fn stamp_newer_than_bundled() -> String {
        let bundled = load_bundled_snapshot().expect("bundled");
        let stamp = bundled
            .document()
            .generated_at
            .as_deref()
            .expect("bundled generated_at");
        let bundled_at: jiff::Timestamp = stamp.parse().expect("bundled RFC 3339 stamp");
        jiff::Timestamp::from_second(bundled_at.as_second() + 365 * 24 * 60 * 60)
            .expect("stamp in range")
            .to_string()
    }

    #[test]
    fn ttl_comes_from_the_shared_constants() {
        assert_eq!(catalog_ttl(), Duration::from_secs(24 * 60 * 60));
        assert_eq!(CATALOG_REFRESH_TIMEOUT_SECS, 15);
    }

    #[tokio::test]
    async fn bundled_snapshot_is_valid() {
        let bundled = load_bundled_snapshot().expect("bundled catalog must validate");
        assert!(!bundled.snapshot().artifacts().is_empty());
        assert!(!bundled.snapshot().versions().is_empty());
        assert_eq!(bundled.status(), CatalogStatus::Stale);
    }

    #[tokio::test]
    async fn loads_bundled_when_the_cache_is_missing() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let state = load_or_bundled(&paths, SystemTime::now(), Duration::from_secs(86_400))
            .expect("bundled fallback");
        assert_eq!(state.status(), CatalogStatus::Stale);
    }

    #[tokio::test]
    async fn fresh_and_expired_cache_differ_only_in_status() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let now = SystemTime::now();
        let ttl = Duration::from_secs(86_400);

        // Newer than the bundled snapshot, so the cache is the one in use.
        let mut doc = sample_document();
        doc.generated_at = Some(stamp_newer_than_bundled());
        let cached = CachedDocument::new(doc.clone(), now - Duration::from_secs(3_600), None);
        write_cache(&catalog_cache_path(&paths), &cached).expect("write");
        let state = load_or_bundled(&paths, now, ttl).expect("cache");
        assert_eq!(state.status(), CatalogStatus::Fresh);
        assert_eq!(state.document(), &doc);

        let cached = CachedDocument::new(doc, now - Duration::from_secs(90_000), None);
        write_cache(&catalog_cache_path(&paths), &cached).expect("write");
        let state = load_or_bundled(&paths, now, ttl).expect("cache");
        assert_eq!(state.status(), CatalogStatus::Stale);
    }

    #[tokio::test]
    async fn refresh_sends_the_stored_etag() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::NotModified));
        let state = state(CatalogStatus::Stale).with_status(CatalogStatus::Fresh);
        let _ = refresh(
            &state,
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await;
        assert_eq!(fetcher.calls(), vec![None]);
    }

    #[tokio::test]
    async fn not_modified_becomes_fresh_and_persists() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::NotModified));
        let now = SystemTime::now();
        let refreshed = refresh(
            &state(CatalogStatus::Stale),
            &paths,
            &fetcher,
            true,
            now,
            Duration::from_secs(86_400),
        )
        .await
        .expect("refresh");
        assert_eq!(refreshed.status(), CatalogStatus::Fresh);
        let cached = read_cache(&catalog_cache_path(&paths)).expect("cache written");
        // The cache stores whole seconds, so the round trip can land within the
        // same second in either direction.
        let cached_at = cached.fetched_at();
        let diff = if cached_at >= now {
            cached_at.duration_since(now).expect("ok")
        } else {
            now.duration_since(cached_at).expect("ok")
        };
        assert!(diff < Duration::from_secs(1), "{diff:?}");
    }

    #[tokio::test]
    async fn modified_payload_replaces_the_snapshot() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let body = serde_json::to_string(&sample_document()).expect("encode");
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::Modified {
            etag: Some("\"v2\"".to_owned()),
            body,
        }));
        let refreshed = refresh(
            &state(CatalogStatus::Stale),
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await
        .expect("refresh");
        assert_eq!(refreshed.status(), CatalogStatus::Fresh);
        assert_eq!(refreshed.snapshot().etag(), Some("\"v2\""));
    }

    #[tokio::test]
    async fn failed_refresh_degrades_silently() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Err(crate::DblError::Network {
            reason: "timeout".to_owned(),
        }));
        let ttl = Duration::from_secs(86_400);

        let once = refresh(
            &state(CatalogStatus::Stale),
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            ttl,
        )
        .await
        .expect("silent");
        assert_eq!(once.status(), CatalogStatus::Offline);
        assert_eq!(once.snapshot().artifacts().len(), 1);

        let fresh = state(CatalogStatus::Fresh);
        let degraded = refresh(&fresh, &paths, &fetcher, true, SystemTime::now(), ttl)
            .await
            .expect("silent");
        assert_eq!(degraded.status(), CatalogStatus::Stale);
    }

    #[tokio::test]
    async fn invalid_payload_keeps_the_previous_snapshot() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::Modified {
            etag: None,
            body: "{\"schema_version\":1}".to_owned(),
        }));
        let before = state(CatalogStatus::Stale);
        let after = refresh(
            &before,
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await
        .expect("silent");
        assert_eq!(after.document(), before.document());
        assert_eq!(after.status(), CatalogStatus::Offline);
    }

    #[tokio::test]
    async fn refresh_is_skipped_while_fresh() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::NotModified));
        let fresh = state(CatalogStatus::Fresh);
        let result = refresh(
            &fresh,
            &paths,
            &fetcher,
            false,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await
        .expect("skipped");
        assert_eq!(result.status(), CatalogStatus::Fresh);
        assert!(fetcher.calls().is_empty());
    }

    /// Trust audit (point 6): a fetched document may name any `source_url`, and
    /// `refresh` reads it back. A hostile server must not be able to move the
    /// next refresh elsewhere, so the URL stays pinned to the bundled document,
    /// the trust root compiled into the binary.
    #[tokio::test]
    async fn refresh_url_is_pinned_to_the_bundled_source_not_a_fetched_one() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        // A document that arrived from a server and claims another source.
        let mut hostile = sample_document();
        hostile.source_url = "https://evil.example/catalog.json".to_owned();
        let snapshot = hostile
            .clone()
            .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Stale)
            .expect("valid");
        let state = CatalogState::new(hostile, snapshot);
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::NotModified));

        let _ = refresh(
            &state,
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await
        .expect("refresh");

        assert_eq!(
            fetcher.urls(),
            vec![
                crate::catalog::bundled_snapshot()
                    .expect("bundled")
                    .source_url()
                    .to_owned()
            ],
            "the refresh URL must be the bundled trust root, never a fetched source_url"
        );
    }

    #[tokio::test]
    async fn refresh_accepts_unknown_engine_and_unknown_format_entries_tolerantly() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let mut doc = sample_document();
        doc.generated_at = Some(stamp_newer_than_bundled());
        doc.versions.push(crate::catalog::dto::CatalogVersion {
            engine: "future_db".to_owned(),
            version: "1.0.0".to_owned(),
            major_line: "1".to_owned(),
            release_date: None,
            eol: false,
            line: Some("1.0".to_owned()),
            status: None,
            license: None,
        });
        doc.artifacts.push(crate::catalog::dto::CatalogArtifact {
            id: "future_db-1.0.0-linux-x86_64".to_owned(),
            engine: "future_db".to_owned(),
            version: "1.0.0".to_owned(),
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            url: "https://example.test/future.tar.zst".to_owned(),
            sha256: crate::catalog::dto::tests::sha(),
            size_bytes: 55,
            format: "tar.zst".to_owned(),
            strip_prefix: None,
            min_glibc: None,
            variant: None,
        });
        let body = serde_json::to_string(&doc).expect("encode");
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::Modified {
            etag: Some("\"v3-future\"".to_owned()),
            body,
        }));
        let refreshed = refresh(
            &state(CatalogStatus::Stale),
            &paths,
            &fetcher,
            true,
            SystemTime::now(),
            Duration::from_secs(86_400),
        )
        .await
        .expect("tolerant refresh");
        assert_eq!(refreshed.status(), CatalogStatus::Fresh);
        assert_eq!(refreshed.snapshot().versions().len(), 1);
        assert_eq!(refreshed.snapshot().artifacts().len(), 1);

        // Reloading from the cache written by refresh also succeeds tolerantly.
        let reloaded = load_or_bundled(&paths, SystemTime::now(), Duration::from_secs(86_400))
            .expect("tolerant cache reload");
        assert_eq!(reloaded.status(), CatalogStatus::Fresh);
        assert_eq!(reloaded.snapshot().versions().len(), 1);
        assert_eq!(reloaded.snapshot().artifacts().len(), 1);
    }

    #[tokio::test]
    async fn bundled_snapshot_needs_refresh_without_force() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let bundled = load_or_bundled(&paths, SystemTime::now(), catalog_ttl()).expect("bundled");
        assert!(
            bundled.needs_refresh(SystemTime::now(), catalog_ttl(), false),
            "a fresh install with no cache must need a refresh without force"
        );
        let body = crate::catalog::BUNDLED_CATALOG_JSON.to_owned();
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::Modified {
            etag: Some("\"v3\"".to_owned()),
            body,
        }));
        let refreshed = refresh(
            &bundled,
            &paths,
            &fetcher,
            false,
            SystemTime::now(),
            catalog_ttl(),
        )
        .await
        .expect("refresh");
        assert_eq!(fetcher.calls().len(), 1, "fresh install must fetch once");
        assert_eq!(refreshed.status(), CatalogStatus::Fresh);
        assert!(read_cache(&catalog_cache_path(&paths)).is_some());
    }

    #[tokio::test]
    async fn not_modified_advances_fetched_at_so_subsequent_non_forced_refresh_is_noop() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::NotModified));
        let now = SystemTime::now();
        let refreshed = refresh(
            &state(CatalogStatus::Stale),
            &paths,
            &fetcher,
            false,
            now,
            catalog_ttl(),
        )
        .await
        .expect("refresh");
        assert_eq!(refreshed.status(), CatalogStatus::Fresh);
        assert_eq!(fetcher.calls().len(), 1);

        let again = refresh(
            &refreshed,
            &paths,
            &fetcher,
            false,
            now + Duration::from_secs(60),
            catalog_ttl(),
        )
        .await
        .expect("noop");
        assert_eq!(again.status(), CatalogStatus::Fresh);
        assert_eq!(
            fetcher.calls().len(),
            1,
            "a second non-forced refresh inside the TTL must be a no-op"
        );
    }

    #[tokio::test]
    async fn cache_older_than_bundled_generated_at_does_not_hide_bundled() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let now = SystemTime::now();
        let mut older = sample_document();
        older.generated_at = Some("2020-01-01T00:00:00Z".to_owned());
        let cached = CachedDocument::new(older, now - Duration::from_secs(60), None);
        write_cache(&catalog_cache_path(&paths), &cached).expect("write");

        let loaded = load_or_bundled(&paths, now, catalog_ttl()).expect("load");
        let bundled = load_bundled_snapshot().expect("bundled");
        assert_eq!(
            loaded.document().generated_at,
            bundled.document().generated_at,
            "newer bundled catalog must win over an older cache"
        );
        assert_eq!(loaded.status(), CatalogStatus::Stale);
    }

    #[tokio::test]
    async fn fetched_document_older_than_current_does_not_downgrade() {
        let dir = tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let now = SystemTime::now();
        let mut current_doc = sample_document();
        current_doc.generated_at = Some("2026-12-01T00:00:00Z".to_owned());
        let current_snap = current_doc
            .into_snapshot(SystemTime::UNIX_EPOCH, CatalogStatus::Stale)
            .expect("snap");
        let current = CatalogState::new(current_doc, current_snap);

        let mut older_doc = sample_document();
        older_doc.generated_at = Some("2026-11-01T00:00:00Z".to_owned());
        let fetcher = FakeFetcher::new(Ok(RefreshOutcome::Modified {
            etag: Some("\"old\"".to_owned()),
            body: serde_json::to_string(&older_doc).expect("encode"),
        }));

        let after = refresh(&current, &paths, &fetcher, false, now, catalog_ttl())
            .await
            .expect("refresh");
        assert_eq!(
            after.document().generated_at.as_deref(),
            Some("2026-12-01T00:00:00Z"),
            "an older fetched document must not replace a newer snapshot"
        );
        assert!(read_cache(&catalog_cache_path(&paths)).is_none());
    }
}
