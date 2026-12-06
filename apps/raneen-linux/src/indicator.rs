//! The floating indicator: a pill on screen while you dictate.
//!
//! **Why a GNOME Shell extension draws it, not this app.** The Mac shows a
//! floating listening panel; GNOME on Wayland will not let an app do that.
//! There is no always-on-top for clients and no layer-shell in Mutter, and
//! a new window from an app that was not just clicked is stacked *under* the
//! focused one. Worse, a window that did take focus would receive the very
//! keystrokes Raneen is about to type. Only the shell can draw above every
//! window without becoming the focus target, so the drawing lives in a tiny
//! extension (`gnome-extension/`) and this module only says what to draw.
//!
//! The contract is one D-Bus signal on the session bus, emitted from the
//! app's own well-known name:
//!
//! ```text
//! com.nexuscraftlabs.Raneen  /com/nexuscraftlabs/Raneen/Indicator
//!   com.nexuscraftlabs.Raneen.Indicator.Update (s state, s text, d level)
//!     state: listening | thinking | idle | error  (the extension also
//!            understands `done`, which this app no longer sends)
//!     text:  always empty — the pill shows state, never words (the user's
//!            call, 2026-12-05); kept in the signature so a later version
//!            can carry a short label without a format change
//!     level: 0–1, the same scaled level the window's orb uses
//! ```
//!
//! Without the extension the signal goes nowhere and costs nothing, which is
//! the point: the window, tray and earcons still work on every desktop.

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use std::cell::Cell;

pub const PATH: &str = "/com/nexuscraftlabs/Raneen/Indicator";
pub const INTERFACE: &str = "com.nexuscraftlabs.Raneen.Indicator";
pub const EXTENSION_UUID: &str = "raneen-indicator@nexuscraftlabs.com";

pub struct Indicator {
    connection: Option<gio::DBusConnection>,
    enabled: Cell<bool>,
}

impl Indicator {
    pub fn new(connection: Option<gio::DBusConnection>, enabled: bool) -> Indicator {
        Indicator {
            connection,
            enabled: Cell::new(enabled),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if !enabled {
            self.update("idle", "", 0.0);
        }
        self.enabled.set(enabled);
    }

    pub fn update(&self, state: &str, text: &str, level: f64) {
        if !self.enabled.get() {
            return;
        }
        if let Some(connection) = &self.connection {
            let _ = connection.emit_signal(
                None,
                PATH,
                INTERFACE,
                "Update",
                Some(&(state, text, level).to_variant()),
            );
        }
    }
}

/// What GNOME Shell says about the extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionState {
    /// Running: the pill will appear.
    Active,
    /// Installed and seen by the shell, but switched off.
    Inactive,
    /// GNOME's desktop-wide "Use Extensions" switch is off, which disables
    /// every user extension regardless of its own switch — the extension's
    /// toggle then flips in the Extensions app but never turns on.
    AllOff,
    /// The shell does not know it. Either not installed, or installed since
    /// the shell started — GNOME on Wayland only scans for new extensions at
    /// login.
    Missing,
    /// It failed to load (the message is GNOME's), or the shell is too new
    /// for its metadata.
    Broken(String),
    /// Not GNOME Shell (KDE, Sway, …), or the shell is unreachable.
    NoShell,
}

const SHELL: &str = "org.gnome.Shell.Extensions";
const SHELL_PATH: &str = "/org/gnome/Shell/Extensions";

/// GNOME's desktop-wide switch, read from the shell rather than from
/// `disable-user-extensions` so the answer is what the running shell obeys.
async fn user_extensions_enabled(connection: &gio::DBusConnection) -> Option<bool> {
    connection
        .call_future(
            Some(SHELL),
            SHELL_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(SHELL, "UserExtensionsEnabled").to_variant()),
            Some(glib::VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            2000,
        )
        .await
        .ok()
        .and_then(|v| v.child_value(0).as_variant())
        .and_then(|v| v.get::<bool>())
}

pub async fn extension_state(connection: &gio::DBusConnection) -> ExtensionState {
    if user_extensions_enabled(connection).await == Some(false) {
        return ExtensionState::AllOff;
    }
    let reply = connection
        .call_future(
            Some(SHELL),
            SHELL_PATH,
            SHELL,
            "GetExtensionInfo",
            Some(&(EXTENSION_UUID,).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").unwrap()),
            gio::DBusCallFlags::NONE,
            2000,
        )
        .await;
    let Ok(reply) = reply else {
        return ExtensionState::NoShell;
    };
    let info = reply.child_value(0);
    let dict = glib::VariantDict::new(Some(&info));
    // org.gnome.Shell's ExtensionState: 1 ACTIVE, 2 INACTIVE, 3 ERROR,
    // 4 OUT_OF_DATE, 6 INITIALIZED, 7 DEACTIVATING, 8 ACTIVATING. An empty
    // dictionary means the shell has no record of the uuid at all.
    match dict.lookup::<f64>("state").ok().flatten() {
        None => ExtensionState::Missing,
        Some(s) if s == 1.0 || s == 8.0 => ExtensionState::Active,
        Some(s) if s == 3.0 || s == 4.0 => ExtensionState::Broken(
            dict.lookup::<String>("error")
                .ok()
                .flatten()
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "this GNOME version is not supported".into()),
        ),
        Some(_) => ExtensionState::Inactive,
    }
}

/// Switch the extension on — and, when the user asked for it by pressing the
/// button, GNOME's desktop-wide extensions switch with it, since ours cannot
/// run while that is off.
pub async fn enable_extension(connection: &gio::DBusConnection) -> bool {
    if user_extensions_enabled(connection).await == Some(false) {
        let _ = connection
            .call_future(
                Some(SHELL),
                SHELL_PATH,
                "org.freedesktop.DBus.Properties",
                "Set",
                Some(&(SHELL, "UserExtensionsEnabled", true.to_variant()).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                5000,
            )
            .await;
    }
    connection
        .call_future(
            Some(SHELL),
            SHELL_PATH,
            SHELL,
            "EnableExtension",
            Some(&(EXTENSION_UUID,).to_variant()),
            Some(glib::VariantTy::new("(b)").unwrap()),
            gio::DBusCallFlags::NONE,
            5000,
        )
        .await
        .ok()
        .and_then(|v| v.child_value(0).get::<bool>())
        .unwrap_or(false)
}
