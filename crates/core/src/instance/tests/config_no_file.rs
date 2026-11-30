//! An engine without a configuration file (MongoDB: `mongod` gets command-line
//! flags only) must say so instead of pointing at a file that never exists.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::config::error as codes;
use crate::model::{EngineKey, InstanceId};
use crate::service::DblService;

use super::harness::Harness;
use super::harness_assert::test_port;

fn mongodb() -> (Harness, InstanceId) {
    let harness = Harness::new(EngineKey::Mongodb);
    let spec = harness.spec("mongo-cfg", EngineKey::Mongodb, test_port());
    harness.create(spec);
    let id = harness
        .instances()
        .into_iter()
        .next()
        .expect("instance")
        .id()
        .clone();
    (harness, id)
}

#[test]
fn the_view_names_no_file_but_still_shows_the_port() {
    let (harness, id) = mongodb();
    let view = harness.service.config_view(&id).expect("view");
    assert_eq!(view.raw_path, None);
    assert!(view.backup_available.is_none());
    assert!(view.settings.iter().any(|s| s.key == "port" && s.readonly));
}

#[test]
fn every_file_action_is_refused_with_the_same_code() {
    let (harness, id) = mongodb();
    let service = &harness.service;
    let refusals = [
        service.config_raw_path(&id).map(|_| ()),
        service.config_open_raw(&id).map(|_| ()),
        service.config_restore(&id),
        service
            .config_apply(&id, vec![("anything".to_owned(), "1".to_owned())])
            .map(|_| ()),
    ];
    for refusal in refusals {
        let error = refusal.expect_err("MongoDB has no configuration file");
        assert_eq!(error.code, codes::CODE_NO_CONFIG_FILE, "{error:?}");
        assert!(error.message.contains("no configuration file"));
    }
}
