//! The two things Wayland will not let an app do on its own — hear a key
//! while unfocused, and type into another window — done the sanctioned way,
//! through XDG desktop portals (AD-24).
//!
//! * **GlobalShortcuts** gives a shortcut that fires anywhere. `Activated` and
//!   `Deactivated` are press and release, which is what hold-to-talk needs.
//!   The user chooses the final binding in the desktop's own dialog; this app
//!   only proposes one.
//! * **RemoteDesktop** with a keyboard device lets us post key symbols. GNOME
//!   asks once; the restore token saved in settings makes later launches
//!   silent.

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;

pub const APP_ID: &str = "com.nexuscraftlabs.Raneen";
pub const SHORTCUT_ID: &str = "dictate";
/// Proposed, not imposed: GNOME shows it in its dialog and the user may pick
/// another. Ctrl+Super+Space is free on stock GNOME and KDE, unlike
/// Super+Space (input-source switching).
pub const PREFERRED_TRIGGER: &str = "<Control><Super>space";

#[derive(Debug)]
pub enum PortalMsg {
    /// The binding, as the desktop describes it ("Ctrl+Super+Space").
    Bound(String),
    Pressed,
    Released,
}

/// Tell the portal who we are. Required for an unsandboxed app on recent
/// xdg-desktop-portal: without it the portal cannot match us to our
/// `.desktop` file, and GNOME's shortcut dialog has no name to show. Harmless
/// when it fails (older portal, or already registered).
pub async fn register() {
    if let Ok(id) = ashpd::AppID::try_from(APP_ID) {
        if let Err(err) = ashpd::register_host_app(id).await {
            eprintln!("raneen: portal host registration: {err}");
        }
    }
}

/// Holds the shortcut session open for the life of the app. Dropping it
/// closes the session and the shortcut stops firing.
pub struct Shortcuts {
    portal: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
}

impl Shortcuts {
    /// Bind the dictation shortcut and forward its presses to `tx`.
    pub async fn bind(tx: async_channel::Sender<PortalMsg>) -> Result<Shortcuts, String> {
        let portal = GlobalShortcuts::new()
            .await
            .map_err(|e| format!("this desktop offers no global shortcuts: {e}"))?;
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(|e| e.to_string())?;
        let shortcut = NewShortcut::new(SHORTCUT_ID, "Dictate with Raneen")
            .preferred_trigger(PREFERRED_TRIGGER);
        let bound = portal
            .bind_shortcuts(&session, &[shortcut], None, Default::default())
            .await
            .and_then(|request| request.response())
            .map_err(|e| format!("the shortcut was not allowed: {e}"))?;
        let description = bound
            .shortcuts()
            .iter()
            .find(|s| s.id() == SHORTCUT_ID)
            .map(|s| s.trigger_description().to_string())
            .unwrap_or_default();
        let _ = tx.send(PortalMsg::Bound(description)).await;

        let activated = portal
            .receive_activated()
            .await
            .map_err(|e| e.to_string())?
            .map(|a| (a.shortcut_id() == SHORTCUT_ID).then_some(PortalMsg::Pressed));
        let deactivated = portal
            .receive_deactivated()
            .await
            .map_err(|e| e.to_string())?
            .map(|d| (d.shortcut_id() == SHORTCUT_ID).then_some(PortalMsg::Released));
        let changed = portal
            .receive_shortcuts_changed()
            .await
            .map_err(|e| e.to_string())?
            .map(|c| {
                c.shortcuts()
                    .iter()
                    .find(|s| s.id() == SHORTCUT_ID)
                    .map(|s| PortalMsg::Bound(s.trigger_description().to_string()))
            });
        let mut all = futures_util::stream::select(
            Box::pin(activated),
            futures_util::stream::select(Box::pin(deactivated), Box::pin(changed)),
        );
        gtk::glib::spawn_future_local(async move {
            while let Some(item) = all.next().await {
                if let Some(msg) = item {
                    if tx.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        });
        Ok(Shortcuts { portal, session })
    }

    /// Open the desktop's own dialog for changing the binding (portal v2).
    /// Open the desktop's own dialog for changing the binding.
    ///
    /// `ConfigureShortcuts` only exists from version 2 of the portal, and
    /// GNOME 50 ships version 1 — calling it there fails with "requires
    /// version 2". `Ok(false)` means "no dialog here; send the user to the
    /// desktop's settings instead", which on GNOME is Settings › Keyboard,
    /// where every app's global shortcuts are listed and rebindable.
    pub async fn configure(&self) -> Result<bool, String> {
        if self.portal.version() < 2 {
            return Ok(false);
        }
        self.portal
            .configure_shortcuts(&self.session, None, Default::default())
            .await
            .map(|_| true)
            .map_err(|e| e.to_string())
    }
}

/// A granted keyboard. Typing is sequential D-Bus calls, one press and one
/// release per character.
pub struct Keyboard {
    portal: RemoteDesktop,
    session: Session<RemoteDesktop>,
}

impl Keyboard {
    /// Ask for keyboard control. With a valid `token` GNOME grants it without
    /// a dialog. Returns the keyboard and the token to store for next time.
    pub async fn connect(token: Option<String>) -> Result<(Keyboard, Option<String>), String> {
        let portal = RemoteDesktop::new()
            .await
            .map_err(|e| format!("this desktop offers no keyboard control: {e}"))?;
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(|e| e.to_string())?;
        portal
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref()),
            )
            .await
            .and_then(|r| r.response())
            .map_err(|e| e.to_string())?;
        let selected = portal
            .start(&session, None, Default::default())
            .await
            .and_then(|r| r.response())
            .map_err(|e| format!("keyboard control was not allowed: {e}"))?;
        if !selected.devices().contains(DeviceType::KEYBOARD) {
            return Err("keyboard control was not granted".into());
        }
        let token = selected.restore_token().map(str::to_string);
        Ok((Keyboard { portal, session }, token))
    }

    /// Resolves when the desktop ends the session. GNOME ends it when the
    /// screen locks, so a keyboard that worked an hour ago may be gone; the
    /// caller drops it and reconnects silently with the restore token.
    pub async fn closed(&self) {
        if let Ok(mut closed) = self.session.receive_closed().await {
            closed.next().await;
        }
    }

    /// Type `text`. On failure, says how many characters went through, so a
    /// retry can send only the rest.
    pub async fn type_text(&self, text: &str) -> Result<(), (usize, String)> {
        for (typed, ch) in text.chars().enumerate() {
            let keysym = keysym_for(ch) as i32;
            for state in [KeyState::Pressed, KeyState::Released] {
                self.portal
                    .notify_keyboard_keysym(&self.session, keysym, state, Default::default())
                    .await
                    .map_err(|e| (typed, e.to_string()))?;
            }
        }
        Ok(())
    }
}

/// The X keysym for a character.
///
/// Latin-1 keysyms equal their code point; everything else is the Unicode
/// keysym range `0x0100_0000 + code point`. Control characters have dedicated
/// keysyms. The compositor maps keysyms through the *active layout*, so
/// whether a character outside it can be typed is the compositor's call —
/// `typable` below smooths over the common ones whisper produces.
pub fn keysym_for(ch: char) -> u32 {
    match ch {
        '\n' => 0xff0d, // Return
        '\t' => 0xff09, // Tab
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x0100_0000 + ch as u32,
    }
}

/// Replace typographic characters with their plain equivalents when the
/// layout cannot produce them. Whisper emits curly quotes, dashes and
/// ellipses that a US layout has no key for, and a compositor asked for an
/// unmapped keysym silently types nothing — so "it's" would arrive as "its".
pub fn typable(text: &str, in_layout: impl Fn(u32) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if in_layout(keysym_for(ch)) {
            out.push(ch);
            continue;
        }
        match ch {
            '\u{2018}' | '\u{2019}' | '\u{201b}' | '\u{2032}' => out.push('\''),
            '\u{201c}' | '\u{201d}' | '\u{201f}' | '\u{2033}' => out.push('"'),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{a0}' | '\u{2009}' | '\u{202f}' => out.push(' '),
            // Anything else is attempted as is: some compositors remap a
            // spare keycode for it, and dropping it here would guarantee the
            // loss rather than risk it.
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_follow_the_x11_rules() {
        assert_eq!(keysym_for('a'), 0x61);
        assert_eq!(keysym_for('A'), 0x41);
        assert_eq!(keysym_for(' '), 0x20);
        assert_eq!(keysym_for('é'), 0xe9);
        assert_eq!(keysym_for('€'), 0x0100_20ac);
        assert_eq!(keysym_for('\n'), 0xff0d);
    }

    #[test]
    fn typographic_punctuation_falls_back_when_the_layout_lacks_it() {
        let ascii_only = |k: u32| k < 0x80;
        assert_eq!(
            typable(
                "It\u{2019}s \u{201c}done\u{201d} \u{2014} really\u{2026}",
                ascii_only
            ),
            "It's \"done\" - really..."
        );
    }

    #[test]
    fn characters_the_layout_has_are_left_alone() {
        let everything = |_: u32| true;
        assert_eq!(typable("It\u{2019}s", everything), "It\u{2019}s");
    }
}
