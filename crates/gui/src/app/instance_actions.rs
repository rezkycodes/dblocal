//! Instance and form actions: opening tabs, background reads, run controls,
//! the create form and the delete dialog.
//!
//! Every handler here routes its `DblService` call through
//! [`Workspace::bg`](super::background), so nothing blocks a frame.

use localith_core::model::{AuthMode, DeleteMode, EngineKey, InstanceId, Port};
use localith_core::service::{UriFormat, UserFacingError};
use localith_core::strings;
use gpui_kit::ClipboardItem;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{WindowExt as _, notification::Notification};
use gpui_kit::prelude::*;
use gpui_kit::{App, Context, SharedString, Window};

use super::create_submit;
use super::{CreateDraft, CreateForm, InnerTab, UriView, Workspace};

impl Workspace {
    pub(crate) fn open_tab(&mut self, id: InstanceId, cx: &mut Context<Self>) {
        self.clear_toolchain_selection();
        self.tabs.open_or_select(id.clone());
        self.load_logs_for(&id, cx);
        let service = self.service.clone();
        let watch_id = id.clone();
        self.bg(cx, move || {
            let _ = service.watch_logs(&watch_id, true);
            move |_: &mut Workspace, _: &mut Context<Workspace>| {}
        });
        if self.state.uri(&id).is_none() {
            let service = self.service.clone();
            let uri_id = id.clone();
            self.bg(cx, move || {
                let uri = service.connection_uri(&uri_id, UriFormat::Uri).ok();
                move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                    if let Some(uri) = uri {
                        this.state.set_uri(&uri_id, &uri);
                    }
                    cx.notify();
                }
            });
        }
        self.load_data_size(&id, cx);
        self.load_dotenv(&id, cx);
        self.load_port_suggestion(&id, cx);
        // The header's "Open in…" menu reads the cached detection; fetch it on
        // first open rather than on a render path.
        self.ensure_clients_loaded(cx);
        cx.notify();
    }

    fn load_dotenv(&mut self, id: &InstanceId, cx: &mut Context<Self>) {
        if self.dotenv_cache.contains_key(id) {
            return;
        }
        let service = self.service.clone();
        let did = id.clone();
        self.bg(cx, move || {
            let secret = service.connection_uri(&did, UriFormat::DotEnv).ok();
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                if let Some(secret) = secret {
                    this.dotenv_cache.insert(did, secret);
                    cx.notify();
                }
            }
        });
    }

    fn load_port_suggestion(&mut self, id: &InstanceId, cx: &mut Context<Self>) {
        if self.port_suggestions.contains_key(id) {
            return;
        }
        let engine = self.instance(id).map(|v| v.engine);
        let Some(engine) = engine else {
            return;
        };
        let service = self.service.clone();
        let sid = id.clone();
        self.bg(cx, move || {
            let port = service.suggest_port(engine).ok().map(|p| p.get());
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                if let Some(port) = port {
                    this.port_suggestions.insert(sid, port);
                    cx.notify();
                }
            }
        });
    }

    /// Loads one instance's tail into its own buffer.
    pub(crate) fn load_logs_for(&mut self, id: &InstanceId, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let log_id = id.clone();
        self.bg(cx, move || {
            let lines = service.tail_logs(&log_id, crate::logs::capacity()).ok();
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                if let Some(lines) = lines {
                    this.logs.load(&log_id, lines);
                    if this.visible_logs_following(&log_id) {
                        this.log_scroll.scroll_to_bottom();
                    }
                    cx.notify();
                }
            }
        });
    }

    /// Synchronous log load for previews; production code should use bg.
    pub(crate) fn load_logs_sync(&mut self, id: &InstanceId) {
        if let Ok(lines) = self.service.tail_logs(id, crate::logs::capacity()) {
            self.logs.load(id, lines);
        }
    }

    /// Reads the data directory size once per instance, on first open.
    pub(crate) fn load_data_size(&mut self, id: &InstanceId, cx: &mut Context<Self>) {
        if self.data_sizes.contains_key(id) {
            return;
        }
        let service = self.service.clone();
        let size_id = id.clone();
        self.bg(cx, move || {
            let size = service.data_size(&size_id).ok();
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                if let Some(size) = size {
                    this.data_sizes.insert(size_id, size);
                    cx.notify();
                }
            }
        });
    }

    /// Whether the currently visible Logs tab is this instance and following.
    pub(crate) fn visible_logs_following(&self, id: &InstanceId) -> bool {
        let Some(tab) = self.tabs.selected_tab() else {
            return false;
        };
        tab.instance == *id
            && tab.inner == InnerTab::Logs
            && self
                .logs
                .get(id)
                .is_some_and(|buffer| buffer.is_following())
    }

    pub(crate) fn start_instance(&mut self, id: InstanceId, cx: &mut Context<Self>) {
        let service = self.service.clone();
        self.bg(cx, move || {
            let result = service.start_instance(&id);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(_) => {
                        this.toast = Some(SharedString::from(strings::UI_TOAST_START_REQUESTED))
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
    }

    pub(crate) fn stop_instance(&mut self, id: InstanceId, cx: &mut Context<Self>) {
        let service = self.service.clone();
        self.bg(cx, move || {
            let result = service.stop_instance(&id);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(_) => {
                        this.toast = Some(SharedString::from(strings::UI_TOAST_STOP_REQUESTED))
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
    }

    /// Start/stop for the visible tab, which the `Ctrl+Enter` action runs.
    pub(crate) fn toggle_run_selected(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.selected_tab() else {
            return;
        };
        let id = tab.instance.clone();
        let Some(view) = self.instance(&id) else {
            return;
        };
        if crate::format::can_start(view.status) {
            self.start_instance(id, cx);
        } else if crate::format::can_stop(view.status) {
            self.stop_instance(id, cx);
        }
    }

    /// `Ctrl/Cmd+Shift+S`: start the selected instance, but only when the same
    /// predicate the palette uses allows it (stopped/failed). `G1`: a selection
    /// in the wrong state, or no selection, is a no-op — never a call, dialog or
    /// panic. The verb itself is [`Self::start_instance`], not a copy.
    pub(crate) fn start_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected_instance_id() else {
            return;
        };
        let Some(view) = self.instance(&id) else {
            return;
        };
        if crate::format::can_start(view.status) {
            self.start_instance(id, cx);
        }
    }

    /// `Ctrl/Cmd+Shift+X`: stop the selected instance, only when it is running.
    /// Same predicate as the palette's stop rows; otherwise a no-op (`G1`).
    pub(crate) fn stop_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected_instance_id() else {
            return;
        };
        let Some(view) = self.instance(&id) else {
            return;
        };
        if crate::format::can_stop(view.status) {
            self.stop_instance(id, cx);
        }
    }

    /// The instance of the selected centre-pane tab, if any.
    fn selected_instance_id(&self) -> Option<InstanceId> {
        self.tabs.selected_instance().cloned()
    }

    pub(crate) fn report_error(&mut self, err: &localith_core::DblError) {
        let facing = UserFacingError::from(err);
        self.report_user_facing_error(&facing);
    }

    pub(crate) fn report_user_facing_error(&mut self, err: &UserFacingError) {
        self.toast = Some(SharedString::from(format!(
            "{} — {}",
            err.code, err.message
        )));
        self.last_failure_mirror = Some(err.clone());
    }

    pub(crate) fn copy_uri(
        &mut self,
        id: InstanceId,
        format: UriFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.service.clone();
        self.bg(cx, move || {
            let result = service.connection_uri(&id, format);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(secret) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            secret.expose().to_owned(),
                        ));
                        let message = match format {
                            UriFormat::DotEnv => strings::UI_TOAST_DOTENV_COPIED,
                            _ => strings::UI_TOAST_URI_COPIED,
                        };
                        this.toast = Some(SharedString::from(message));
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
        let _ = window;
    }

    /// Turns the plaintext on or off for one tab, fetching it only to reveal.
    pub(crate) fn toggle_reveal(&mut self, id: &InstanceId, cx: &mut Context<Self>) {
        let revealed = self.state.uri(id).is_some_and(UriView::is_revealed);
        if revealed {
            if let Some(uri) = self.state.uri_mut(id) {
                uri.hide();
            }
            cx.notify();
            return;
        }
        let service = self.service.clone();
        let rid = id.clone();
        self.bg(cx, move || {
            let result = service.connection_uri(&rid, UriFormat::Uri);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(secret) => {
                        if let Some(uri) = this.state.uri_mut(&rid) {
                            uri.reveal(secret);
                        } else {
                            this.state.set_uri(&rid, &secret);
                        }
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
    }

    /// Toggles the plaintext for previews without a service call.
    ///
    /// `UriView` already keeps the full URI for masking derived blocks, so a
    /// reveal needs no keychain round-trip. Making this local state removes the
    /// last `self.service` call that could run on the GPUI thread; the
    /// production reveal is [`Self::toggle_reveal`], which uses `bg`.
    pub(crate) fn toggle_reveal_sync(&mut self, id: &InstanceId) {
        let revealed = self.state.uri(id).is_some_and(UriView::is_revealed);
        if revealed {
            if let Some(uri) = self.state.uri_mut(id) {
                uri.hide();
            }
            return;
        }
        if let Some(uri) = self.state.uri_mut(id) {
            let secret = uri.secret().clone();
            uri.reveal(secret);
        }
    }

    pub(crate) fn copy_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .tabs
            .selected_tab()
            .and_then(|tab| self.logs.get(&tab.instance))
            .map(|buffer| buffer.copy_text())
            .unwrap_or_default();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast = Some(SharedString::from(strings::UI_TOAST_LOGS_COPIED));
        window.push_notification(Notification::success(strings::UI_TOAST_LOGS_COPIED), cx);
        cx.notify();
    }

    pub(crate) fn set_autostart(&mut self, id: &InstanceId, enabled: bool, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let sid = id.clone();
        self.bg(cx, move || {
            let result = service.set_autostart(&sid, enabled);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(()) => {
                        this.toast = Some(SharedString::from(if enabled {
                            strings::UI_TOAST_AUTOSTART_ON
                        } else {
                            strings::UI_TOAST_AUTOSTART_OFF
                        }));
                        this.refresh_instances_bg(cx);
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
    }

    pub(crate) fn open_create_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let engine = EngineKey::Postgresql;
        let (version, _) = self.default_engine_version(engine);
        let name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(strings::UI_FIELD_NAME.to_owned()));
        let port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(strings::UI_FIELD_PORT.to_owned()));
        let name = crate::format::suggested_name(engine, &version);
        name_input.update(cx, |state, cx| state.set_value(name, window, cx));
        // One focus handle per engine card and per version row, plus the footer
        // buttons, built here so the view and the keyboard tests share them.
        let category_focus = crate::format::EngineCategory::ALL
            .into_iter()
            .map(|cat| (cat, cx.focus_handle()))
            .collect();
        let engine_focus = self
            .catalog
            .engines
            .iter()
            .map(|entry| (entry.engine, cx.focus_handle()))
            .collect();
        let version_focus = self.version_focus_for(engine, true, cx);
        self.create = Some(CreateForm {
            category: crate::format::EngineCategory::for_engine(engine),
            category_focus,
            engine,
            version,
            auth: AuthMode::Password,
            console_enabled: false,
            suggested_port: None,
            name_input: Some(name_input.clone()),
            port_input: Some(port_input.clone()),
            engine_focus,
            version_focus,
            latest_only: true,
            submit_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
        });
        // `F-PLH-01` AC1 + `F2`: capture the opener, register the modal's focus
        // trap container, and land the keyboard on the name field (inside the
        // dialog, so the trap is active at once).
        self.begin_modal(window, cx);
        name_input.update(cx, |state, cx| state.focus(window, cx));
        // Refresh-if-stale on this user event: a GUI that stays open past the
        // TTL gets a refresh without a timer (F-CAT-01 AC2). The service honours
        // the TTL, so this is a no-op while the snapshot is fresh; a fetch that
        // changes it emits `CatalogUpdated`, which re-reads and re-renders the
        // pill.
        let service = self.service.clone();
        self.bg(cx, move || {
            let _ = service.refresh_catalog(false);
            move |_: &mut Workspace, _: &mut Context<Workspace>| {}
        });
        // Port suggestion is a service call; do it in background.
        let service = self.service.clone();
        self.bg(cx, move || {
            let suggested = service.suggest_port(engine).ok();
            move |this: &mut Workspace, _cx: &mut Context<Workspace>| {
                if let Some(form) = this.create.as_mut() {
                    form.suggested_port = suggested;
                }
                // Port input is updated by the user or left as suggestion text;
                // we store it on the form. The field shows placeholder.
            }
        });
        cx.notify();
    }

    /// The version-row focus handles for `engine`, in picker order.
    ///
    /// Rebuilt whenever the selected engine or the "Only show latest versions"
    /// checkbox changes, because each engine has its own version list and the
    /// filter changes which rows exist (`F-PLH-01` AC1: Tab reaches every row).
    fn version_focus_for(
        &self,
        engine: EngineKey,
        latest_only: bool,
        cx: &mut Context<Self>,
    ) -> Vec<(String, gpui_kit::FocusHandle)> {
        let filter = if latest_only {
            localith_core::catalog::VersionFilter::LatestOnly
        } else {
            localith_core::catalog::VersionFilter::All
        };
        self.catalog
            .engines
            .iter()
            .find(|entry| entry.engine == engine)
            .map(|entry| {
                crate::format::picker_versions(entry, filter)
                    .into_iter()
                    .map(|version| (version.version, cx.focus_handle()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn default_engine_version(&self, engine: EngineKey) -> (String, Option<Port>) {
        let version = self
            .catalog
            .engines
            .iter()
            .find(|entry| entry.engine == engine)
            .map(crate::format::default_version)
            .and_then(|version| version.map(|v| v.version.clone()))
            .unwrap_or_default();
        (version, None)
    }

    pub(crate) fn choose_category(
        &mut self,
        category: crate::format::EngineCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_engine = self.create.as_ref().map(|form| form.engine);
        if let Some(form) = self.create.as_mut() {
            form.category = category;
        }
        let already_in_category =
            current_engine.is_some_and(|engine| category.engines().contains(&engine));
        if !already_in_category {
            // Prefer the first available engine in the category; if none are
            // available on this platform (e.g. Cache & Queue on Windows), still
            // select the first engine so its greyed card + reason are shown.
            let target = category
                .engines()
                .iter()
                .copied()
                .find(|engine| {
                    self.catalog
                        .engines
                        .iter()
                        .any(|entry| entry.engine == *engine && entry.available)
                })
                .or_else(|| category.engines().first().copied());
            if let Some(engine) = target {
                self.choose_engine(engine, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub(crate) fn choose_engine(
        &mut self,
        engine: EngineKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (version, _) = self.default_engine_version(engine);
        let latest_only = self.create.as_ref().is_none_or(|form| form.latest_only);
        // The version rows belong to the newly chosen engine, so rebuild their
        // focus handles too (`F-PLH-01` AC1).
        let version_focus = self.version_focus_for(engine, latest_only, cx);
        if let Some(form) = self.create.as_mut() {
            form.category = crate::format::EngineCategory::for_engine(engine);
            form.engine = engine;
            form.version = version.clone();
            if matches!(engine, EngineKey::Rustfs | EngineKey::Mongodb) {
                form.auth = AuthMode::Password;
            }
            form.suggested_port = None;
            form.version_focus = version_focus;
        }
        let name = crate::format::suggested_name(engine, &version);
        self.set_create_field_texts(&name, "", window, cx);
        let service = self.service.clone();
        self.bg(cx, move || {
            let suggested = service.suggest_port(engine).ok();
            move |this: &mut Workspace, _cx: &mut Context<Workspace>| {
                if let Some(form) = this.create.as_mut()
                    && form.engine == engine
                {
                    form.suggested_port = suggested;
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn choose_version(
        &mut self,
        version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = match self.create.as_mut() {
            Some(form) => {
                form.version = version.clone();
                form.engine
            }
            None => return,
        };
        let name = crate::format::suggested_name(engine, &version);
        self.set_create_field_texts(&name, "", window, cx);
        cx.notify();
    }

    /// Writes prefill text into the dialog's inputs without touching the entity
    /// while a borrow of `self.create` is live.
    pub(crate) fn set_create_field_texts(
        &mut self,
        name: &str,
        port: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name_input, port_input) = match self.create.as_ref() {
            Some(form) => (form.name_input.clone(), form.port_input.clone()),
            None => return,
        };
        if let Some(input) = name_input {
            input.update(cx, |state, cx| state.set_value(name.to_owned(), window, cx));
        }
        if let Some(input) = port_input.filter(|_| !port.is_empty()) {
            input.update(cx, |state, cx| state.set_value(port.to_owned(), window, cx));
        }
    }

    /// Toggles the "Only show latest versions" checkbox and keeps the selection valid.
    ///
    /// Turning the filter on can hide the row the user had chosen (an older
    /// patch of a line). If that happens the newest visible version on the same
    /// engine is selected instead, so the dialog never holds a version it no
    /// longer lists.
    pub(crate) fn set_latest_only(
        &mut self,
        latest_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = match self.create.as_mut() {
            Some(form) => {
                form.latest_only = latest_only;
                form.engine
            }
            None => return,
        };
        let filter = if latest_only {
            localith_core::catalog::VersionFilter::LatestOnly
        } else {
            localith_core::catalog::VersionFilter::All
        };
        let visible: Vec<String> = self
            .catalog
            .engines
            .iter()
            .find(|entry| entry.engine == engine)
            .map(|entry| {
                crate::format::picker_versions(entry, filter)
                    .into_iter()
                    .map(|version| version.version)
                    .collect()
            })
            .unwrap_or_default();
        let version_focus = self.version_focus_for(engine, latest_only, cx);
        let still_visible = self
            .create
            .as_ref()
            .is_some_and(|form| visible.contains(&form.version));
        let replacement = if still_visible {
            None
        } else {
            visible.first().cloned()
        };
        if let Some(form) = self.create.as_mut() {
            form.version_focus = version_focus;
            if let Some(version) = &replacement {
                form.version = version.clone();
            }
        }
        if let Some(version) = replacement {
            let name = crate::format::suggested_name(engine, &version);
            self.set_create_field_texts(&name, "", window, cx);
        }
        cx.notify();
    }

    pub(crate) fn choose_auth(&mut self, auth: AuthMode) {
        if let Some(form) = self.create.as_mut() {
            form.auth = auth;
        }
    }

    pub(crate) fn set_console_enabled(&mut self, enabled: bool) {
        if let Some(form) = self.create.as_mut() {
            form.console_enabled = enabled;
        }
    }

    pub(crate) fn cancel_create(&mut self) {
        self.create = None;
        // Give focus back to whatever opened the dialog (`F-PLH-01` AC1);
        // `render` parks and applies the handle because this runs from a
        // listener that may have no window.
        self.restore_dialog_focus_after_close();
    }

    pub(crate) fn submit_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.create.take() else {
            return;
        };
        // A new attempt starts: clear the previous attempt's notice before the
        // background call so a fast failure on this attempt is never wiped by
        // its own continuation.
        self.failure_notice = None;
        let draft = CreateDraft {
            engine: form.engine,
            version: form.version.clone(),
            auth: form.auth,
            name: form
                .name_input
                .as_ref()
                .map(|input| input.read(cx).value().to_string())
                .unwrap_or_default(),
            port_text: form
                .port_input
                .as_ref()
                .map(|input| input.read(cx).value().to_string())
                .unwrap_or_default(),
            console_enabled: form.console_enabled,
        };
        let service = self.service.clone();
        let instances = self.state.instances.clone();
        let form_back = form;
        self.bg(cx, move || {
            let result = create_submit::submit(service.as_ref(), &draft, &instances);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| match result {
                Ok(submitted) => {
                    this.state.downloads.push(submitted.download);
                    // Remember this operation was a create so a later failure
                    // titles itself "could not be created", not "could not start".
                    this.register_create_operation(submitted.operation);
                    // `F1`: the dialog closed by confirming; return the keyboard
                    // to the opener (or the root) so `ctrl-n`/`ctrl-k` keep
                    // working without a mouse click.
                    this.finish_create_overlay();
                    cx.notify();
                }
                Err(create_submit::SubmitError::Invalid(message)) => {
                    this.create = Some(form_back);
                    this.toast = Some(SharedString::from(message));
                    cx.notify();
                }
                Err(create_submit::SubmitError::Service(err)) => {
                    this.create = Some(form_back);
                    this.report_error(&err);
                    cx.notify();
                }
            }
        });
        let _ = window;
    }

    /// Opens the delete dialog for an instance (`F-INS-05`).
    ///
    /// Two entry points reach this: the instance header's "Delete" button and the
    /// palette row "Delete <name>". Both run the same path, so the dialog, the
    /// typed-name check and the focus capture/return cannot drift apart.
    pub(crate) fn open_delete_dialog(
        &mut self,
        id: InstanceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(strings::UI_DELETE_NAME_PLACEHOLDER.to_owned())
        });
        self.delete_target = Some(id.clone());
        self.delete_mode = DeleteMode::ArchiveData;
        // `F-PLH-01` AC1 + `F2`: capture the opener and modal container, then
        // put the keyboard inside the dialog. The type-the-name field only exists
        // in Purge mode, so focus the dialog container (its mode cards and
        // buttons are the tab stops in Archive mode).
        self.begin_modal(window, cx);
        self.focus_modal_root();
        self.delete_name_input = Some(name_input);
        self.delete_size = 0;
        let service = self.service.clone();
        let did = id.clone();
        self.bg(cx, move || {
            let size = service.data_size(&did).unwrap_or(0);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                if this.delete_target.as_ref() == Some(&did) {
                    this.delete_size = size;
                    cx.notify();
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn delete_confirmation_matches(&self, cx: &App) -> bool {
        let Some(id) = self.delete_target.as_ref() else {
            return false;
        };
        let expected = self
            .instance(id)
            .map(|v| v.name.clone())
            .unwrap_or_default();
        if let Some(input) = self.delete_name_input.as_ref() {
            input.read(cx).value().as_ref() == expected.as_str()
        } else {
            self.delete_typed_name.as_deref() == Some(expected.as_str())
        }
    }

    pub(crate) fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.delete_target.clone() else {
            return;
        };
        if self.delete_mode == DeleteMode::PurgeData && !self.delete_confirmation_matches(cx) {
            self.toast = Some(SharedString::from(strings::UI_DELETE_TYPE_NAME));
            cx.notify();
            return;
        }
        let service = self.service.clone();
        let mode = self.delete_mode;
        self.bg(cx, move || {
            let result = service.delete_instance(&id, mode);
            move |this: &mut Workspace, cx: &mut Context<Workspace>| {
                match result {
                    Ok(_) => {
                        this.close_tab_by_instance(&id, cx);
                        this.delete_target = None;
                        this.delete_name_input = None;
                        // `F1`: a confirm dismisses the overlay; return the keyboard.
                        this.restore_dialog_focus_after_close();
                        this.toast = Some(SharedString::from(strings::UI_TOAST_DELETED));
                        this.refresh_instances_bg(cx);
                    }
                    Err(err) => this.report_error(&err),
                }
                cx.notify();
            }
        });
    }
}
