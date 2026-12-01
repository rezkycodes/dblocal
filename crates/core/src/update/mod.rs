//! Self-update: check GitHub releases, verify, and apply safely.
//!
//! This module owns the logic behind in-app and CLI self-updates. Network
//! access and release verification are injected through traits so tests run
//! offline against local HTTP servers and fake binaries.

mod check;
mod download;
mod error;
mod extract;
mod install;
mod kind;
mod lock;
mod model;
mod verify;

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod tests;

pub use check::{
    FetchResponse, MAX_CHECKSUMS_BODY_BYTES, MAX_RELEASE_NOTES_BYTES, MAX_RELEASES_BODY_BYTES,
    ReqwestUpdateFetcher, UpdateCheckOptions, UpdateFetcher, check, sanitize_release_notes,
};
#[cfg(test)]
pub use download::download_update;
pub use download::{
    ALLOWED_HOSTS, MAX_UPDATE_BYTES, StagedUpdate, UpdateDownloadOptions, UpdateProgressSink,
    download_and_verify, download_update_with_progress, redirect_allowed, validate_url,
};
pub use error::{
    CODE_UPDATE_APPLY_FAILED, CODE_UPDATE_ASSET_MISSING, CODE_UPDATE_CANCELLED,
    CODE_UPDATE_CHECKSUM, CODE_UPDATE_DISK_SPACE, CODE_UPDATE_DOWNGRADE, CODE_UPDATE_IN_PROGRESS,
    CODE_UPDATE_MALFORMED, CODE_UPDATE_NETWORK, CODE_UPDATE_RATE_LIMITED,
    CODE_UPDATE_SOURCE_NOT_FOUND, CODE_UPDATE_UNSAFE_ARCHIVE, CODE_UPDATE_UNSUPPORTED_KIND,
    CODE_UPDATE_UP_TO_DATE, CODE_UPDATE_VERIFY_FAILED, UpdateError, UpdateResult,
};
pub use extract::{
    DESKTOP_ENTRY_REL, ExtractedLinuxTarball, ICON_SIZES, MAX_UPDATE_ARCHIVE_ENTRIES,
    MAX_UPDATE_EXTRACTED_BYTES, SVG_ICON_REL, extract_linux_tarball, extract_windows_zip,
};
pub use install::{
    InstallPlan, InstallStep, LAST_UPDATE_ERROR_FILE, MSI_EXIT_REBOOT_REQUIRED,
    STAGED_COMPLETED_MARKER, STAGED_PENDING_MARKER, WindowsHelperArgs, apply, apply_staged_update,
    cleanup_backup, cleanup_stale_staging, execute_restart, mark_staging_completed,
    mark_staging_pending, plan_install, record_update_failure, restore_backup,
    run_windows_apply_helper, smoke_check, take_last_update_failure, windows_helper_command,
    windows_msi_helper_command,
};
pub use kind::{
    InstallKind, PackageManagerHint, PackageOwnership, SystemPackageOwnership, detect_for_os,
    detect_install_kind, detect_install_kind_with, is_per_user_windows_msi, real_exe_path,
};
pub use lock::UpdateLock;
pub use model::{
    AvailableUpdate, ReleaseAsset, ReleaseChannel, RestartAction, UpdateAssetKind, UpdateCheck,
    UpdateProgress, platform_asset_tokens,
};
#[cfg(test)]
pub use verify::Sha256ReleaseVerifier;
pub use verify::{
    Checksums, ED25519_PUBLIC_KEY_LEN, ED25519_SIGNATURE_LEN, Ed25519ReleaseVerifier,
    ReleaseVerifier, TRUSTED_PUBLIC_KEYS_RAW, constant_time_eq_hex, decode_hex_32,
    has_trusted_signing_keys, parse_trusted_public_keys, sha256_file_hex, verify_sha256_file,
};
