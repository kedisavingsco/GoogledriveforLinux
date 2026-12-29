use adw::prelude::*;
use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use libadwaita as adw;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::AuthManager;
use crate::config::{
    AppConfig, AppTheme, ConflictPolicy, DateFilter, DateFilterBasis, SyncProfile, TransferMode,
};
use crate::drive::{DriveBackend, DriveFile, GoogleDriveClient};
use crate::logging::{AppLogger, LogEntry, LogLevel};
use crate::state::{ItemStatus, StateStore, TransferDirection};
use crate::transfer::{EngineSettings, TransferEngine};
use crate::tray::{spawn_tray, TrayCommand};

pub const APP_ID: &str = "com.mintdrive.app";

struct SharedApp {
    rt: tokio::runtime::Runtime,
    config: Arc<Mutex<AppConfig>>,
    auth: AuthManager,
    engine: TransferEngine<GoogleDriveClient>,
    store: StateStore,
    logger: AppLogger,
}

#[derive(Debug)]
enum UiEvent {
    Toast(String),
    SignedIn(String),
    SignedOut,
    DriveFolderLoaded { files: Vec<DriveFile> },
    OAuthImported(String),
}

#[derive(Clone)]
struct BrowserState {
    /// Stack of (folder_id, display_name)
    path_stack: Vec<(String, String)>,
    current_files: Vec<DriveFile>,
    selected_ids: Vec<String>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self {
            path_stack: vec![("root".to_string(), "My Drive".to_string())],
            current_files: Vec::new(),
            selected_ids: Vec::new(),
        }
    }
}

impl BrowserState {
    fn current_folder_id(&self) -> String {
        self.path_stack
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "root".to_string())
    }

    fn current_folder_name(&self) -> String {
        self.path_stack
            .last()
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| "My Drive".to_string())
    }

    fn breadcrumb(&self) -> String {
        self.path_stack
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

pub fn run_app() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();

    app.connect_activate(|app| {
        if let Some(win) = app.active_window() {
            win.present();
            return;
        }
        build_ui(app);
    });

    app.run()
}

fn build_ui(app: &adw::Application) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to start tokio runtime");

    let logs_dir = AppConfig::logs_dir().unwrap_or_else(|_| PathBuf::from("/tmp/mintdrive-logs"));
    let logger = AppLogger::new(logs_dir).expect("Failed to initialize logger");
    logger.info("App", "Starting MintDrive (Rust + GTK4 for Linux Mint)");

    let config = AppConfig::load().unwrap_or_default();
    let db_path = AppConfig::state_db_path().unwrap_or_else(|_| PathBuf::from("/tmp/mintdrive.db"));
    let store = StateStore::open(&db_path).expect("Failed to open SQLite state store");

    // Crash recovery: reset any interrupted in-flight transfers to Paused so they can resume safely
    if let Ok(recovered) = store.recover_interrupted_items() {
        if recovered > 0 {
            logger.warn(
                "Recovery",
                format!(
                    "Recovered {recovered} interrupted transfer(s) from previous session — click 'Resume Pending' to verify integrity and continue."
                ),
            );
        }
    }

    let auth = AuthManager::new(logger.clone()).expect("Failed to init AuthManager");
    let initial_account = rt
        .block_on(auth.initialize(config.oauth_client_path.as_deref()))
        .ok()
        .flatten();

    let drive_client = Arc::new(GoogleDriveClient::new(auth.clone()).expect("Failed to init Drive client"));
    let engine_settings = EngineSettings {
        chunk_size_bytes: config.chunk_size_bytes,
        max_retries: config.max_retries,
        retry_base_delay_ms: 800,
        conflict_policy: config.conflict_policy,
    };
    let engine = TransferEngine::new(drive_client, store.clone(), logger.clone(), engine_settings);
    engine.set_master_connected(config.master_connected);

    let initial_connected = config.master_connected;
    let initial_theme = match std::env::var("MINTDRIVE_THEME").ok().as_deref() {
        Some("dark") => AppTheme::Dark,
        Some("pink") => AppTheme::PowderSparklePink,
        Some("light") => AppTheme::Light,
        _ => config.theme,
    };

    // Register a single application-wide CssProvider for instant theme switching
    let theme_provider = gtk::CssProvider::new();
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &theme_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    apply_theme(initial_theme, &theme_provider);

    let shared = Arc::new(SharedApp {
        rt,
        config: Arc::new(Mutex::new(config)),
        auth,
        engine,
        store,
        logger: logger.clone(),
    });

    // Spawn Cinnamon-compatible system tray
    let tray = spawn_tray(initial_connected, logger.clone());
    let tray_connected_flag = Arc::clone(&tray.connected);
    let tray_paused_flag = Arc::clone(&tray.paused);

    // Main window
    let toast_overlay = adw::ToastOverlay::new();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("MintDrive — Google Drive Sync")
        .default_width(1040)
        .default_height(720)
        .content(&toast_overlay)
        .build();

    // Background mode close handler: hide to tray if background_mode is enabled
    {
        let shared = Arc::clone(&shared);
        window.connect_close_request(move |win| {
            let bg = shared.config.lock().unwrap().background_mode;
            if bg {
                shared
                    .logger
                    .info("App", "Window hidden to background system tray.");
                win.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }

    // ViewStack + HeaderBar
    let view_stack = adw::ViewStack::new();
    let view_switcher = adw::ViewSwitcher::builder()
        .stack(&view_stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();

    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&view_switcher));

    // Left header: Account / Sign in with Google button
    let auth_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let sign_in_btn = gtk::Button::with_label("Sign in with Google");
    sign_in_btn.add_css_class("suggested-action");
    let account_label = gtk::Label::new(None);
    account_label.add_css_class("caption");
    let sign_out_btn = gtk::Button::with_label("Sign Out");
    sign_out_btn.add_css_class("flat");
    sign_out_btn.set_visible(false);

    if let Some(ref acct) = initial_account {
        sign_in_btn.set_visible(false);
        account_label.set_text(&acct.account_email);
        sign_out_btn.set_visible(true);
    }

    auth_box.append(&sign_in_btn);
    auth_box.append(&account_label);
    auth_box.append(&sign_out_btn);
    header.pack_start(&auth_box);

    // Right header: Master Connect / Disconnect Switch
    let master_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let master_label = gtk::Label::new(Some(if initial_connected {
        "Connected"
    } else {
        "Offline"
    }));
    let master_switch = gtk::Switch::new();
    master_switch.set_active(initial_connected);
    master_switch.set_valign(gtk::Align::Center);
    master_switch.set_tooltip_text(Some(
        "Master Switch: turn OFF to completely disconnect syncing and stop all network activity",
    ));
    master_box.append(&master_label);
    master_box.append(&master_switch);
    header.pack_end(&master_box);

    // Master switch handler
    {
        let shared = Arc::clone(&shared);
        let master_label = master_label.clone();
        let tray_connected_flag = Arc::clone(&tray_connected_flag);
        master_switch.connect_state_set(move |_, state| {
            shared.engine.set_master_connected(state);
            tray_connected_flag.store(state, Ordering::SeqCst);
            master_label.set_text(if state { "Connected" } else { "Offline" });
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.master_connected = state;
                let _ = cfg.save();
            }
            glib::Propagation::Proceed
        });
    }

    // Browser state shared between Transfers & Drive Browser tabs
    let browser_state = Rc::new(RefCell::new(BrowserState::default()));

    // =========================================================================
    // TAB 1: TRANSFERS (Real-Time Dashboard)
    // =========================================================================
    let transfers_page = gtk::Box::new(gtk::Orientation::Vertical, 12);
    transfers_page.set_margin_top(16);
    transfers_page.set_margin_bottom(16);
    transfers_page.set_margin_start(16);
    transfers_page.set_margin_end(16);

    // Quick action bar
    let action_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let btn_upload_folder = gtk::Button::with_label("Upload Folder(s) (Recursive)");
    btn_upload_folder.add_css_class("suggested-action");
    let btn_upload_files = gtk::Button::with_label("Upload Selected Files");
    let btn_download_folder = gtk::Button::with_label("Download Current Drive Folder");
    let btn_pause_resume = gtk::Button::with_label("Pause");
    let btn_resume_pending = gtk::Button::with_label("Resume Pending (Verify MD5)");
    action_bar.append(&btn_upload_folder);
    action_bar.append(&btn_upload_files);
    action_bar.append(&btn_download_folder);
    action_bar.append(&btn_pause_resume);
    action_bar.append(&btn_resume_pending);
    transfers_page.append(&action_bar);

    // Live Progress Card
    let status_frame = gtk::Frame::new(Some("Real-Time Transfer State"));
    let status_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    status_box.set_margin_top(12);
    status_box.set_margin_bottom(12);
    status_box.set_margin_start(12);
    status_box.set_margin_end(12);

    let active_file_label = gtk::Label::new(Some("Idle — ready for transfers"));
    active_file_label.set_halign(gtk::Align::Start);
    active_file_label.add_css_class("heading");

    let overall_progress = gtk::ProgressBar::new();
    overall_progress.set_show_text(true);
    overall_progress.set_text(Some("0%"));

    let stats_label = gtk::Label::new(Some("Speed: 0 B/s  |  ETA: --  |  Completed: 0  |  Skipped: 0  |  Failed: 0"));
    stats_label.set_halign(gtk::Align::Start);
    stats_label.add_css_class("caption");

    status_box.append(&active_file_label);
    status_box.append(&overall_progress);
    status_box.append(&stats_label);
    status_frame.set_child(Some(&status_box));
    transfers_page.append(&status_frame);

    // Queue & Recent Transfers List
    let queue_header = gtk::Label::new(Some("Recent & Active File Transfers (SQLite Persisted)"));
    queue_header.set_halign(gtk::Align::Start);
    queue_header.add_css_class("title-4");
    transfers_page.append(&queue_header);

    let items_list = gtk::ListBox::new();
    items_list.add_css_class("boxed-list");
    items_list.set_selection_mode(gtk::SelectionMode::None);
    let items_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&items_list)
        .build();
    transfers_page.append(&items_scroll);

    // =========================================================================
    // TAB 2: DRIVE BROWSER
    // =========================================================================
    let browser_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    browser_page.set_margin_top(16);
    browser_page.set_margin_bottom(16);
    browser_page.set_margin_start(16);
    browser_page.set_margin_end(16);

    let browser_toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let btn_up = gtk::Button::with_label("↑ Up");
    let btn_refresh = gtk::Button::with_label("Refresh");
    let breadcrumb_label = gtk::Label::new(Some("My Drive"));
    breadcrumb_label.set_hexpand(true);
    breadcrumb_label.set_halign(gtk::Align::Start);
    breadcrumb_label.add_css_class("heading");
    let btn_dl_selected = gtk::Button::with_label("Download Selected (Files & Folders)");
    let btn_dl_this_folder = gtk::Button::with_label("Download This Folder (Recursive)");
    btn_dl_this_folder.add_css_class("suggested-action");

    browser_toolbar.append(&btn_up);
    browser_toolbar.append(&btn_refresh);
    browser_toolbar.append(&breadcrumb_label);
    browser_toolbar.append(&btn_dl_selected);
    browser_toolbar.append(&btn_dl_this_folder);
    browser_page.append(&browser_toolbar);

    let drive_list = gtk::ListBox::new();
    drive_list.add_css_class("boxed-list");
    drive_list.set_selection_mode(gtk::SelectionMode::None);
    let drive_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&drive_list)
        .build();
    browser_page.append(&drive_scroll);

    // =========================================================================
    // TAB 3: SYNC PROFILES
    // =========================================================================
    let sync_page = gtk::Box::new(gtk::Orientation::Vertical, 12);
    sync_page.set_margin_top(16);
    sync_page.set_margin_bottom(16);
    sync_page.set_margin_start(16);
    sync_page.set_margin_end(16);

    let sync_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let mode_dropdown = gtk::DropDown::from_strings(&[
        "Sync: Bidirectional",
        "Sync: Local → Drive",
        "Sync: Drive → Local",
        "Upload Folder (Recursive)",
        "Download Folder (Recursive)",
    ]);
    let btn_add_profile = gtk::Button::with_label("+ Add Sync Pair (Local ↔ Current Drive Folder)");
    btn_add_profile.add_css_class("suggested-action");
    let btn_run_all_sync = gtk::Button::with_label("Sync All Enabled Now");
    sync_bar.append(&mode_dropdown);
    sync_bar.append(&btn_add_profile);
    sync_bar.append(&btn_run_all_sync);
    sync_page.append(&sync_bar);

    let profiles_list = gtk::ListBox::new();
    profiles_list.add_css_class("boxed-list");
    profiles_list.set_selection_mode(gtk::SelectionMode::None);
    let profiles_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&profiles_list)
        .build();
    sync_page.append(&profiles_scroll);

    // =========================================================================
    // TAB 4: DETAILED LOGS
    // =========================================================================
    let logs_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    logs_page.set_margin_top(16);
    logs_page.set_margin_bottom(16);
    logs_page.set_margin_start(16);
    logs_page.set_margin_end(16);

    let log_toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let log_filter = gtk::DropDown::from_strings(&["ALL", "TRANSFER", "INFO", "WARN", "ERROR"]);
    let btn_open_logs = gtk::Button::with_label("Open Log Folder");
    let btn_clear_logs = gtk::Button::with_label("Clear View");
    let log_path_label = gtk::Label::new(Some(&format!(
        "Log file: {}",
        shared.logger.current_log_file().display()
    )));
    log_path_label.set_hexpand(true);
    log_path_label.set_halign(gtk::Align::End);
    log_path_label.add_css_class("caption");

    log_toolbar.append(&log_filter);
    log_toolbar.append(&btn_open_logs);
    log_toolbar.append(&btn_clear_logs);
    log_toolbar.append(&log_path_label);
    logs_page.append(&log_toolbar);

    let log_view = gtk::TextView::new();
    log_view.set_editable(false);
    log_view.set_monospace(true);
    log_view.set_wrap_mode(gtk::WrapMode::WordChar);
    let log_buffer = log_view.buffer();
    let log_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&log_view)
        .build();
    logs_page.append(&log_scroll);

    // Pre-populate existing in-memory log entries
    for entry in shared.logger.recent_entries() {
        append_log_line(&log_buffer, &entry);
    }

    {
        let log_dir = shared.logger.log_dir().to_path_buf();
        btn_open_logs.connect_clicked(move |_| {
            let _ = open::that(&log_dir);
        });
    }
    {
        let log_buffer = log_buffer.clone();
        btn_clear_logs.connect_clicked(move |_| {
            log_buffer.set_text("");
        });
    }

    // =========================================================================
    // TAB 5: SETTINGS
    // =========================================================================
    let settings_page = adw::PreferencesPage::new();

    // Appearance & Theme group
    let appearance_group = adw::PreferencesGroup::builder()
        .title("Appearance &amp; Theme")
        .description("Switch themes instantly — no restart required.")
        .build();

    let theme_row = adw::ComboRow::builder()
        .title("Application Theme")
        .subtitle("Choose System Default, Light, Dark, or Powder Sparkle Pink")
        .model(&gtk::StringList::new(&[
            "System Default",
            "Light",
            "Dark",
            "Powder Sparkle Pink ✨",
        ]))
        .build();
    {
        let idx = match initial_theme {
            AppTheme::System => 0,
            AppTheme::Light => 1,
            AppTheme::Dark => 2,
            AppTheme::PowderSparklePink => 3,
        };
        theme_row.set_selected(idx);
        let shared = Arc::clone(&shared);
        let theme_provider = theme_provider.clone();
        theme_row.connect_selected_notify(move |row| {
            let chosen = match row.selected() {
                1 => AppTheme::Light,
                2 => AppTheme::Dark,
                3 => AppTheme::PowderSparklePink,
                _ => AppTheme::System,
            };
            apply_theme(chosen, &theme_provider);
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.theme = chosen;
                let _ = cfg.save();
            }
            shared
                .logger
                .info("Settings", format!("Theme switched to {:?}", chosen));
        });
    }
    appearance_group.add(&theme_row);
    settings_page.add(&appearance_group);

    // Background & Behavior group
    let bg_group = adw::PreferencesGroup::builder()
        .title("Background &amp; Linux Mint Integration")
        .description("Runs natively on Cinnamon with zero inbound UFW firewall rules required.")
        .build();

    let bg_switch_row = adw::SwitchRow::builder()
        .title("Run in Background (System Tray)")
        .subtitle("Keep MintDrive running in the Cinnamon panel when the window is closed")
        .active(shared.config.lock().unwrap().background_mode)
        .build();
    {
        let shared = Arc::clone(&shared);
        bg_switch_row.connect_active_notify(move |row| {
            let active = row.is_active();
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.background_mode = active;
                let _ = cfg.save();
            }
            shared.logger.info(
                "Settings",
                format!("Background tray mode set to {}", if active { "ON" } else { "OFF" }),
            );
        });
    }
    bg_group.add(&bg_switch_row);

    // Conflict Policy row
    let conflict_row = adw::ComboRow::builder()
        .title("Conflict Resolution Policy")
        .subtitle("Used during Bidirectional Sync when both local and Drive files changed")
        .model(&gtk::StringList::new(&[
            "Overwrite if MD5 differs (newest wins)",
            "Keep newest modified timestamp",
            "Keep both (save conflict copy)",
        ]))
        .build();
    {
        let idx = match shared.config.lock().unwrap().conflict_policy {
            ConflictPolicy::OverwriteIfHashDiffers => 0,
            ConflictPolicy::KeepNewest => 1,
            ConflictPolicy::KeepBoth => 2,
        };
        conflict_row.set_selected(idx);
        let shared = Arc::clone(&shared);
        conflict_row.connect_selected_notify(move |row| {
            let policy = match row.selected() {
                1 => ConflictPolicy::KeepNewest,
                2 => ConflictPolicy::KeepBoth,
                _ => ConflictPolicy::OverwriteIfHashDiffers,
            };
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.conflict_policy = policy;
                let _ = cfg.save();
                shared.engine.update_settings(EngineSettings {
                    chunk_size_bytes: cfg.chunk_size_bytes,
                    max_retries: cfg.max_retries,
                    retry_base_delay_ms: 800,
                    conflict_policy: cfg.conflict_policy,
                });
            }
        });
    }
    bg_group.add(&conflict_row);

    let date_filter_switch_row = adw::SwitchRow::builder()
        .title("Ask Date Filter Before Upload / Sync")
        .subtitle("Show an optional dialog to ignore files modified/created before a chosen date")
        .active(shared.config.lock().unwrap().prompt_date_filter)
        .build();
    {
        let shared = Arc::clone(&shared);
        date_filter_switch_row.connect_active_notify(move |row| {
            let active = row.is_active();
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.prompt_date_filter = active;
                let _ = cfg.save();
            }
            shared.logger.info(
                "Settings",
                format!(
                    "Pre-transfer date filter dialog set to {}",
                    if active { "ON" } else { "OFF" }
                ),
            );
        });
    }
    bg_group.add(&date_filter_switch_row);

    let version_row = adw::ActionRow::builder()
        .title(&format!("MintDrive v{}", env!("CARGO_PKG_VERSION")))
        .subtitle("Update anytime by re-running install.sh — keeps all saved credentials &amp; settings")
        .build();
    bg_group.add(&version_row);

    settings_page.add(&bg_group);

    // Google OAuth Client Credentials group
    let oauth_group = adw::PreferencesGroup::builder()
        .title("Google Drive OAuth Setup (Vivaldi / Default Browser)")
        .description("Import your Google Cloud Desktop OAuth client_secret.json once. Login opens Vivaldi on 127.0.0.1 (UFW &amp; AdGuard-cli safe) and saves your token permanently in Linux Mint's keyring.")
        .build();

    let has_creds = shared.rt.block_on(shared.auth.has_client_credentials());
    let oauth_status_row = adw::ActionRow::builder()
        .title("OAuth Client Configuration")
        .subtitle(if has_creds {
            "Configured (~/.config/mintdrive/client_secret.json)"
        } else {
            "Not configured — click Import to select your client_secret.json"
        })
        .build();
    let btn_import_oauth = gtk::Button::with_label("Import client_secret.json...");
    btn_import_oauth.set_valign(gtk::Align::Center);
    oauth_status_row.add_suffix(&btn_import_oauth);
    oauth_group.add(&oauth_status_row);

    let tutorial_row = adw::ActionRow::builder()
        .title("First-Time Setup Walkthrough")
        .subtitle("Step-by-step 2-minute guide to create &amp; import your Google Cloud Desktop OAuth JSON")
        .build();
    let btn_show_tutorial = gtk::Button::with_label("Open Setup Guide");
    btn_show_tutorial.set_valign(gtk::Align::Center);
    tutorial_row.add_suffix(&btn_show_tutorial);
    oauth_group.add(&tutorial_row);
    settings_page.add(&oauth_group);

    // Assemble tabs into ViewStack (concise labels so they never ellipsize)
    view_stack.add_titled_with_icon(&transfers_page, Some("transfers"), "Transfers", "folder-download-symbolic");
    view_stack.add_titled_with_icon(&browser_page, Some("browser"), "Drive", "folder-remote-symbolic");
    view_stack.add_titled_with_icon(&sync_page, Some("sync"), "Sync", "emblem-synchronizing-symbolic");
    view_stack.add_titled_with_icon(&logs_page, Some("logs"), "Logs", "utilities-terminal-symbolic");
    view_stack.add_titled_with_icon(&settings_page, Some("settings"), "Settings", "emblem-system-symbolic");

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&view_stack));
    toast_overlay.set_child(Some(&toolbar_view));

    // Note: GTK4 widgets are !Send, so we send typed UiEvent values over a channel
    // drained on the GTK main loop every 150ms. This keeps Rust + GTK4 100% thread-safe!
    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<UiEvent>();

    // Helper closure to trigger Drive folder load
    let trigger_drive_load = {
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        move |folder_id: String| {
            if !shared.engine.is_master_connected() {
                let _ = ev_tx.send(UiEvent::Toast("Offline — enable Connect switch to browse Drive".into()));
                return;
            }
            let shared_bg = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            shared.rt.spawn(async move {
                match shared_bg.engine.backend().list_children(&folder_id).await {
                    Ok(files) => {
                        let _ = ev_tx.send(UiEvent::DriveFolderLoaded { files });
                    }
                    Err(e) => {
                        shared_bg.logger.error("Drive", format!("Failed to list folder: {e}"));
                        let _ = ev_tx.send(UiEvent::Toast(format!("Drive error: {e}")));
                    }
                }
            });
        }
    };

    // Helper to rebuild Sync Profiles ListBox
    let rebuild_profiles_ui = {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let profiles_list = profiles_list.clone();
        let ev_tx = ev_tx.clone();
        Rc::new(move || {
            while let Some(child) = profiles_list.first_child() {
                profiles_list.remove(&child);
            }
            let profiles = shared.config.lock().unwrap().sync_profiles.clone();
            if profiles.is_empty() {
                let empty = adw::ActionRow::builder()
                    .title("No sync profiles yet")
                    .subtitle("Browse to a Drive folder, choose a mode above, and click '+ Add Sync Pair'")
                    .build();
                profiles_list.append(&empty);
                return;
            }
            for prof in profiles {
                let row = adw::ActionRow::builder()
                    .title(&prof.name)
                    .subtitle(&format!(
                        "{}  |  {} ↔ Drive: {}",
                        prof.mode.label(),
                        prof.local_path.display(),
                        prof.remote_folder_name
                    ))
                    .build();

                let run_btn = gtk::Button::with_label("Run Now");
                run_btn.set_valign(gtk::Align::Center);
                {
                    let shared = Arc::clone(&shared);
                    let window_ref = window.clone();
                    let prof_clone = prof.clone();
                    let ev_tx = ev_tx.clone();
                    run_btn.connect_clicked(move |_| {
                        let prompt_df = shared.config.lock().unwrap().prompt_date_filter;
                        let start_sync = {
                            let shared = Arc::clone(&shared);
                            let p = prof_clone.clone();
                            let ev_tx = ev_tx.clone();
                            move |date_filter: Option<DateFilter>| {
                                let shared_bg = Arc::clone(&shared);
                                let p = p.clone();
                                let ev_tx = ev_tx.clone();
                                shared.rt.spawn(async move {
                                    let res = shared_bg
                                        .engine
                                        .sync_folders_filtered(
                                            &p.local_path,
                                            &p.remote_folder_id,
                                            &p.remote_folder_name,
                                            p.mode,
                                            date_filter.as_ref(),
                                        )
                                        .await;
                                    match res {
                                        Ok(sum) => {
                                            let _ = ev_tx.send(UiEvent::Toast(format!(
                                                "Profile '{}' finished: {} done, {} skipped/filtered, {} failed",
                                                p.name, sum.completed, sum.skipped, sum.failed
                                            )));
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(UiEvent::Toast(format!("Sync failed: {e}")));
                                        }
                                    }
                                });
                            }
                        };
                        if prompt_df {
                            show_date_filter_dialog(
                                &window_ref,
                                &format!("Sync Profile: {}", prof_clone.name),
                                start_sync,
                            );
                        } else {
                            start_sync(None);
                        }
                    });
                }

                let sw = gtk::Switch::new();
                sw.set_active(prof.enabled);
                sw.set_valign(gtk::Align::Center);
                {
                    let shared = Arc::clone(&shared);
                    let pid = prof.id.clone();
                    sw.connect_state_set(move |_, active| {
                        if let Ok(mut cfg) = shared.config.lock() {
                            if let Some(p) = cfg.sync_profiles.iter_mut().find(|x| x.id == pid) {
                                p.enabled = active;
                            }
                            let _ = cfg.save();
                        }
                        glib::Propagation::Proceed
                    });
                }

                row.add_suffix(&run_btn);
                row.add_suffix(&sw);
                profiles_list.append(&row);
            }
        })
    };
    rebuild_profiles_ui();

    // =========================================================================
    // Wire Up Button Handlers
    // =========================================================================

    // 1. Sign in with Google (opens Vivaldi / default browser)
    {
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        sign_in_btn.connect_clicked(move |_| {
            let shared_bg = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            let _ = ev_tx.send(UiEvent::Toast(
                "Opening your default browser (Vivaldi) for Google Sign-In...".into(),
            ));
            shared.rt.spawn(async move {
                match shared_bg.auth.sign_in_with_browser().await {
                    Ok(tokens) => {
                        let _ = ev_tx.send(UiEvent::SignedIn(tokens.account_email));
                    }
                    Err(e) => {
                        shared_bg.logger.error("Auth", format!("Sign-In failed: {e}"));
                        let _ = ev_tx.send(UiEvent::Toast(format!("Sign-In failed: {e}")));
                    }
                }
            });
        });
    }

    // 2. Sign Out
    {
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        sign_out_btn.connect_clicked(move |_| {
            let shared_bg = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            shared.rt.spawn(async move {
                let _ = shared_bg.auth.sign_out().await;
                let _ = ev_tx.send(UiEvent::SignedOut);
            });
        });
    }

    // 3. Import client_secret.json
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let ev_tx = ev_tx.clone();
        btn_import_oauth.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder()
                .title("Select Google Cloud Desktop client_secret.json")
                .build();
            let shared = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            dialog.open(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        let shared_bg = Arc::clone(&shared);
                        let ev_tx = ev_tx.clone();
                        shared.rt.spawn(async move {
                            match shared_bg.auth.import_client_secret_file(&path).await {
                                Ok(saved) => {
                                    if let Ok(mut cfg) = shared_bg.config.lock() {
                                        cfg.oauth_client_path = Some(saved.clone());
                                        let _ = cfg.save();
                                    }
                                    let _ = ev_tx.send(UiEvent::OAuthImported(
                                        saved.display().to_string(),
                                    ));
                                }
                                Err(e) => {
                                    let _ = ev_tx.send(UiEvent::Toast(format!(
                                        "Invalid client_secret.json: {e}"
                                    )));
                                }
                            }
                        });
                    }
                }
            });
        });
    }

    // 4. Upload Folder(s) (Multi-Folder Selection + Recursive Subfolders + Optional Date Filter)
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let browser_state = Rc::clone(&browser_state);
        let ev_tx = ev_tx.clone();
        btn_upload_folder.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder()
                .title("Select One or More Local Folders to Upload (Includes All Subfolders)")
                .build();
            let shared = Arc::clone(&shared);
            let window_ref = window.clone();
            let remote_parent_id = browser_state.borrow().current_folder_id();
            let ev_tx = ev_tx.clone();
            dialog.select_multiple_folders(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(list) = res {
                    let mut dirs = Vec::new();
                    for i in 0..list.n_items() {
                        if let Some(obj) = list.item(i) {
                            if let Ok(file) = obj.downcast::<gio::File>() {
                                if let Some(p) = file.path() {
                                    dirs.push(p);
                                }
                            }
                        }
                    }
                    if dirs.is_empty() {
                        return;
                    }
                    let dir_count = dirs.len();
                    let prompt_df = shared.config.lock().unwrap().prompt_date_filter;
                    let start_upload = {
                        let shared = Arc::clone(&shared);
                        let remote_parent_id = remote_parent_id.clone();
                        let ev_tx = ev_tx.clone();
                        move |date_filter: Option<DateFilter>| {
                            let shared_bg = Arc::clone(&shared);
                            let dirs_bg = dirs.clone();
                            let remote_parent_bg = remote_parent_id.clone();
                            let ev_tx = ev_tx.clone();
                            shared.rt.spawn(async move {
                                match shared_bg
                                    .engine
                                    .upload_multiple_folders_recursive(
                                        &dirs_bg,
                                        &remote_parent_bg,
                                        date_filter.as_ref(),
                                    )
                                    .await
                                {
                                    Ok(sum) => {
                                        let _ = ev_tx.send(UiEvent::Toast(format!(
                                            "Uploaded {} folder(s): {} done, {} skipped/filtered, {} failed",
                                            dirs_bg.len(),
                                            sum.completed,
                                            sum.skipped,
                                            sum.failed
                                        )));
                                    }
                                    Err(e) => {
                                        let _ = ev_tx.send(UiEvent::Toast(format!("Upload error: {e}")));
                                    }
                                }
                            });
                        }
                    };

                    if prompt_df {
                        show_date_filter_dialog(
                            &window_ref,
                            &format!("Upload {dir_count} Selected Folder(s)"),
                            start_upload,
                        );
                    } else {
                        start_upload(None);
                    }
                }
            });
        });
    }

    // 5. Upload Selected Files (with Optional Date Filter)
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let browser_state = Rc::clone(&browser_state);
        let ev_tx = ev_tx.clone();
        btn_upload_files.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder()
                .title("Select Files to Upload to Current Drive Folder")
                .build();
            let shared = Arc::clone(&shared);
            let window_ref = window.clone();
            let remote_id = browser_state.borrow().current_folder_id();
            let remote_name = browser_state.borrow().current_folder_name();
            let ev_tx = ev_tx.clone();
            dialog.open_multiple(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(list) = res {
                    let mut paths = Vec::new();
                    for i in 0..list.n_items() {
                        if let Some(obj) = list.item(i) {
                            if let Ok(file) = obj.downcast::<gio::File>() {
                                if let Some(p) = file.path() {
                                    paths.push(p);
                                }
                            }
                        }
                    }
                    if paths.is_empty() {
                        return;
                    }
                    let file_count = paths.len();
                    let prompt_df = shared.config.lock().unwrap().prompt_date_filter;
                    let start_upload = {
                        let shared = Arc::clone(&shared);
                        let remote_id = remote_id.clone();
                        let remote_name = remote_name.clone();
                        let ev_tx = ev_tx.clone();
                        move |date_filter: Option<DateFilter>| {
                            let shared_bg = Arc::clone(&shared);
                            let paths_bg = paths.clone();
                            let remote_id_bg = remote_id.clone();
                            let remote_name_bg = remote_name.clone();
                            let ev_tx = ev_tx.clone();
                            shared.rt.spawn(async move {
                                match shared_bg
                                    .engine
                                    .upload_selected_files_filtered(
                                        &paths_bg,
                                        &remote_id_bg,
                                        &remote_name_bg,
                                        date_filter.as_ref(),
                                    )
                                    .await
                                {
                                    Ok(sum) => {
                                        let _ = ev_tx.send(UiEvent::Toast(format!(
                                            "Files uploaded: {} done, {} skipped/filtered, {} failed",
                                            sum.completed, sum.skipped, sum.failed
                                        )));
                                    }
                                    Err(e) => {
                                        let _ = ev_tx.send(UiEvent::Toast(format!("Upload error: {e}")));
                                    }
                                }
                            });
                        }
                    };

                    if prompt_df {
                        show_date_filter_dialog(
                            &window_ref,
                            &format!("Upload {file_count} Selected File(s)"),
                            start_upload,
                        );
                    } else {
                        start_upload(None);
                    }
                }
            });
        });
    }

    // 6. Download Current Drive Folder (Recursive) — shared by both Transfers tab & Browser tab
    let connect_download_folder_btn = |btn: &gtk::Button| {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let browser_state = Rc::clone(&browser_state);
        let ev_tx = ev_tx.clone();
        btn.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder()
                .title("Choose Local Destination Folder (Downloads All Subfolders)")
                .build();
            let shared = Arc::clone(&shared);
            let remote_id = browser_state.borrow().current_folder_id();
            let remote_name = browser_state.borrow().current_folder_name();
            let ev_tx = ev_tx.clone();
            dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(dest) = folder.path() {
                        let shared_bg = Arc::clone(&shared);
                        let ev_tx = ev_tx.clone();
                        shared.rt.spawn(async move {
                            match shared_bg
                                .engine
                                .download_folder_recursive(&remote_id, &remote_name, &dest)
                                .await
                            {
                                Ok(sum) => {
                                    let _ = ev_tx.send(UiEvent::Toast(format!(
                                        "Folder download done: {} downloaded, {} skipped, {} failed",
                                        sum.completed, sum.skipped, sum.failed
                                    )));
                                }
                                Err(e) => {
                                    let _ = ev_tx.send(UiEvent::Toast(format!("Download error: {e}")));
                                }
                            }
                        });
                    }
                }
            });
        });
    };
    connect_download_folder_btn(&btn_download_folder);
    connect_download_folder_btn(&btn_dl_this_folder);

    // 7. Download Selected Files & Multiple Folders from Drive Browser
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let browser_state = Rc::clone(&browser_state);
        let ev_tx = ev_tx.clone();
        btn_dl_selected.connect_clicked(move |_| {
            let selected: Vec<DriveFile> = {
                let bs = browser_state.borrow();
                bs.current_files
                    .iter()
                    .filter(|f| bs.selected_ids.contains(&f.id))
                    .cloned()
                    .collect()
            };
            if selected.is_empty() {
                let _ = ev_tx.send(UiEvent::Toast(
                    "Check one or more files or folders in the list first".into(),
                ));
                return;
            }
            let dialog = gtk::FileDialog::builder()
                .title("Choose Local Folder for Selected Files & Folders")
                .build();
            let shared = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(dest) = folder.path() {
                        let shared_bg = Arc::clone(&shared);
                        let ev_tx = ev_tx.clone();
                        shared.rt.spawn(async move {
                            match shared_bg
                                .engine
                                .download_selected_items(&selected, &dest)
                                .await
                            {
                                Ok(sum) => {
                                    let _ = ev_tx.send(UiEvent::Toast(format!(
                                        "Selected items downloaded: {} done, {} skipped, {} failed",
                                        sum.completed, sum.skipped, sum.failed
                                    )));
                                }
                                Err(e) => {
                                    let _ = ev_tx.send(UiEvent::Toast(format!("Download error: {e}")));
                                }
                            }
                        });
                    }
                }
            });
        });
    }

    // 8. Pause / Resume & Resume Pending (Integrity Check)
    {
        let shared = Arc::clone(&shared);
        let tray_paused_flag = Arc::clone(&tray_paused_flag);
        btn_pause_resume.connect_clicked(move |btn| {
            let next = !shared.engine.is_paused();
            shared.engine.set_paused(next);
            tray_paused_flag.store(next, Ordering::SeqCst);
            btn.set_label(if next { "Resume" } else { "Pause" });
        });
    }
    {
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        btn_resume_pending.connect_clicked(move |_| {
            let shared_bg = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            shared.rt.spawn(async move {
                match shared_bg.engine.resume_pending_items().await {
                    Ok(sum) => {
                        let _ = ev_tx.send(UiEvent::Toast(format!(
                            "Resume finished: {} done, {} skipped, {} failed",
                            sum.completed, sum.skipped, sum.failed
                        )));
                    }
                    Err(e) => {
                        let _ = ev_tx.send(UiEvent::Toast(format!("Resume error: {e}")));
                    }
                }
            });
        });
    }

    // 9. Drive Browser Up & Refresh
    {
        let browser_state = Rc::clone(&browser_state);
        let trigger_drive_load = trigger_drive_load.clone();
        btn_refresh.connect_clicked(move |_| {
            let fid = browser_state.borrow().current_folder_id();
            trigger_drive_load(fid);
        });
    }
    {
        let browser_state = Rc::clone(&browser_state);
        let trigger_drive_load = trigger_drive_load.clone();
        btn_up.connect_clicked(move |_| {
            let fid = {
                let mut bs = browser_state.borrow_mut();
                if bs.path_stack.len() > 1 {
                    bs.path_stack.pop();
                }
                bs.current_folder_id()
            };
            trigger_drive_load(fid);
        });
    }

    // 10. Add Sync Profile & Sync All
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let browser_state = Rc::clone(&browser_state);
        let mode_dropdown = mode_dropdown.clone();
        let rebuild_profiles_ui = Rc::clone(&rebuild_profiles_ui);
        btn_add_profile.connect_clicked(move |_| {
            let mode = match mode_dropdown.selected() {
                0 => TransferMode::SyncBidirectional,
                1 => TransferMode::SyncOneWayUp,
                2 => TransferMode::SyncOneWayDown,
                3 => TransferMode::UploadFolder,
                _ => TransferMode::DownloadFolder,
            };
            let remote_id = browser_state.borrow().current_folder_id();
            let remote_name = browser_state.borrow().current_folder_name();
            let dialog = gtk::FileDialog::builder()
                .title("Select Local Folder for Sync Profile")
                .build();
            let shared = Arc::clone(&shared);
            let rebuild_profiles_ui = Rc::clone(&rebuild_profiles_ui);
            dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(local_path) = folder.path() {
                        let name = local_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Sync Profile")
                            .to_string();
                        let profile = SyncProfile::new(
                            name,
                            local_path,
                            remote_id.clone(),
                            remote_name.clone(),
                            mode,
                        );
                        if let Ok(mut cfg) = shared.config.lock() {
                            cfg.sync_profiles.push(profile);
                            let _ = cfg.save();
                        }
                        rebuild_profiles_ui();
                    }
                }
            });
        });
    }
    {
        let shared = Arc::clone(&shared);
        let window = window.clone();
        let ev_tx = ev_tx.clone();
        btn_run_all_sync.connect_clicked(move |_| {
            let profiles: Vec<SyncProfile> = shared
                .config
                .lock()
                .unwrap()
                .sync_profiles
                .iter()
                .filter(|p| p.enabled)
                .cloned()
                .collect();
            if profiles.is_empty() {
                let _ = ev_tx.send(UiEvent::Toast("No enabled sync profiles to run".into()));
                return;
            }
            let prompt_df = shared.config.lock().unwrap().prompt_date_filter;
            let start_all = {
                let shared = Arc::clone(&shared);
                let ev_tx = ev_tx.clone();
                move |date_filter: Option<DateFilter>| {
                    let shared_bg = Arc::clone(&shared);
                    let profiles_bg = profiles.clone();
                    let ev_tx = ev_tx.clone();
                    shared.rt.spawn(async move {
                        for p in profiles_bg {
                            if !shared_bg.engine.is_master_connected() {
                                break;
                            }
                            let _ = shared_bg
                                .engine
                                .sync_folders_filtered(
                                    &p.local_path,
                                    &p.remote_folder_id,
                                    &p.remote_folder_name,
                                    p.mode,
                                    date_filter.as_ref(),
                                )
                                .await;
                        }
                        let _ = ev_tx.send(UiEvent::Toast("All enabled sync profiles checked".into()));
                    });
                }
            };
            if prompt_df {
                show_date_filter_dialog(&window, "Sync All Enabled Profiles", start_all);
            } else {
                start_all(None);
            }
        });
    }

    // =========================================================================
    // Periodic Background Sync Scheduler (respects Master Disconnect Switch!)
    // =========================================================================
    {
        let shared_bg = Arc::clone(&shared);
        shared.rt.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.tick().await; // skip immediate tick at startup
            loop {
                interval.tick().await;
                if !shared_bg.engine.is_master_connected() || shared_bg.engine.is_paused() {
                    continue;
                }
                if shared_bg.auth.current_account().await.is_none() {
                    continue;
                }
                let profiles: Vec<SyncProfile> = shared_bg
                    .config
                    .lock()
                    .unwrap()
                    .sync_profiles
                    .iter()
                    .filter(|p| p.enabled)
                    .cloned()
                    .collect();
                for p in profiles {
                    if !shared_bg.engine.is_master_connected() || shared_bg.engine.is_paused() {
                        break;
                    }
                    let _ = shared_bg
                        .engine
                        .sync_folders(
                            &p.local_path,
                            &p.remote_folder_id,
                            &p.remote_folder_name,
                            p.mode,
                        )
                        .await;
                }
            }
        });
    }

    // =========================================================================
    // GTK Main-Loop Live Poller (150ms): updates Progress, Logs, Tray, & Events
    // =========================================================================
    let mut log_rx = shared.logger.subscribe();
    let mut last_items_refresh = std::time::Instant::now() - Duration::from_secs(10);

    let win_for_poll = window.clone();
    let app_for_poll = app.clone();
    let shared_for_poll = Arc::clone(&shared);
    let trigger_load_for_poll = trigger_drive_load.clone();

    glib::timeout_add_local(Duration::from_millis(150), move || {
        // 1. Drain tray commands
        while let Ok(cmd) = tray.rx.try_recv() {
            match cmd {
                TrayCommand::ShowWindow => {
                    win_for_poll.set_visible(true);
                    win_for_poll.present();
                }
                TrayCommand::ToggleConnected(state) => {
                    master_switch.set_active(state);
                }
                TrayCommand::TogglePause(p) => {
                    shared_for_poll.engine.set_paused(p);
                    btn_pause_resume.set_label(if p { "Resume" } else { "Pause" });
                }
                TrayCommand::Quit => {
                    app_for_poll.quit();
                }
            }
        }

        // 2. Drain typed UI events
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                UiEvent::Toast(msg) => {
                    toast_overlay.add_toast(adw::Toast::new(&msg));
                }
                UiEvent::SignedIn(email) => {
                    sign_in_btn.set_visible(false);
                    account_label.set_text(&email);
                    sign_out_btn.set_visible(true);
                    toast_overlay.add_toast(adw::Toast::new(&format!("Signed in as {email}")));
                    trigger_load_for_poll("root".to_string());
                }
                UiEvent::SignedOut => {
                    sign_in_btn.set_visible(true);
                    account_label.set_text("");
                    sign_out_btn.set_visible(false);
                    toast_overlay.add_toast(adw::Toast::new("Signed out of Google Drive"));
                }
                UiEvent::OAuthImported(path) => {
                    oauth_status_row.set_subtitle(&format!("Configured ({path})"));
                    toast_overlay.add_toast(adw::Toast::new("Google OAuth client_secret.json imported!"));
                }
                UiEvent::DriveFolderLoaded { files } => {
                    breadcrumb_label.set_text(&browser_state.borrow().breadcrumb());
                    {
                        let mut bs = browser_state.borrow_mut();
                        bs.current_files = files.clone();
                        bs.selected_ids.clear();
                    }
                    while let Some(child) = drive_list.first_child() {
                        drive_list.remove(&child);
                    }
                    for f in files {
                        let row = adw::ActionRow::builder()
                            .title(&f.name)
                            .subtitle(&if f.is_folder() {
                                "Folder (check to include in multi-folder download, or click Open)".to_string()
                            } else {
                                format!(
                                    "{}  |  MD5: {}",
                                    format_bytes(f.size.unwrap_or(0)),
                                    f.md5_checksum.as_deref().unwrap_or("n/a")
                                )
                            })
                            .build();

                        // Both folders and files can be checked for batch download!
                        let chk = gtk::CheckButton::new();
                        chk.set_valign(gtk::Align::Center);
                        let fid_chk = f.id.clone();
                        let bs_chk = Rc::clone(&browser_state);
                        chk.connect_toggled(move |c| {
                            let mut bs = bs_chk.borrow_mut();
                            if c.is_active() {
                                if !bs.selected_ids.contains(&fid_chk) {
                                    bs.selected_ids.push(fid_chk.clone());
                                }
                            } else {
                                bs.selected_ids.retain(|x| x != &fid_chk);
                            }
                        });
                        row.add_prefix(&chk);

                        if f.is_folder() {
                            let open_btn = gtk::Button::with_label("Open →");
                            open_btn.set_valign(gtk::Align::Center);
                            let fid = f.id.clone();
                            let fname = f.name.clone();
                            let bs = Rc::clone(&browser_state);
                            let load_fn = trigger_load_for_poll.clone();
                            open_btn.connect_clicked(move |_| {
                                bs.borrow_mut().path_stack.push((fid.clone(), fname.clone()));
                                load_fn(fid.clone());
                            });
                            row.add_suffix(&open_btn);
                        }
                        drive_list.append(&row);
                    }
                }
            }
        }

        // 4. Update real-time transfer progress card
        let snap = shared_for_poll.engine.current_progress();
        if let Some(ref f) = snap.active_file {
            let arrow = match snap.active_direction {
                Some(TransferDirection::Upload) => "↑ Uploading",
                Some(TransferDirection::Download) => "↓ Downloading",
                None => "Working",
            };
            active_file_label.set_text(&format!("{arrow}: {f}"));
        } else {
            active_file_label.set_text(&snap.status_message);
        }

        let frac = if snap.total_bytes > 0 {
            (snap.transferred_bytes as f64 / snap.total_bytes as f64).clamp(0.0, 1.0)
        } else if snap.total_files > 0 {
            ((snap.completed_files + snap.skipped_files) as f64 / snap.total_files as f64)
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        overall_progress.set_fraction(frac);
        overall_progress.set_text(Some(&format!(
            "{:.1}% ({} / {})",
            frac * 100.0,
            format_bytes(snap.transferred_bytes),
            format_bytes(snap.total_bytes)
        )));

        let eta_str = match snap.eta_seconds {
            Some(s) if s > 0 => format!("{s}s"),
            _ => "--".to_string(),
        };
        stats_label.set_text(&format!(
            "Speed: {}/s  |  ETA: {}  |  Completed: {}  |  Skipped (MD5 match): {}  |  Failed: {}",
            format_bytes(snap.speed_bytes_per_sec as u64),
            eta_str,
            snap.completed_files,
            snap.skipped_files,
            snap.failed_files
        ));

        // 5. Refresh persisted transfer item list every 1 second
        if last_items_refresh.elapsed() >= Duration::from_secs(1) {
            last_items_refresh = std::time::Instant::now();
            if let Ok(recent) = shared_for_poll.store.list_recent_items(50) {
                while let Some(child) = items_list.first_child() {
                    items_list.remove(&child);
                }
                if recent.is_empty() {
                    let row = adw::ActionRow::builder()
                        .title("No transfers yet")
                        .subtitle("Use the action buttons above to upload/download folders or selected files.")
                        .build();
                    items_list.append(&row);
                } else {
                    for item in recent {
                        let dir_icon = match item.direction {
                            TransferDirection::Upload => "↑",
                            TransferDirection::Download => "↓",
                        };
                        let status_badge = match item.status {
                            ItemStatus::Completed => "Verified ✓",
                            ItemStatus::Skipped => "Skipped (MD5 match)",
                            ItemStatus::Transferring => "Transferring...",
                            ItemStatus::Verifying => "Verifying MD5...",
                            ItemStatus::Paused => "Paused",
                            ItemStatus::Pending => "Queued",
                            ItemStatus::CleaningUp => "Cleaning up...",
                            ItemStatus::Failed => "Failed",
                        };
                        let pct = if item.file_size > 0 {
                            (item.bytes_transferred as f64 / item.file_size as f64 * 100.0)
                                .min(100.0)
                        } else {
                            100.0
                        };
                        let sub = if let Some(ref err) = item.error_message {
                            format!(
                                "{}  |  {} ({:.0}%)  |  Error: {}",
                                status_badge,
                                format_bytes(item.file_size),
                                pct,
                                err
                            )
                        } else {
                            format!(
                                "{}  |  {} / {} ({:.0}%)",
                                status_badge,
                                format_bytes(item.bytes_transferred),
                                format_bytes(item.file_size),
                                pct
                            )
                        };
                        let row = adw::ActionRow::builder()
                            .title(&format!("{dir_icon} {}", item.relative_path))
                            .subtitle(&sub)
                            .build();
                        items_list.append(&row);
                    }
                }
            }
        }

        // 6. Stream new log lines into the Detailed Logs view
        let selected_filter = log_filter.selected();
        while let Ok(entry) = log_rx.try_recv() {
            let show = match selected_filter {
                1 => entry.level == LogLevel::Transfer,
                2 => entry.level == LogLevel::Info,
                3 => entry.level == LogLevel::Warn,
                4 => entry.level == LogLevel::Error,
                _ => true,
            };
            if show {
                append_log_line(&log_buffer, &entry);
            }
        }

        glib::ControlFlow::Continue
    });

    // Wire "Open Setup Guide" button in Settings
    {
        let window = window.clone();
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        btn_show_tutorial.connect_clicked(move |_| {
            show_onboarding_tutorial(&window, Arc::clone(&shared), ev_tx.clone());
        });
    }

    // If already signed in on startup and connected, auto-load My Drive root
    if initial_account.is_some() && initial_connected {
        trigger_drive_load("root".to_string());
    }

    window.present();

    // First-open tutorial: automatically show the 2-minute Google OAuth setup walkthrough
    // if the user hasn't completed onboarding yet and hasn't configured client_secret.json.
    let onboarding_done = shared.config.lock().unwrap().onboarding_completed;
    if !onboarding_done && !has_creds {
        show_onboarding_tutorial(&window, Arc::clone(&shared), ev_tx.clone());
    }
}

/// Interactive first-open tutorial baking in the 2-minute Google Cloud Desktop OAuth
/// `client_secret.json` setup guide with direct browser links (opens Vivaldi),
/// inline JSON import, and immediate "Sign in with Google".
fn show_onboarding_tutorial(
    parent: &adw::ApplicationWindow,
    shared: Arc<SharedApp>,
    ev_tx: std::sync::mpsc::Sender<UiEvent>,
) {
    let dialog = adw::Window::builder()
        .title("Welcome to MintDrive — 2-Minute Setup")
        .transient_for(parent)
        .modal(true)
        .default_width(680)
        .default_height(620)
        .build();

    let header = adw::HeaderBar::new();
    let content_box = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content_box.set_margin_top(16);
    content_box.set_margin_bottom(16);
    content_box.set_margin_start(20);
    content_box.set_margin_end(20);

    // Intro banner
    let title_lbl = gtk::Label::new(Some("Connect Your Google Drive (2-Minute One-Time Setup)"));
    title_lbl.add_css_class("title-2");
    title_lbl.set_halign(gtk::Align::Start);
    title_lbl.set_wrap(true);

    let subtitle_lbl = gtk::Label::new(Some(
        "MintDrive is a private, local Linux Mint app — your files and tokens never touch a third-party server. \
         Create a free personal Google Cloud Desktop OAuth key once, then sign in permanently via Vivaldi \
         (UFW & AdGuard-cli friendly: loopback 127.0.0.1 + outbound HTTPS 443 only).",
    ));
    subtitle_lbl.set_halign(gtk::Align::Start);
    subtitle_lbl.set_wrap(true);
    subtitle_lbl.add_css_class("dim-label");

    content_box.append(&title_lbl);
    content_box.append(&subtitle_lbl);

    // Steps PreferencesGroup
    let steps_group = adw::PreferencesGroup::builder()
        .title("Follow These 5 Quick Steps")
        .build();

    let make_step_row = |title: &str, subtitle: &str, btn_label: &str, url: &'static str| {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .build();
        let btn = gtk::Button::with_label(btn_label);
        btn.set_valign(gtk::Align::Center);
        btn.connect_clicked(move |_| {
            let _ = open::that(url);
        });
        row.add_suffix(&btn);
        row
    };

    steps_group.add(&make_step_row(
        "1. Create or Select a Free Google Cloud Project",
        "Open Google Cloud Console in Vivaldi and create a free project (e.g. 'MintDrive'). No billing needed.",
        "Open Console ↗",
        "https://console.cloud.google.com/projectcreate?utm_source=antigravity",
    ));

    steps_group.add(&make_step_row(
        "2. Enable the Google Drive API",
        "In APIs &amp; Services → Library, enable 'Google Drive API' for your project.",
        "Open Drive API ↗",
        "https://console.cloud.google.com/apis/library/drive.googleapis.com?utm_source=antigravity",
    ));

    steps_group.add(&make_step_row(
        "3. Configure OAuth Consent Screen",
        "Choose 'External', set App Name to 'MintDrive', and add your Google email under 'Test users'.",
        "Consent Screen ↗",
        "https://console.cloud.google.com/apis/credentials/consent?utm_source=antigravity",
    ));

    steps_group.add(&make_step_row(
        "4. Create Desktop OAuth Client &amp; Download JSON",
        "Click '+ Create Credentials' → 'OAuth client ID' → Application type: 'Desktop app' → Download JSON (client_secret_*.json).",
        "Open Credentials ↗",
        "https://console.cloud.google.com/apis/credentials?utm_source=antigravity",
    ));

    // Step 5: Inline Import status row
    let already_has_creds = shared.rt.block_on(shared.auth.has_client_credentials());
    let step5_row = adw::ActionRow::builder()
        .title("5. Import client_secret.json &amp; Sign In")
        .subtitle(if already_has_creds {
            "✓ client_secret.json is configured! Click 'Sign in with Google' below to link your account."
        } else {
            "Select the downloaded client_secret_*.json file below — MintDrive saves it securely (mode 0600)."
        })
        .build();
    steps_group.add(&step5_row);

    content_box.append(&steps_group);

    // Footer action bar
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    footer.set_margin_top(6);

    let btn_skip = gtk::Button::with_label("Skip for Now");
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);

    let btn_import = gtk::Button::with_label("Import client_secret.json...");
    if !already_has_creds {
        btn_import.add_css_class("suggested-action");
    }

    let btn_signin = gtk::Button::with_label("Sign in with Google");
    btn_signin.set_sensitive(already_has_creds);
    if already_has_creds {
        btn_signin.add_css_class("suggested-action");
    }

    footer.append(&btn_skip);
    footer.append(&spacer);
    footer.append(&btn_import);
    footer.append(&btn_signin);
    content_box.append(&footer);

    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&content_box)
        .build();

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&scroll));
    dialog.set_content(Some(&toolbar_view));

    // Helper to persist onboarding_completed = true
    let mark_onboarding_done = {
        let shared = Arc::clone(&shared);
        move || {
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.onboarding_completed = true;
                let _ = cfg.save();
            }
        }
    };

    // Skip button
    {
        let dialog = dialog.clone();
        let mark_done = mark_onboarding_done.clone();
        btn_skip.connect_clicked(move |_| {
            mark_done();
            dialog.close();
        });
    }

    // Inline Import client_secret.json button
    {
        let dialog = dialog.clone();
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        let step5_row = step5_row.clone();
        let btn_import_ref = btn_import.clone();
        let btn_signin_ref = btn_signin.clone();
        let mark_done = mark_onboarding_done.clone();

        btn_import.connect_clicked(move |_| {
            let file_dialog = gtk::FileDialog::builder()
                .title("Select Google Cloud Desktop client_secret.json")
                .build();
            let shared = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            let step5_row = step5_row.clone();
            let btn_import_ref = btn_import_ref.clone();
            let btn_signin_ref = btn_signin_ref.clone();
            let mark_done = mark_done.clone();

            file_dialog.open(Some(&dialog), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        let import_res = shared
                            .rt
                            .block_on(shared.auth.import_client_secret_file(&path));
                        match import_res {
                            Ok(saved) => {
                                if let Ok(mut cfg) = shared.config.lock() {
                                    cfg.oauth_client_path = Some(saved.clone());
                                    cfg.onboarding_completed = true;
                                    let _ = cfg.save();
                                }
                                mark_done();
                                step5_row.set_subtitle(
                                    "✓ client_secret.json imported! Click 'Sign in with Google' to open Vivaldi.",
                                );
                                btn_import_ref.remove_css_class("suggested-action");
                                btn_signin_ref.set_sensitive(true);
                                btn_signin_ref.add_css_class("suggested-action");
                                let _ = ev_tx.send(UiEvent::OAuthImported(
                                    saved.display().to_string(),
                                ));
                            }
                            Err(e) => {
                                step5_row.set_subtitle(&format!(
                                    "Invalid file — please select a Google Desktop OAuth JSON ({e})"
                                ));
                                let _ = ev_tx.send(UiEvent::Toast(format!(
                                    "Invalid client_secret.json: {e}"
                                )));
                            }
                        }
                    }
                }
            });
        });
    }

    // Inline Sign in with Google button
    {
        let dialog = dialog.clone();
        let shared = Arc::clone(&shared);
        let ev_tx = ev_tx.clone();
        let mark_done = mark_onboarding_done.clone();
        btn_signin.connect_clicked(move |_| {
            mark_done();
            let shared_bg = Arc::clone(&shared);
            let ev_tx = ev_tx.clone();
            let _ = ev_tx.send(UiEvent::Toast(
                "Opening your default browser (Vivaldi) for Google Sign-In...".into(),
            ));
            shared.rt.spawn(async move {
                match shared_bg.auth.sign_in_with_browser().await {
                    Ok(tokens) => {
                        let _ = ev_tx.send(UiEvent::SignedIn(tokens.account_email));
                    }
                    Err(e) => {
                        shared_bg.logger.error("Auth", format!("Sign-In failed: {e}"));
                        let _ = ev_tx.send(UiEvent::Toast(format!("Sign-In failed: {e}")));
                    }
                }
            });
            dialog.close();
        });
    }

    dialog.present();
}

/// Optional pre-transfer modal dialog allowing the user to ignore files modified or created
/// before a specific calendar date when uploading or syncing.
fn show_date_filter_dialog<F>(parent: &adw::ApplicationWindow, job_title: &str, on_start: F)
where
    F: Fn(Option<DateFilter>) + 'static,
{
    let dialog = adw::Window::builder()
        .title("Transfer Date Filter (Optional)")
        .transient_for(parent)
        .modal(true)
        .default_width(440)
        .default_height(460)
        .build();

    let header = adw::HeaderBar::new();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let title_lbl = gtk::Label::new(Some(job_title));
    title_lbl.add_css_class("title-3");
    title_lbl.set_halign(gtk::Align::Start);
    content.append(&title_lbl);

    let enable_chk = gtk::CheckButton::with_label(
        "Ignore files modified/created before a specific date",
    );
    enable_chk.set_active(false);
    content.append(&enable_chk);

    // Date basis selector (Modified vs Created)
    let basis_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let basis_lbl = gtk::Label::new(Some("Compare using:"));
    let basis_dropdown = gtk::DropDown::from_strings(&[
        "Modified date",
        "Created date (fallback: Modified)",
    ]);
    basis_dropdown.set_hexpand(true);
    basis_box.append(&basis_lbl);
    basis_box.append(&basis_dropdown);
    basis_box.set_sensitive(false);
    content.append(&basis_box);

    // Native GTK4 Calendar picker
    let calendar = gtk::Calendar::new();
    calendar.set_sensitive(false);
    content.append(&calendar);

    let summary_lbl = gtk::Label::new(Some("All selected files will be included."));
    summary_lbl.set_halign(gtk::Align::Start);
    summary_lbl.set_wrap(true);
    summary_lbl.add_css_class("dim-label");
    content.append(&summary_lbl);

    let update_summary = {
        let enable_chk = enable_chk.clone();
        let basis_dropdown = basis_dropdown.clone();
        let calendar = calendar.clone();
        let summary_lbl = summary_lbl.clone();
        Rc::new(move || {
            if !enable_chk.is_active() {
                summary_lbl.set_text("All selected files will be included.");
            } else {
                let dt = calendar.date();
                let date_str = format!(
                    "{:04}-{:02}-{:02}",
                    dt.year(),
                    dt.month(),
                    dt.day_of_month()
                );
                let kind = if basis_dropdown.selected() == 1 {
                    "created/modified"
                } else {
                    "modified"
                };
                summary_lbl.set_text(&format!(
                    "Files {kind} strictly before {date_str} will be ignored."
                ));
            }
        })
    };

    {
        let basis_box = basis_box.clone();
        let calendar = calendar.clone();
        let upd = Rc::clone(&update_summary);
        enable_chk.connect_toggled(move |chk| {
            let active = chk.is_active();
            basis_box.set_sensitive(active);
            calendar.set_sensitive(active);
            upd();
        });
    }
    {
        let upd = Rc::clone(&update_summary);
        calendar.connect_day_selected(move |_| {
            upd();
        });
    }
    {
        let upd = Rc::clone(&update_summary);
        basis_dropdown.connect_selected_notify(move |_| {
            upd();
        });
    }

    // Footer buttons
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    footer.set_margin_top(6);
    let btn_cancel = gtk::Button::with_label("Cancel");
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let btn_start = gtk::Button::with_label("Start Transfer");
    btn_start.add_css_class("suggested-action");
    footer.append(&btn_cancel);
    footer.append(&spacer);
    footer.append(&btn_start);
    content.append(&footer);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    dialog.set_content(Some(&toolbar_view));

    {
        let dialog = dialog.clone();
        btn_cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }

    {
        let dialog = dialog.clone();
        let enable_chk = enable_chk.clone();
        let basis_dropdown = basis_dropdown.clone();
        let calendar = calendar.clone();
        let on_start = Rc::new(on_start);
        btn_start.connect_clicked(move |_| {
            let filter = if enable_chk.is_active() {
                let dt = calendar.date();
                let naive = chrono::NaiveDate::from_ymd_opt(
                    dt.year(),
                    dt.month() as u32,
                    dt.day_of_month() as u32,
                )
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|ndt| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc))
                .unwrap_or_else(chrono::Utc::now);
                let basis = if basis_dropdown.selected() == 1 {
                    DateFilterBasis::CreatedOrModified
                } else {
                    DateFilterBasis::Modified
                };
                Some(DateFilter {
                    cutoff_utc: naive,
                    basis,
                })
            } else {
                None
            };
            dialog.close();
            on_start(filter);
        });
    }

    dialog.present();
}

fn append_log_line(buffer: &gtk::TextBuffer, entry: &LogEntry) {
    let mut end = buffer.end_iter();
    buffer.insert(&mut end, &format!("{}\n", entry.format_line()));
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GiB", b / GB)
    } else if b >= MB {
        format!("{:.2} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Applies System, Light, Dark, or Powder Sparkle Pink theme live via Libadwaita StyleManager + GTK4 CSS.
fn apply_theme(theme: AppTheme, provider: &gtk::CssProvider) {
    let style_mgr = adw::StyleManager::default();
    match theme {
        AppTheme::System => {
            style_mgr.set_color_scheme(adw::ColorScheme::Default);
            provider.load_from_string("");
        }
        AppTheme::Light => {
            style_mgr.set_color_scheme(adw::ColorScheme::ForceLight);
            provider.load_from_string("");
        }
        AppTheme::Dark => {
            style_mgr.set_color_scheme(adw::ColorScheme::ForceDark);
            provider.load_from_string(DARK_THEME_CSS);
        }
        AppTheme::PowderSparklePink => {
            style_mgr.set_color_scheme(adw::ColorScheme::ForceLight);
            provider.load_from_string(POWDER_SPARKLE_PINK_CSS);
        }
    }
}

const DARK_THEME_CSS: &str = r#"
@define-color window_bg_color #181a20;
@define-color window_fg_color #e6eaf2;
@define-color headerbar_bg_color #1e2129;
@define-color headerbar_fg_color #eef2fa;
@define-color card_bg_color #222630;
@define-color card_fg_color #e6eaf2;
@define-color view_bg_color #14161b;
@define-color view_fg_color #e6eaf2;
@define-color accent_bg_color #4f8cff;
@define-color accent_color #78aaff;

frame {
    background-color: #222630;
    border: 1px solid #323846;
    border-radius: 12px;
}

textview, textview text {
    background-color: #14161b;
    color: #dbe4f3;
}
"#;

const POWDER_SPARKLE_PINK_CSS: &str = r#"
@define-color window_bg_color #fdeaf2;
@define-color window_fg_color #421d31;
@define-color headerbar_bg_color #f9d5e6;
@define-color headerbar_fg_color #421d31;
@define-color headerbar_border_color #f0b6d1;
@define-color card_bg_color #fff7fb;
@define-color card_fg_color #421d31;
@define-color view_bg_color #fff9fc;
@define-color view_fg_color #421d31;
@define-color popover_bg_color #fff7fb;
@define-color popover_fg_color #421d31;
@define-color dialog_bg_color #fdeaf2;
@define-color dialog_fg_color #421d31;
@define-color accent_bg_color #e05297;
@define-color accent_fg_color #ffffff;
@define-color accent_color #c7387e;

window {
    background-image:
        radial-gradient(circle at 12% 18%, rgba(255, 255, 255, 0.85) 0px, rgba(255, 255, 255, 0.0) 3px),
        radial-gradient(circle at 28% 82%, rgba(255, 255, 255, 0.90) 0px, rgba(255, 255, 255, 0.0) 4px),
        radial-gradient(circle at 72% 14%, rgba(255, 255, 255, 0.88) 0px, rgba(255, 255, 255, 0.0) 3px),
        radial-gradient(circle at 86% 68%, rgba(255, 255, 255, 0.92) 0px, rgba(255, 255, 255, 0.0) 4px),
        radial-gradient(circle at 52% 42%, rgba(255, 232, 245, 0.75) 0px, rgba(255, 232, 245, 0.0) 120px),
        linear-gradient(150deg, #fff1f7 0%, #fce2ee 50%, #f8d0e4 100%);
    color: #421d31;
}

headerbar {
    background-image: linear-gradient(90deg, #fbdbe9 0%, #f7cbe0 50%, #fbdbe9 100%);
    border-bottom: 1px solid #efb3cf;
    box-shadow: 0 2px 8px rgba(224, 82, 151, 0.12);
}

button.suggested-action {
    background-image: linear-gradient(135deg, #ee6aa9 0%, #dc478f 100%);
    color: #ffffff;
    border: 1px solid #d13d85;
    box-shadow: 0 2px 10px rgba(224, 82, 151, 0.30);
}

button.suggested-action:hover {
    background-image: linear-gradient(135deg, #f47cb6 0%, #e4559a 100%);
}

button {
    background-color: #fff2f8;
    color: #4a2037;
    border: 1px solid #f1bed6;
}

button:hover {
    background-color: #fce2ee;
}

switch:checked {
    background-color: #e05297;
    box-shadow: 0 0 8px rgba(224, 82, 151, 0.35);
}

frame {
    background-color: #fff8fc;
    border: 1px solid #f2bfd7;
    border-radius: 14px;
    box-shadow: 0 3px 12px rgba(224, 82, 151, 0.10);
}

list.boxed-list {
    background-color: #fff8fc;
    border: 1px solid #f2bfd7;
    border-radius: 14px;
    box-shadow: 0 3px 12px rgba(224, 82, 151, 0.09);
}

progressbar trough {
    background-color: #f8d8e7;
    border-radius: 999px;
}

progressbar progress {
    background-image: linear-gradient(90deg, #f38bc0 0%, #e05297 60%, #f59ac8 100%);
    border-radius: 999px;
}

textview, textview text {
    background-color: #fff9fc;
    color: #4a2037;
}
"#;

