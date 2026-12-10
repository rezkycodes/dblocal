//! Shared-library preflight check without executing any external binary.
//!
//! The official Redis 7.4 APT package (`redis-tools`) dynamically links
//! `libssl.so.3`, `libcrypto.so.3`, and `libsystemd.so.0`. Before starting a
//! Redis instance, Localith inspects the dynamic loader's search directories
//! (`LD_LIBRARY_PATH`, `/etc/ld.so.conf` + included `.conf` files, and the
//! standard system library directories) without spawning any subprocess, and
//! reports any missing libraries with Debian/Ubuntu and Fedora package hints.

use std::collections::BTreeSet;
use std::fs;
#[cfg(any(target_os = "linux", test))]
use std::path::Path;
use std::path::PathBuf;

use crate::error::{DblError, MissingLibraries, Result};

/// One shared library required by an engine binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequiredLib {
    /// ELF `NEEDED` soname, for example `libssl.so.3`.
    pub soname: &'static str,
    /// Package name on Debian / Ubuntu.
    pub debian_package: &'static str,
    /// Package name on Fedora / RHEL.
    pub fedora_package: &'static str,
}

/// Shared libraries required by the official Redis 7.4 `redis-tools` binary.
pub const REDIS_REQUIRED_LIBS: &[RequiredLib] = &[
    RequiredLib {
        soname: "libssl.so.3",
        debian_package: "libssl3",
        fedora_package: "openssl-libs",
    },
    RequiredLib {
        soname: "libcrypto.so.3",
        debian_package: "libssl3",
        fedora_package: "openssl-libs",
    },
    RequiredLib {
        soname: "libsystemd.so.0",
        debian_package: "libsystemd0",
        fedora_package: "systemd-libs",
    },
];

/// Checks that every shared library required by Redis is reachable on Linux.
///
/// On non-Linux platforms this is a no-op (Redis is Linux-only).
pub fn check_redis_libs() -> Result<()> {
    check_engine_libs("Redis", REDIS_REQUIRED_LIBS, None)
}

/// Checks that every shared library an engine needs is reachable on Linux.
///
/// Generic over the engine's [`RequiredLib`] table so MongoDB (and any future
/// engine) reuses the same loader-directory search and the same plain-English
/// package hints. Non-Linux platforms are a no-op.
pub fn check_engine_libs(
    engine_name: &'static str,
    required: &[RequiredLib],
    doc: Option<&'static str>,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let dirs = linux_library_search_dirs();
        check_libraries_in_dirs(engine_name, required, &dirs, doc)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (engine_name, required, doc);
        Ok(())
    }
}

/// Verifies every library in `required` exists as a readable file (following
/// symlinks) in at least one directory in `search_dirs`.
pub fn check_libraries_in_dirs(
    engine_name: &'static str,
    required: &[RequiredLib],
    search_dirs: &[PathBuf],
    doc: Option<&'static str>,
) -> Result<()> {
    let missing: Vec<&RequiredLib> = required
        .iter()
        .filter(|lib| !library_exists_in(lib.soname, search_dirs))
        .collect();

    if missing.is_empty() {
        return Ok(());
    }
    Err(missing_libraries_error(
        engine_name,
        &missing,
        doc,
        String::new(),
    ))
}

/// Builds the error for `missing` libraries with de-duplicated package lists.
fn missing_libraries_error(
    engine_name: &'static str,
    missing: &[&RequiredLib],
    doc: Option<&'static str>,
    detail: String,
) -> DblError {
    let libraries = missing.iter().map(|lib| lib.soname.to_owned()).collect();
    let debian: BTreeSet<&str> = missing.iter().map(|lib| lib.debian_package).collect();
    let fedora: BTreeSet<&str> = missing.iter().map(|lib| lib.fedora_package).collect();
    DblError::EngineLibraryMissing(Box::new(MissingLibraries {
        engine: engine_name,
        libraries,
        debian_packages: debian.into_iter().map(str::to_owned).collect(),
        fedora_packages: fedora.into_iter().map(str::to_owned).collect(),
        doc,
        detail,
    }))
}

/// Longest soname accepted from loader output.
const MAX_SONAME_LEN: usize = 64;
/// Longest loader line kept for the log.
const MAX_LOADER_LINE_LEN: usize = 300;
/// Marker the glibc dynamic loader prints for a missing library.
const LOADER_MARKER: &str = "error while loading shared libraries: ";
/// Suffix that ends the missing library name in that line.
const LOADER_MISSING_SUFFIX: &str = ": cannot open shared object file";

/// Finds the glibc loader's "cannot open shared object file" line in `output`.
///
/// Returns the library name and the original line. The name is accepted only if
/// it is a plain soname (`[A-Za-z0-9._+-]`, bounded), so arbitrary process
/// output can never reach a user-facing message. Reads text only; nothing is
/// executed.
pub fn parse_loader_failure(output: &str) -> Option<(String, String)> {
    output.lines().find_map(|line| {
        let after = line.split_once(LOADER_MARKER)?.1;
        let soname = after.split_once(LOADER_MISSING_SUFFIX)?.0.trim();
        let valid = !soname.is_empty()
            && soname.len() <= MAX_SONAME_LEN
            && soname
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
        valid.then(|| {
            let original: String = line.trim().chars().take(MAX_LOADER_LINE_LEN).collect();
            (soname.to_owned(), original)
        })
    })
}

/// Turns an engine's start or init output into a missing-library error.
///
/// `None` when the output holds no loader failure, so a port conflict or any
/// other failure keeps its usual message. Packages come from `required`: the
/// loader reports one library at a time, and installing the whole set avoids a
/// second failure on the next one.
pub fn loader_failure_error(
    engine_name: &'static str,
    required: &[RequiredLib],
    doc: Option<&'static str>,
    output: &str,
) -> Option<DblError> {
    let (soname, line) = parse_loader_failure(output)?;
    let all: Vec<&RequiredLib> = required.iter().collect();
    let DblError::EngineLibraryMissing(mut missing) =
        missing_libraries_error(engine_name, &all, doc, String::new())
    else {
        return None;
    };
    missing.libraries = vec![soname];
    missing.detail = line;
    Some(DblError::EngineLibraryMissing(missing))
}

/// The log-side text of [`DblError::EngineLibraryMissing`]: developer wording
/// plus the original loader line.
pub fn library_missing_log_text(missing: &MissingLibraries) -> String {
    let mut text = format!(
        "{} cannot start because required system libraries are missing: {}. \
         Install them first — Debian/Ubuntu: `sudo apt install {}`; \
         Fedora: `sudo dnf install {}`.",
        missing.engine,
        missing.libraries.join(", "),
        missing.debian_packages.join(" "),
        missing.fedora_packages.join(" "),
    );
    if !missing.detail.is_empty() {
        text.push_str(" Loader output: ");
        text.push_str(&missing.detail);
    }
    text
}

fn library_exists_in(soname: &str, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|dir| {
        let candidate = dir.join(soname);
        // `fs::metadata` follows symlinks, so a dangling symlink is treated as
        // missing rather than present.
        fs::metadata(&candidate).is_ok_and(|meta| meta.is_file())
    })
}

/// Collects the Linux dynamic loader's search directories without spawning any
/// process.
#[cfg(target_os = "linux")]
pub(crate) fn linux_library_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    };

    if let Ok(env_val) = std::env::var("LD_LIBRARY_PATH") {
        for entry in std::env::split_paths(&env_val) {
            push(entry);
        }
    }

    for dir in parse_ld_so_conf(Path::new("/etc/ld.so.conf"), 0) {
        push(dir);
    }

    for default_dir in [
        "/lib64",
        "/usr/lib64",
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/lib",
        "/usr/lib",
        "/usr/local/lib64",
        "/usr/local/lib",
    ] {
        push(PathBuf::from(default_dir));
    }

    dirs
}

/// Parses an `/etc/ld.so.conf`-format file, following `include` directives up
/// to a bounded depth.
#[cfg(any(target_os = "linux", test))]
fn parse_ld_so_conf(path: &Path, depth: u8) -> Vec<PathBuf> {
    if depth > 4 {
        return Vec::new();
    }
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let base = path.parent().unwrap_or_else(|| Path::new("/etc"));
    let mut dirs = Vec::new();

    for raw_line in contents.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(pattern) = line.strip_prefix("include").map(str::trim)
            && !pattern.is_empty()
        {
            for included in expand_simple_glob(base, pattern) {
                dirs.extend(parse_ld_so_conf(&included, depth + 1));
            }
            continue;
        }
        // Ignore directives like `hwcap 0 nosegneg`.
        if line.starts_with("hwcap ") {
            continue;
        }
        dirs.push(PathBuf::from(line));
    }

    dirs
}

/// Expands a simple `dir/*.ext` glob (the shape used by `/etc/ld.so.conf` ->
/// `include /etc/ld.so.conf.d/*.conf`) without pulling in a glob crate.
#[cfg(any(target_os = "linux", test))]
fn expand_simple_glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let pat_path = if Path::new(pattern).is_absolute() {
        PathBuf::from(pattern)
    } else {
        base.join(pattern)
    };
    let Some(file_pat) = pat_path.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    if !file_pat.contains('*') {
        return vec![pat_path];
    }
    let Some(parent) = pat_path.parent() else {
        return Vec::new();
    };
    let Some((prefix, suffix)) = file_pat.split_once('*') else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with(prefix) && name.ends_with(suffix))
        })
        .collect();
    matched.sort();
    matched
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn passes_when_all_required_libraries_exist() {
        let dir = tempdir().expect("tempdir");
        for lib in REDIS_REQUIRED_LIBS {
            fs::write(dir.path().join(lib.soname), b"ELF").expect("write");
        }
        check_libraries_in_dirs(
            "Redis",
            REDIS_REQUIRED_LIBS,
            &[dir.path().to_path_buf()],
            None,
        )
        .expect("all present");
    }

    #[test]
    fn fails_with_clear_debian_and_fedora_hints_when_libssl_missing() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("libsystemd.so.0"), b"ELF").expect("write");
        let err = check_libraries_in_dirs(
            "Redis",
            REDIS_REQUIRED_LIBS,
            &[dir.path().to_path_buf()],
            None,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("libssl.so.3"), "{msg}");
        assert!(msg.contains("libcrypto.so.3"), "{msg}");
        assert!(!msg.contains("libsystemd.so.0"), "{msg}");
        assert!(msg.contains("sudo apt install libssl3"), "{msg}");
        assert!(msg.contains("sudo dnf install openssl-libs"), "{msg}");
    }

    #[test]
    fn deduplicates_packages_and_lists_all_missing_libraries() {
        let dir = tempdir().expect("tempdir");
        let err = check_libraries_in_dirs(
            "Redis",
            REDIS_REQUIRED_LIBS,
            &[dir.path().to_path_buf()],
            None,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("libssl.so.3"), "{msg}");
        assert!(msg.contains("libcrypto.so.3"), "{msg}");
        assert!(msg.contains("libsystemd.so.0"), "{msg}");
        assert!(
            msg.contains("sudo apt install libssl3 libsystemd0"),
            "{msg}"
        );
        assert!(
            msg.contains("sudo dnf install openssl-libs systemd-libs"),
            "{msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_counts_as_missing() {
        let dir = tempdir().expect("tempdir");
        std::os::unix::fs::symlink(
            dir.path().join("does-not-exist"),
            dir.path().join("libssl.so.3"),
        )
        .expect("symlink");
        fs::write(dir.path().join("libcrypto.so.3"), b"ELF").expect("write");
        fs::write(dir.path().join("libsystemd.so.0"), b"ELF").expect("write");
        let err = check_libraries_in_dirs(
            "Redis",
            REDIS_REQUIRED_LIBS,
            &[dir.path().to_path_buf()],
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("libssl.so.3"));
    }

    #[test]
    fn parses_ld_so_conf_with_includes() {
        let dir = tempdir().expect("tempdir");
        let conf_d = dir.path().join("ld.so.conf.d");
        fs::create_dir_all(&conf_d).expect("mkdir");
        fs::write(conf_d.join("custom.conf"), "# comment\n/opt/custom/lib\n").expect("write");
        let main_conf = dir.path().join("ld.so.conf");
        fs::write(&main_conf, "include ld.so.conf.d/*.conf\n/usr/local/lib\n").expect("write");
        let dirs = parse_ld_so_conf(&main_conf, 0);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/opt/custom/lib"),
                PathBuf::from("/usr/local/lib"),
            ]
        );
    }

    #[test]
    fn parses_the_glibc_loader_line() {
        let out = "x\n/a/bin/mongod: error while loading shared libraries: libcurl.so.4: \
                   cannot open shared object file: No such file or directory\ny";
        let (soname, line) = parse_loader_failure(out).expect("parsed");
        assert_eq!(soname, "libcurl.so.4");
        assert!(line.starts_with("/a/bin/mongod: error while"));
    }

    #[test]
    fn ignores_output_without_a_loader_failure() {
        assert!(parse_loader_failure("Address already in use").is_none());
        assert!(parse_loader_failure("").is_none());
        let bad = "error while loading shared libraries: ../../x: cannot open shared object file";
        assert!(parse_loader_failure(bad).is_none());
    }

    #[test]
    fn a_preflight_failure_carries_the_doc_pointer() {
        let dir = tempdir().expect("tempdir");
        let err = check_libraries_in_dirs(
            "Redis",
            REDIS_REQUIRED_LIBS,
            &[dir.path().to_path_buf()],
            Some("docs/x.md"),
        )
        .unwrap_err();
        assert!(err.user_message().contains("See docs/x.md."));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_preflight_passes_on_fedora_with_openssl_and_systemd() {
        check_redis_libs().expect("this host has libssl.so.3, libcrypto.so.3, libsystemd.so.0");
    }
}
