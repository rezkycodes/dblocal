//! W4-H fix-round `offers_restore` tests (`M5`, `M6`): the Overview banner's
//! visibility, split out of `format/tests.rs` to keep both under the size cap.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use localith_core::model::{
    AuthMode, EngineKey, InstanceId, InstanceName, InstanceSpec, InstanceStatus, Port, StartFailure,
};
use localith_core::service::{FailureInfo, InstanceView};
use localith_core::strings;

use super::*;

fn view(name: &str, engine: EngineKey, status: InstanceStatus, port: u16) -> InstanceView {
    let spec = InstanceSpec::new(
        InstanceName::new(name).expect("valid name"),
        engine,
        "17.4",
        Some(Port::new(port).expect("valid port")),
        AuthMode::Password,
    )
    .expect("spec");
    let now = std::time::SystemTime::UNIX_EPOCH;
    let instance = localith_core::model::Instance::new(&spec, InstanceId::new(), status, now);
    InstanceView::from_instance(&instance)
}

/// `M5`: only a `Failed` instance offers the restore, even if it still carries
/// a failure object with `restore_available` after it was restarted.
#[test]
fn only_a_failed_instance_offers_the_restore_banner() {
    let failure = || FailureInfo {
        code: "LTH-8601".to_owned(),
        message: "config changed".to_owned(),
        diagnosis: StartFailure::Unknown,
        log_tail: vec![],
        restore_available: true,
    };
    for status in [InstanceStatus::Running, InstanceStatus::Stopped] {
        let view = view("pg", EngineKey::Postgresql, status, 5432).with_failure(failure());
        assert!(
            !offers_restore(&view),
            "M5: a {status:?} instance must not offer the restore banner"
        );
    }
    let failed =
        view("pg", EngineKey::Postgresql, InstanceStatus::Failed, 5432).with_failure(failure());
    assert!(offers_restore(&failed), "M5: a Failed one does");
}

/// `M6`: the restore banner honours `failure.restore_available`. A port conflict
/// is a failure with no backup to restore, so no banner.
#[test]
fn a_failure_without_a_restore_offers_no_banner() {
    let port_conflict = view("shop", EngineKey::Postgresql, InstanceStatus::Failed, 5434)
        .with_failure(FailureInfo {
            code: "LTH-1005".to_owned(),
            message: strings::ERR_PORT_IN_USE.to_owned(),
            diagnosis: StartFailure::PortInUse,
            log_tail: vec![],
            restore_available: false,
        });
    assert!(
        !offers_restore(&port_conflict),
        "M6: a failure with restore_available == false must not offer the restore"
    );
    let with_backup =
        view("pg", EngineKey::Postgresql, InstanceStatus::Failed, 5432).with_failure(FailureInfo {
            code: "LTH-4001".to_owned(),
            message: strings::ERR_ENGINE.to_owned(),
            diagnosis: StartFailure::Unknown,
            log_tail: vec![],
            restore_available: true,
        });
    assert!(offers_restore(&with_backup));
}

/// A missing system library is a `Failed` row whose message names the fix, and
/// the Overview banner shows exactly that text. The generic engine sentence and
/// the port conflict (which has its own banner) show nothing extra.
#[test]
fn a_specific_failure_message_is_what_the_overview_banner_shows() {
    let hint = strings::engine_library_missing(
        "MongoDB",
        "libcurl.so.4",
        "libcurl4 libssl3",
        "libcurl openssl-libs",
        Some("docs/install/mongodb.md"),
    );
    let failure = |message: &str, diagnosis| FailureInfo {
        code: "LTH-4001".to_owned(),
        message: message.to_owned(),
        diagnosis,
        log_tail: vec![],
        restore_available: false,
    };
    let failed = |failure| {
        view("mongo", EngineKey::Mongodb, InstanceStatus::Failed, 27017).with_failure(failure)
    };

    let missing = failed(failure(&hint, StartFailure::Unknown));
    let (code, text) = failure_detail(&missing).expect("a specific failure is shown");
    assert_eq!(code, "LTH-4001");
    assert!(text.contains("libcurl.so.4"), "{text}");
    assert!(text.contains("sudo apt install libcurl4 libssl3"), "{text}");
    assert!(
        text.contains("sudo dnf install libcurl openssl-libs"),
        "{text}"
    );

    let generic = failed(failure(strings::ERR_ENGINE, StartFailure::Unknown));
    assert!(failure_detail(&generic).is_none());
    let port = failed(failure(strings::ERR_PORT_IN_USE, StartFailure::PortInUse));
    assert!(failure_detail(&port).is_none());
    let running = view("mongo", EngineKey::Mongodb, InstanceStatus::Running, 27017)
        .with_failure(failure(&hint, StartFailure::Unknown));
    assert!(failure_detail(&running).is_none());
}
