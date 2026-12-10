//! Previews of the two places a missing system library shows up for MongoDB: a
//! failed instance and a failed create (headless renders only).

use std::sync::Arc;

use localith_core::model::InstanceStatus;
use localith_core::service::{DblService, FailureInfo, UserFacingError};
use localith_core::strings;
use gpui_kit::{Context, Window};

use super::Workspace;

/// The message a host without `libcurl.so.4` gets.
fn missing_libcurl_message() -> String {
    strings::engine_library_missing(
        "MongoDB",
        "libcurl.so.4",
        "libcurl4 libssl3",
        "libcurl openssl-libs",
        Some("docs/install/mongodb.md"),
    )
}

impl Workspace {
    /// The MongoDB Overview with the failure banner a missing `libcurl.so.4`
    /// produces: the message names the library and the packages to install.
    pub fn preview_mongodb_lib_missing(
        service: Arc<dyn DblService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut workspace = Self::preview_mongodb_overview(service, window, cx);
        let message = missing_libcurl_message();
        if let Some(view) = workspace.state.instances.last_mut() {
            view.status = InstanceStatus::Failed;
            view.failure = Some(FailureInfo {
                code: localith_core::error::CODE_ENGINE.to_owned(),
                message,
                diagnosis: localith_core::model::StartFailure::Unknown,
                log_tail: Vec::new(),
                restore_available: false,
            });
        }
        workspace
    }

    /// The notice a failed MongoDB create leaves: the instance is rolled back,
    /// so the message appears under the title bar until it is closed, headed
    /// "could not be created".
    pub fn preview_mongodb_create_failed(
        service: Arc<dyn DblService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut workspace = Self::preview(service, window, cx);
        workspace.failure_notice = Some(super::failure_notice::FailureNotice {
            operation: localith_core::service::OperationId::new("preview-create"),
            error: UserFacingError::new(
                localith_core::error::CODE_ENGINE,
                missing_libcurl_message(),
            ),
            kind: super::failure_notice::FailureKind::Create,
        });
        workspace
    }
}
