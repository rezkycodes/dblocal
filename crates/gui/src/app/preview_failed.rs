//! Preview of a MongoDB instance that failed to start because a system library
//! is missing (headless renders only).

use std::sync::Arc;

use dblocal_core::model::InstanceStatus;
use dblocal_core::service::{DblService, FailureInfo};
use dblocal_core::strings;
use gpui_kit::{Context, Window};

use super::Workspace;

impl Workspace {
    /// The MongoDB Overview with the failure banner a missing `libcurl.so.4`
    /// produces: the message names the library and the packages to install.
    pub fn preview_mongodb_lib_missing(
        service: Arc<dyn DblService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut workspace = Self::preview_mongodb_overview(service, window, cx);
        let message = strings::engine_library_missing(
            "MongoDB",
            "libcurl.so.4",
            "libcurl4 libssl3",
            "libcurl openssl-libs",
            Some("docs/install/mongodb.md"),
        );
        if let Some(view) = workspace.state.instances.last_mut() {
            view.status = InstanceStatus::Failed;
            view.failure = Some(FailureInfo {
                code: dblocal_core::error::CODE_ENGINE.to_owned(),
                message,
                diagnosis: dblocal_core::model::StartFailure::Unknown,
                log_tail: Vec::new(),
                restore_available: false,
            });
        }
        workspace
    }
}
