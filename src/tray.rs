use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{MenuItem, Tray, TrayService};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::logging::AppLogger;

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ShowWindow,
    ToggleConnected(bool),
    TogglePause(bool),
    Quit,
}

struct MintDriveTray {
    tx: mpsc::Sender<TrayCommand>,
    connected: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl Tray for MintDriveTray {
    fn id(&self) -> String {
        "com.mintdrive.app".to_string()
    }

    fn title(&self) -> String {
        "MintDrive".to_string()
    }

    fn icon_name(&self) -> String {
        if self.connected.load(Ordering::SeqCst) {
            "folder-remote-symbolic".to_string()
        } else {
            "network-offline-symbolic".to_string()
        }
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let status = if !self.connected.load(Ordering::SeqCst) {
            "Disconnected (Offline)"
        } else if self.paused.load(Ordering::SeqCst) {
            "Connected — Paused"
        } else {
            "Connected — Active"
        };
        ksni::ToolTip {
            icon_name: self.icon_name(),
            icon_pixmap: Vec::new(),
            title: "MintDrive — Google Drive Sync".to_string(),
            description: status.to_string(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(TrayCommand::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let is_conn = self.connected.load(Ordering::SeqCst);
        let is_paused = self.paused.load(Ordering::SeqCst);

        vec![
            StandardItem {
                label: "Open MintDrive".to_string(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ShowWindow);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Connected (Sync Active)".to_string(),
                checked: is_conn,
                activate: Box::new(|this: &mut Self| {
                    let next = !this.connected.load(Ordering::SeqCst);
                    this.connected.store(next, Ordering::SeqCst);
                    let _ = this.tx.send(TrayCommand::ToggleConnected(next));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Pause Transfers".to_string(),
                checked: is_paused,
                activate: Box::new(|this: &mut Self| {
                    let next = !this.paused.load(Ordering::SeqCst);
                    this.paused.store(next, Ordering::SeqCst);
                    let _ = this.tx.send(TrayCommand::TogglePause(next));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit MintDrive".to_string(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct TrayHandle {
    pub connected: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<TrayCommand>,
}

/// Starts the Cinnamon-compatible StatusNotifierItem tray icon on a background thread.
/// Gracefully no-ops if no D-Bus session / tray host is available (e.g. headless mode).
pub fn spawn_tray(initial_connected: bool, logger: AppLogger) -> TrayHandle {
    let (tx, rx) = mpsc::channel();
    let connected = Arc::new(AtomicBool::new(initial_connected));
    let paused = Arc::new(AtomicBool::new(false));

    let tray = MintDriveTray {
        tx,
        connected: Arc::clone(&connected),
        paused: Arc::clone(&paused),
    };

    std::thread::spawn(move || {
        let service = TrayService::new(tray);
        // On headless systems without D-Bus, spawn_without_dbus_name or run may fail;
        // catch cleanly so the GUI always keeps running.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = service.run();
        }));
        if result.is_err() {
            logger.warn(
                "Tray",
                "System tray host not available in this session; running in standard window mode.",
            );
        }
    });

    TrayHandle {
        connected,
        paused,
        rx,
    }
}
