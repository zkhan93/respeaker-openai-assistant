//! The controller: owns every piece of state and every side effect.
//!
//! Everything that happens — a core event, a shortcut press, a tray click, a
//! toggle in the window, a download tick — arrives here as one `Msg` on one
//! channel and is handled on the GTK thread, in order. Nothing else mutates
//! state. That single queue is the Linux shell's answer to the class of bug
//! the protocol's ordering rules describe (an indicator stuck lit, or
//! flashing backwards): there is exactly one place the order is decided.

use crate::audio::{self, Capture, Earcon};
use crate::catalog;
use crate::commands;
use crate::config::{CommandArgs, Insertion, Settings, Trigger};
use crate::download::{self, Progress};
use crate::helper::{self, AudioSocket, Helper, HelperMsg};
use crate::indicator::{self, Indicator};
use crate::portal::{self, Keyboard, PortalMsg, Shortcuts};
use crate::protocol::{Command, Event};
use crate::tray::{Look, TrayHandle, TrayMsg};
use crate::window::{BannerSpec, DownloadState, Ui};
use adw::prelude::*;
use gtk::glib;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The release version: stamped by the packaging script from the tag
/// (`RANEEN_VERSION`), else Cargo.toml's for a developer build.
pub const VERSION: &str = match option_env!("RANEEN_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Clone)]
pub enum Msg {
    Helper(Rc<HelperMsg>),
    Portal(Rc<PortalMsg>),
    Tray(TrayMsg),
    Download(String, Rc<Progress>),
    MicFailed(String),
    RestartCore,
    // From the window.
    SetTrigger(Trigger),
    SetModel(String),
    DownloadModel(String),
    CancelDownload(String),
    SetLanguage(String),
    SetDevice(String),
    RefreshDevices,
    SetInsertion(Insertion),
    SetTrailingSpace(bool),
    SetEarcons(bool),
    SetVolume(f64),
    PreviewEarcon,
    SetSilenceFrames(u32),
    SetMaxSeconds(f64),
    SetRunInBackground(bool),
    AllowTyping,
    ConfigureShortcut,
    Toast(String),
    /// GNOME's screen lock went on (true) or off (false).
    ScreenLock(bool),
    /// The desktop ended this keyboard-control session: a screen lock, or
    /// the user pressing Stop on the remote-desktop indicator in the top bar.
    KeyboardClosed(Rc<Keyboard>),
    Quit,
    SetIndicator(bool),
    EnableIndicator,
    // Voice commands (AD-26).
    SetCommandsEnabled(bool),
    SetCommandWord(String),
    DownloadWakeWord(String),
    SetMachineName(String),
    SetCommandLlm(String, String),
    TryCommand,
    TeachCommand(String, String),
    UnlearnCommand(String, String),
    OpenCommandsFile,
}

/// Development switches, for looking at the window without side effects.
#[derive(Default, Clone)]
pub struct Options {
    /// Do not touch portals: no shortcut dialog, no keyboard dialog.
    pub no_portals: bool,
    /// Do not spawn the core.
    pub no_core: bool,
    /// Fill the window with sample content (with `no_core`, for screenshots).
    pub demo: bool,
    /// Open on this pane.
    pub page: Option<String>,
    /// Start without showing the window (autostart).
    pub hidden: bool,
}

struct State {
    settings: Settings,
    socket: Arc<AudioSocket>,
    core_path: Option<PathBuf>,
    helper: Option<Helper>,
    generation: u64,
    ready: bool,
    /// The core has said `armed`/`listen` and not yet `disarmed`/`off`.
    armed: bool,
    /// We have sent `arm` and the core has not yet closed that turn. Not the
    /// same as `armed`: between the command and the event a second press
    /// must not send a second `arm`.
    turn_open: bool,
    capture: Option<Capture>,
    key_held: bool,
    /// Whether the desktop has ever reported a release. GNOME does; a portal
    /// that only reports presses makes hold-to-talk a press-to-stop toggle
    /// instead of a turn that never ends.
    saw_release: bool,
    last_down: Option<Instant>,
    shortcuts: Option<Rc<Shortcuts>>,
    shortcut_text: Option<String>,
    shortcut_error: Option<String>,
    keyboard: Rc<RefCell<Option<Rc<Keyboard>>>>,
    keyboard_error: Option<String>,
    keyboard_asking: bool,
    /// The user stopped keyboard control from the desktop's own menu. Until
    /// they choose "Turn Back On", nothing reconnects it — not even silently
    /// with the restore token, which would put the indicator they just
    /// dismissed straight back in the top bar.
    keyboard_revoked: bool,
    downloads: HashMap<String, Arc<AtomicBool>>,
    download_state: HashMap<String, DownloadState>,
    crashes: Vec<Instant>,
    restart_pending: Option<glib::SourceId>,
    tray: Option<TrayHandle>,
    quitting: bool,
    engine: String,
    /// Transcripts held back until the shortcut is released (see
    /// `on_transcript`).
    pending_typing: Vec<String>,
    locked: bool,
    /// Whether the pill was last told "listening", so level updates in the
    /// gaps of always-listening mode do not summon it.
    pill_listening: bool,
    /// Held for its `Drop`: dropping it unsubscribes.
    _lock_subscription: Option<gtk::gio::SignalSubscription>,
}

pub struct Controller {
    app: adw::Application,
    ui: Ui,
    tx: async_channel::Sender<Msg>,
    type_tx: async_channel::Sender<String>,
    indicator: Indicator,
    options: Options,
    state: RefCell<State>,
}

impl Controller {
    pub fn start(app: &adw::Application, options: Options) -> Rc<Controller> {
        let settings = Settings::load();
        let settings_indicator = settings.floating_indicator;
        let (tx, rx) = async_channel::unbounded::<Msg>();
        let ui = Ui::build(app, &settings, tx.clone());

        let socket = AudioSocket::listen(AudioSocket::default_path())
            .expect("cannot create the audio socket in $XDG_RUNTIME_DIR");
        let (type_tx, type_rx) = async_channel::unbounded::<String>();
        let keyboard: Rc<RefCell<Option<Rc<Keyboard>>>> = Rc::new(RefCell::new(None));

        let controller = Rc::new(Controller {
            app: app.clone(),
            ui,
            tx: tx.clone(),
            type_tx,
            indicator: Indicator::new(app.dbus_connection(), settings_indicator),
            options: options.clone(),
            state: RefCell::new(State {
                settings,
                socket,
                core_path: helper::find_core(),
                helper: None,
                generation: 0,
                ready: false,
                armed: false,
                turn_open: false,
                capture: None,
                key_held: false,
                saw_release: false,
                last_down: None,
                shortcuts: None,
                shortcut_text: None,
                shortcut_error: None,
                keyboard: keyboard.clone(),
                keyboard_error: None,
                keyboard_asking: false,
                keyboard_revoked: false,
                downloads: HashMap::new(),
                download_state: HashMap::new(),
                crashes: Vec::new(),
                restart_pending: None,
                tray: None,
                quitting: false,
                engine: String::new(),
                pending_typing: Vec::new(),
                locked: false,
                pill_listening: false,
                _lock_subscription: None,
            }),
        });

        // The one queue.
        {
            let c = controller.clone();
            glib::spawn_future_local(async move {
                while let Ok(msg) = rx.recv().await {
                    c.handle(msg);
                }
            });
        }
        // Typing is serialised on its own queue: two transcripts arriving
        // close together must not interleave their characters.
        {
            let c = Rc::downgrade(&controller);
            glib::spawn_future_local(async move {
                while let Ok(text) = type_rx.recv().await {
                    let Some(c) = c.upgrade() else { break };
                    c.type_now(&text).await;
                }
            });
        }

        // The screen lock ends the keyboard session and swallows the key
        // release, so a held turn would otherwise stay open — microphone and
        // all — until someone noticed. Seen in practice: 18 minutes.
        if let Some(connection) = app.dbus_connection() {
            let tx = tx.clone();
            let id = connection.subscribe_to_signal(
                Some("org.gnome.ScreenSaver"),
                Some("org.gnome.ScreenSaver"),
                Some("ActiveChanged"),
                Some("/org/gnome/ScreenSaver"),
                None,
                gtk::gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some((active,)) = signal.parameters.get::<(bool,)>() {
                        let _ = tx.send_blocking(Msg::ScreenLock(active));
                    }
                },
            );
            controller.state.borrow_mut()._lock_subscription = Some(id);
        }

        controller.ui.window.connect_close_request({
            let c = Rc::downgrade(&controller);
            move |window| {
                let Some(c) = c.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if c.state.borrow().settings.run_in_background {
                    window.set_visible(false);
                    glib::Propagation::Stop
                } else {
                    c.quit();
                    glib::Propagation::Proceed
                }
            }
        });

        controller.install_actions();
        controller.refresh_devices();
        controller.refresh_models();
        controller.refresh_hint();
        controller.refresh_keyboard();
        controller.ui.set_shortcut(None, None);
        controller.refresh_extension();

        if !options.no_portals {
            let (ptx, prx) = async_channel::unbounded::<PortalMsg>();
            {
                let tx = tx.clone();
                glib::spawn_future_local(async move {
                    while let Ok(msg) = prx.recv().await {
                        let _ = tx.send(Msg::Portal(Rc::new(msg))).await;
                    }
                });
            }
            let c = controller.clone();
            glib::spawn_future_local(async move {
                portal::register().await;
                c.bind_shortcut(ptx).await;
                let (insertion, token) = {
                    let s = c.state.borrow();
                    (
                        s.settings.insertion,
                        s.settings.remote_desktop_token.clone(),
                    )
                };
                // Only reconnect silently. With no token yet, connecting
                // would pop a dialog at launch; the window offers "Allow"
                // instead, so the user asks for it when they want it.
                if insertion == Insertion::Type && token.is_some() {
                    c.connect_keyboard().await;
                }
            });

            let (ttx, trx) = async_channel::unbounded::<TrayMsg>();
            controller.state.borrow_mut().tray = TrayHandle::spawn(ttx);
            let tx2 = tx.clone();
            glib::spawn_future_local(async move {
                while let Ok(msg) = trx.recv().await {
                    let _ = tx2.send(Msg::Tray(msg)).await;
                }
            });
        }

        if options.demo {
            controller.fill_demo();
        } else if !options.no_core {
            controller.start_core();
        }

        if let Some(page) = &options.page {
            controller.ui.select_page(page);
        }
        if !options.hidden {
            controller.ui.window.present();
        }
        controller
    }

    pub fn present(&self) {
        self.ui.window.present();
    }

    fn install_actions(self: &Rc<Self>) {
        let about = gtk::gio::SimpleAction::new("about", None);
        let window = self.ui.window.clone();
        about.connect_activate(move |_, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Raneen")
                .application_icon(portal::APP_ID)
                .version(VERSION)
                .comments("Audio in, text out. Hold a key, speak, and your words are typed where you are working — transcribed on this computer.")
                .license_type(gtk::License::MitX11)
                .build();
            dialog.present(Some(&window));
        });
        self.app.add_action(&about);

        let shortcuts = gtk::gio::SimpleAction::new("shortcuts", None);
        let tx = self.tx.clone();
        shortcuts.connect_activate(move |_, _| {
            let _ = tx.send_blocking(Msg::ConfigureShortcut);
        });
        self.app.add_action(&shortcuts);

        let quit = gtk::gio::SimpleAction::new("quit", None);
        let c = Rc::downgrade(self);
        quit.connect_activate(move |_, _| {
            if let Some(c) = c.upgrade() {
                c.quit();
            }
        });
        self.app.add_action(&quit);
        self.app.set_accels_for_action("app.quit", &["<Control>q"]);
        self.app
            .set_accels_for_action("window.close", &["<Control>w"]);
    }

    // -----------------------------------------------------------------------
    // The queue
    // -----------------------------------------------------------------------

    fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::Helper(m) => match &*m {
                HelperMsg::Event(generation, event) => {
                    if *generation == self.state.borrow().generation {
                        self.on_event(event.clone());
                    }
                }
                HelperMsg::Exited(generation) => self.on_exit(*generation),
            },
            Msg::Portal(m) => self.on_portal(&m),
            Msg::Tray(TrayMsg::Open) => self.present(),
            Msg::Tray(TrayMsg::Quit) => self.quit(),
            Msg::Download(filename, progress) => self.on_download(&filename, &progress),
            Msg::MicFailed(message) => {
                self.close_mic();
                self.ui.toast(&format!("Microphone: {message}"));
                if self.state.borrow().turn_open {
                    self.command(Command::Disarm);
                }
            }
            Msg::RestartCore => {
                self.state.borrow_mut().crashes.clear();
                self.restart_core();
            }
            Msg::SetTrigger(trigger) => {
                if self.state.borrow().settings.trigger == trigger {
                    return;
                }
                self.update_settings(|s| s.set_trigger(trigger));
                self.refresh_hint();
                self.schedule_restart();
            }
            Msg::SetModel(model) => {
                self.update_settings(|s| s.model = model);
                self.refresh_models();
                self.schedule_restart();
            }
            Msg::DownloadModel(filename) => self.start_download(&filename),
            Msg::CancelDownload(filename) => {
                if let Some(flag) = self.state.borrow().downloads.get(&filename) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            Msg::SetLanguage(code) => {
                self.update_settings(|s| s.language = code);
                self.schedule_restart();
            }
            Msg::SetDevice(name) => {
                self.update_settings(|s| s.input_device = name);
                // Reopen on the new device if it is open now.
                if self.state.borrow().capture.is_some() {
                    self.close_mic();
                    self.open_mic();
                }
            }
            Msg::RefreshDevices => self.refresh_devices(),
            Msg::SetInsertion(insertion) => {
                self.update_settings(|s| s.insertion = insertion);
                self.refresh_keyboard();
            }
            Msg::SetTrailingSpace(on) => self.update_settings(|s| s.trailing_space = on),
            Msg::SetEarcons(on) => self.update_settings(|s| s.earcons = on),
            Msg::SetVolume(v) => self.update_settings(|s| s.earcon_volume = v),
            Msg::PreviewEarcon => {
                Earcon::Rising.play(self.state.borrow().settings.earcon_volume);
            }
            Msg::SetSilenceFrames(frames) => {
                self.update_settings(|s| s.silence_frames = frames);
                self.schedule_restart();
            }
            Msg::SetMaxSeconds(seconds) => {
                self.update_settings(|s| s.max_seconds = seconds);
                self.schedule_restart();
            }
            Msg::SetRunInBackground(on) => self.update_settings(|s| s.run_in_background = on),
            Msg::AllowTyping => {
                let c = self.clone();
                glib::spawn_future_local(async move {
                    let had_token = c.state.borrow().settings.remote_desktop_token.is_some();
                    c.connect_keyboard().await;
                    // The user asked, so a dialog is welcome now. If the
                    // stored token no longer restores (GNOME may drop it when
                    // the session is stopped from its menu), `connect_keyboard`
                    // has just forgotten it: ask again, which shows GNOME's
                    // dialog, rather than making them press the button twice.
                    let granted = c.state.borrow().keyboard.borrow().is_some();
                    if had_token && !granted {
                        c.connect_keyboard().await;
                    }
                    // Still refused after a Stop: the question stands, so
                    // ask it again rather than leave a Raneen that hears but
                    // cannot type.
                    let (granted, revoked, asking) = {
                        let s = c.state.borrow();
                        let granted = s.keyboard.borrow().is_some();
                        (granted, s.keyboard_revoked, s.keyboard_asking)
                    };
                    if revoked && !granted && !asking {
                        c.ask_after_keyboard_stopped();
                    }
                });
            }
            Msg::ConfigureShortcut => {
                let shortcuts = self.state.borrow().shortcuts.clone();
                match shortcuts {
                    Some(s) => {
                        let c = self.clone();
                        glib::spawn_future_local(async move {
                            match s.configure().await {
                                Ok(true) => {}
                                Ok(false) => c.open_keyboard_settings(),
                                Err(err) => c.ui.toast(&format!(
                                    "Your desktop could not open its shortcut settings: {err}"
                                )),
                            }
                        });
                    }
                    None => self.open_keyboard_settings(),
                }
            }
            Msg::Toast(text) => self.ui.toast(&text),
            Msg::ScreenLock(locked) => self.on_screen_lock(locked),
            Msg::KeyboardClosed(closed) => self.on_keyboard_closed(&closed),
            Msg::Quit => self.quit(),
            Msg::SetIndicator(on) => {
                self.update_settings(|s| s.floating_indicator = on);
                self.indicator.set_enabled(on);
            }
            Msg::SetCommandsEnabled(on) => {
                self.update_settings(|s| s.commands_enabled = on);
                if on {
                    if let Err(err) = commands::ensure_file() {
                        self.ui
                            .toast(&format!("Could not create the commands file: {err}"));
                    }
                    self.download_word_if_missing();
                }
                self.refresh_commands();
                self.schedule_restart();
            }
            Msg::SetCommandWord(name) => {
                self.update_settings(|s| s.command_word = name);
                if self.state.borrow().settings.commands_enabled {
                    self.download_word_if_missing();
                    self.schedule_restart();
                }
                self.refresh_commands();
            }
            Msg::DownloadWakeWord(name) => self.start_word_download(&name),
            Msg::SetMachineName(name) => {
                self.update_settings(|s| s.machine_name = name.trim().to_string());
                let machine = self.state.borrow().settings.machine();
                self.ui.toast(&format!(
                    "Scripts on this computer see RANEEN_MACHINE={machine}"
                ));
            }
            Msg::SetCommandLlm(url, model) => {
                self.update_settings(|s| {
                    s.command_llm_url = url.trim().to_string();
                    s.command_llm_model = model.trim().to_string();
                });
                if self.state.borrow().settings.commands_enabled {
                    self.schedule_restart();
                }
            }
            Msg::TryCommand => self.try_command(),
            Msg::TeachCommand(command, text) => {
                self.command(Command::Teach { command, text });
            }
            Msg::UnlearnCommand(command, phrase) => {
                self.command(Command::Unlearn { command, phrase });
            }
            Msg::OpenCommandsFile => match commands::ensure_file() {
                Ok(path) => crate::commands_page::open_file(self.ui.window.upcast_ref(), &path),
                Err(err) => self
                    .ui
                    .toast(&format!("Could not create the commands file: {err}")),
            },
            Msg::EnableIndicator => {
                let c = self.clone();
                glib::spawn_future_local(async move {
                    if let Some(connection) = c.app.dbus_connection() {
                        if matches!(
                            indicator::extension_state(&connection).await,
                            indicator::ExtensionState::Inactive | indicator::ExtensionState::AllOff
                        ) {
                            indicator::enable_extension(&connection).await;
                        }
                    }
                    c.refresh_extension();
                });
            }
        }
    }

    /// GNOME's portal is version 1, which has no "configure" call, but every
    /// app's global shortcuts are listed — and rebindable — in Settings ›
    /// Keyboard › View and Customize Shortcuts.
    fn open_keyboard_settings(&self) {
        let launched = gtk::gio::AppInfo::create_from_commandline(
            "gnome-control-center keyboard",
            None,
            gtk::gio::AppInfoCreateFlags::NONE,
        )
        .and_then(|app| app.launch(&[], None::<&gtk::gio::AppLaunchContext>));
        match launched {
            Ok(()) => self
                .ui
                .toast("Find Raneen under View and Customize Shortcuts"),
            Err(_) => self
                .ui
                .toast("Change it in your desktop's keyboard shortcut settings"),
        }
    }

    fn refresh_extension(self: &Rc<Self>) {
        let Some(connection) = self.app.dbus_connection() else {
            self.ui.set_extension(indicator::ExtensionState::NoShell);
            return;
        };
        let c = self.clone();
        glib::spawn_future_local(async move {
            let state = indicator::extension_state(&connection).await;
            c.ui.set_extension(state);
        });
    }

    fn on_screen_lock(self: &Rc<Self>, locked: bool) {
        self.state.borrow_mut().locked = locked;
        if !locked {
            return;
        }
        let had_turn = {
            let mut s = self.state.borrow_mut();
            let had = s.key_held || s.turn_open;
            s.key_held = false;
            // Whatever was waiting to be typed stays in the window's history;
            // typing it after unlock would land in whatever happens to have
            // focus by then.
            s.pending_typing.clear();
            had
        };
        if had_turn {
            self.command(Command::Disarm);
        }
        if !self.wants_continuous() {
            self.close_mic();
        }
        // GNOME ends the keyboard session on lock; drop ours now so the next
        // phrase reconnects instead of failing once first.
        let shared = self.state.borrow().keyboard.clone();
        *shared.borrow_mut() = None;
        self.indicator.update("idle", "", 0.0);
    }

    /// A keyboard session ended. Two causes look identical on the wire:
    ///
    /// * **A screen lock.** Not a decision anyone made, so reconnect silently
    ///   with the restore token on the next phrase, as before.
    /// * **The user pressed Stop** on GNOME's remote-desktop indicator. That
    ///   is a decision, and reconnecting silently would overrule it — the
    ///   indicator would be back the moment they spoke. Typing is what
    ///   Raneen is for, so ask: turn it back on, or quit.
    ///
    /// The lock is told apart by the ScreenSaver signal, which the one-second
    /// delay in `connect_keyboard` gives time to arrive.
    fn on_keyboard_closed(self: &Rc<Self>, closed: &Rc<Keyboard>) {
        let shared = self.state.borrow().keyboard.clone();
        // A newer session has already replaced this one: nothing ended.
        let replaced = shared
            .borrow()
            .as_ref()
            .is_some_and(|k| !Rc::ptr_eq(k, closed));
        if replaced {
            return;
        }
        *shared.borrow_mut() = None;
        if self.state.borrow().locked {
            eprintln!(
                "raneen: the screen lock ended keyboard control; will reconnect on the next phrase"
            );
            return;
        }
        eprintln!(
            "raneen: keyboard control was stopped from the desktop; asking before reconnecting"
        );
        {
            let mut s = self.state.borrow_mut();
            if s.keyboard_revoked {
                return; // already asking
            }
            s.keyboard_revoked = true;
            s.keyboard_error = Some("Turned off from the system menu".into());
            // Held-back text stays in the window's history; it is not typed.
            s.pending_typing.clear();
        }
        self.refresh_keyboard();
        self.ask_after_keyboard_stopped();
    }

    /// Two choices, and no way to dismiss the question without picking one:
    /// a Raneen that listens but cannot type is not a state the user chose.
    fn ask_after_keyboard_stopped(self: &Rc<Self>) {
        let dialog = adw::AlertDialog::builder()
            .heading("Raneen can’t type without keyboard access")
            .body("Keyboard access was turned off from the system menu. Raneen needs it to type what you say into your windows.")
            .can_close(false)
            .build();
        dialog.add_responses(&[("quit", "Quit Raneen"), ("allow", "Turn Back On")]);
        dialog.set_response_appearance("allow", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("allow"));
        let tx = self.tx.clone();
        dialog.connect_response(None, move |dialog, response| {
            // `can_close(false)` blocks every close, including the one a
            // response normally triggers: without this the dialog stays up
            // after "Turn Back On" has already reconnected.
            dialog.force_close();
            let msg = if response == "allow" {
                Msg::AllowTyping
            } else {
                Msg::Quit
            };
            let _ = tx.send_blocking(msg);
        });
        // Running in the background leaves the window hidden; the question
        // needs somewhere to appear.
        self.ui.window.present();
        dialog.present(Some(&self.ui.window));
    }

    fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        let mut state = self.state.borrow_mut();
        f(&mut state.settings);
        state.settings.save();
    }

    // -----------------------------------------------------------------------
    // The core
    // -----------------------------------------------------------------------

    /// The model to run, or `None` with the reason shown in the banner.
    fn model_path(&self) -> Option<String> {
        let wanted = self.state.borrow().settings.model.clone();
        if let Some(model) = catalog::find(&wanted).filter(|m| m.is_installed()) {
            return Some(model.path().display().to_string());
        }
        // The chosen model is not here (deleted, or never fetched): run any
        // installed one rather than nothing, and say so.
        if let Some(model) = catalog::ALL.iter().find(|m| m.is_installed()) {
            self.update_settings(|s| s.model = model.filename.to_string());
            self.refresh_models();
            return Some(model.path().display().to_string());
        }
        None
    }

    fn start_core(self: &Rc<Self>) {
        if self.options.no_core || self.state.borrow().quitting {
            return;
        }
        let Some(binary) = self.state.borrow().core_path.clone() else {
            self.set_problem(
                "Raneen's engine (raneen-core) is missing. Build it with cargo, or set RANEEN_HELPER.",
                None,
            );
            return;
        };
        let Some(model) = self.model_path() else {
            let default = catalog::find(catalog::DEFAULT_MODEL).expect("default in catalogue");
            let downloading = self.state.borrow().downloads.contains_key(default.filename);
            self.set_setup(
                &format!(
                    "Raneen needs a speech model to start. {} is {}.",
                    default.title,
                    default.size_label()
                ),
                if downloading {
                    "Downloading the speech model…"
                } else {
                    "One step to go"
                },
                (!downloading).then(|| {
                    (
                        "Download".to_string(),
                        Msg::DownloadModel(default.filename.into()),
                    )
                }),
            );
            return;
        };
        let (argv, generation, tx) = {
            let mut s = self.state.borrow_mut();
            s.generation += 1;
            s.ready = false;
            s.armed = false;
            s.turn_open = false;
            let socket = s.socket.path().display().to_string();
            let commands = command_args(&s.settings);
            (
                s.settings.argv(Some(&model), &socket, commands.as_ref()),
                s.generation,
                self.tx.clone(),
            )
        };
        let (htx, hrx) = async_channel::unbounded::<HelperMsg>();
        glib::spawn_future_local(async move {
            while let Ok(msg) = hrx.recv().await {
                if tx.send(Msg::Helper(Rc::new(msg))).await.is_err() {
                    break;
                }
            }
        });
        match Helper::spawn(&binary, &argv, generation, htx) {
            Ok(helper) => {
                self.state.borrow_mut().helper = Some(helper);
                self.refresh_commands();
                self.ui.set_starting("Loading the speech model…");
                self.set_tray(Look::Idle, "Starting…");
            }
            Err(err) => self.set_problem(
                &format!("Could not start {}: {err}", binary.display()),
                Some(("Try again".into(), Msg::RestartCore)),
            ),
        }
    }

    /// Stop the running core (if any) and start a fresh one. The generation
    /// bump makes the old process's late events and its exit invisible.
    fn restart_core(self: &Rc<Self>) {
        self.close_mic();
        let helper = {
            let mut s = self.state.borrow_mut();
            s.generation += 1;
            s.key_held = false;
            s.helper.take()
        };
        if let Some(helper) = helper {
            helper.stop();
        }
        self.start_core();
    }

    /// Settings changes arrive in bursts (a spin button held down, a slider
    /// dragged), and each relaunch reloads the model. Wait for a quiet moment.
    fn schedule_restart(self: &Rc<Self>) {
        if let Some(id) = self.state.borrow_mut().restart_pending.take() {
            id.remove();
        }
        let c = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(600), move || {
            if let Some(c) = c.upgrade() {
                c.state.borrow_mut().restart_pending = None;
                c.restart_core();
            }
        });
        self.state.borrow_mut().restart_pending = Some(id);
    }

    fn on_exit(self: &Rc<Self>, generation: u64) {
        let (current, quitting) = {
            let s = self.state.borrow();
            (s.generation == generation, s.quitting)
        };
        if !current || quitting {
            return;
        }
        let Some(mut helper) = self.state.borrow_mut().helper.take() else {
            return;
        };
        self.close_mic();
        let status = helper.try_status();
        let tail: Vec<String> = helper.tail.lock().unwrap().iter().cloned().collect();
        let last = tail.last().cloned().unwrap_or_default();
        eprintln!("raneen: core exited ({status:?}); last stderr: {last}");

        let crashes = {
            let mut s = self.state.borrow_mut();
            let now = Instant::now();
            s.crashes
                .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            s.crashes.push(now);
            s.armed = false;
            s.turn_open = false;
            s.crashes.len()
        };
        // Restart with backoff, and stop after four in a minute: a core that
        // dies on startup would otherwise burn a CPU reloading a model forever.
        if crashes >= 4 {
            let reason = if last.is_empty() {
                "it exited without saying why".to_string()
            } else {
                last
            };
            self.set_problem(
                &format!("Raneen's engine keeps stopping: {reason}"),
                Some(("Try again".into(), Msg::RestartCore)),
            );
            return;
        }
        self.ui.set_look(Look::Error, "Restarting…");
        let delay = [500, 1500, 4000][crashes.saturating_sub(1).min(2)];
        let c = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            if let Some(c) = c.upgrade() {
                if c.state.borrow().helper.is_none() {
                    c.start_core();
                }
            }
        });
    }

    fn command(&self, command: Command) {
        if let Some(helper) = self.state.borrow_mut().helper.as_mut() {
            helper.send(command);
        }
    }

    fn on_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Ready { engine, model } => {
                {
                    let mut s = self.state.borrow_mut();
                    s.ready = true;
                    s.engine = format!("{engine} · {model}");
                }
                self.ui.set_engine(&format!("Running {engine} · {model}"));
                self.clear_problem();
                self.show_idle();
                self.refresh_commands();
                if self.state.borrow().settings.commands_enabled {
                    self.command(Command::ListCommands);
                }
                // AD-23: continuous only when a feature needs continuous
                // audio — here, only "whenever I speak".
                if self.wants_continuous() {
                    self.open_mic();
                }
            }
            Event::State(pattern) => self.on_state(&pattern),
            // The pill carries state and level only, never words: the user
            // wants it as a light, not a second copy of what they said (and
            // words on screen are words a passer-by can read). Partials and
            // transcripts stay in the window.
            Event::Partial(text) => self.ui.set_partial(&text),
            Event::Transcript(text) => self.on_transcript(&text),
            Event::Level(rms) => {
                let level = self.ui.push_levels(&rms);
                if self.state.borrow().pill_listening {
                    self.indicator.update("listening", "", level);
                }
            }
            Event::Error(message) => {
                eprintln!("raneen: core error: {message}");
                self.ui.toast(&message);
            }
            Event::Command {
                name,
                slots,
                text,
                via,
                shape,
                trial,
            } => {
                if trial {
                    self.ui
                        .commands
                        .show_match(&text, &name, &slots, &via, &shape);
                } else {
                    self.run_command(&name, &slots, &text);
                }
            }
            Event::CommandUnmatched {
                text,
                detail,
                shape,
                trial,
                ..
            } => {
                if trial {
                    self.ui.commands.show_unmatched(&text, &detail, &shape);
                } else if !text.trim().is_empty() {
                    self.ui
                        .toast(&format!("Heard “{}” — not a command", text.trim()));
                }
            }
            Event::Commands(listing) => self.ui.commands.set_listing(&listing),
            Event::Pong { .. } | Event::Bye | Event::Other(_) => {}
        }
    }

    // -----------------------------------------------------------------------
    // Voice commands (AD-26)
    // -----------------------------------------------------------------------

    /// A command the core recognised: run its script, with the slots in the
    /// environment. Every machine hears the same command; the script knows
    /// which machine it is on (`RANEEN_MACHINE`) and decides.
    fn run_command(&self, name: &str, slots: &serde_json::Value, text: &str) {
        let described = commands::describe_slots(slots);
        let summary = if described.is_empty() {
            name.to_string()
        } else {
            format!("{name} · {described}")
        };
        eprintln!("raneen: command {summary} ({text:?})");
        let Some(script) = commands::script_for(name) else {
            self.ui.toast(&format!(
                "Heard {summary} — it has no script yet (\"run\" in commands.json)"
            ));
            return;
        };
        self.ui.toast(&format!("▶ {summary}"));
        let machine = self.state.borrow().settings.machine();
        let env = commands::environment(name, slots, text, &machine);
        // The script finishes on a worker thread and `Msg` is not `Send`, so a
        // failure comes back as text on its own channel.
        let (ftx, frx) = async_channel::bounded::<String>(1);
        let tx = self.tx.clone();
        glib::spawn_future_local(async move {
            if let Ok(message) = frx.recv().await {
                let _ = tx.send(Msg::Toast(message)).await;
            }
        });
        let label = name.to_string();
        commands::run(script, env, move |result| match result {
            Ok(()) => eprintln!("raneen: {label} ran"),
            Err(err) => {
                eprintln!("raneen: {label} failed: {err}");
                let _ = ftx.send_blocking(format!("{label} failed: {err}"));
            }
        });
    }

    /// The Try button: one command turn, no wake word, nothing run.
    fn try_command(self: &Rc<Self>) {
        let (ready, enabled) = {
            let s = self.state.borrow();
            (s.ready, s.settings.commands_enabled)
        };
        if !ready || !enabled {
            self.ui.toast("Commands are not running yet");
            return;
        }
        // AD-23: the device opens for the try and closes on the core's
        // closing state, unless something else keeps it open.
        if !self.open_mic() {
            return;
        }
        self.command(Command::Try);
        self.ui.commands.set_listening();
    }

    fn download_word_if_missing(self: &Rc<Self>) {
        let name = self.state.borrow().settings.command_word.clone();
        if let Some(word) = commands::find_word(&name) {
            if !word.is_installed() {
                self.start_word_download(word.name);
            }
        }
    }

    fn start_word_download(self: &Rc<Self>, name: &str) {
        let Some(word) = commands::find_word(name) else {
            return;
        };
        let key = word.download_key();
        if self.state.borrow().downloads.contains_key(&key) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut s = self.state.borrow_mut();
            s.downloads.insert(key.clone(), cancel.clone());
            s.download_state
                .insert(key.clone(), DownloadState::Running(0.0));
        }
        let (ptx, prx) = async_channel::unbounded::<Progress>();
        let tx = self.tx.clone();
        glib::spawn_future_local(async move {
            while let Ok(p) = prx.recv().await {
                let _ = tx.send(Msg::Download(key.clone(), Rc::new(p))).await;
            }
        });
        download::spawn(word.targets(), ptx, cancel);
        self.refresh_commands();
    }

    fn on_word_download(self: &Rc<Self>, name: &str, progress: &Progress) {
        let title = commands::find_word(name).map(|w| w.title).unwrap_or(name);
        match progress {
            Progress::Done => {
                self.ui.toast(&format!("“{title}” is ready"));
                let s = self.state.borrow();
                let restart = s.settings.commands_enabled && s.settings.command_word == name;
                drop(s);
                if restart {
                    self.schedule_restart();
                }
            }
            Progress::Failed(message) => self
                .ui
                .toast(&format!("Could not download “{title}”: {message}")),
            Progress::Cancelled | Progress::Bytes(..) => {}
        }
        self.refresh_commands();
    }

    fn refresh_commands(&self) {
        let s = self.state.borrow();
        let name = s.settings.command_word.clone();
        let installed = commands::find_word(&name).is_some_and(|w| w.is_installed());
        let downloading = commands::find_word(&name).and_then(|w| {
            match s.download_state.get(&w.download_key()) {
                Some(DownloadState::Running(f)) => Some(*f),
                _ => None,
            }
        });
        self.ui.commands.set_word(&name, installed, downloading);
        self.ui
            .commands
            .set_available(s.ready, s.settings.commands_enabled);
    }

    fn on_state(self: &Rc<Self>, pattern: &str) {
        let (earcons, volume) = {
            let s = self.state.borrow();
            (s.settings.earcons, s.settings.earcon_volume)
        };
        if earcons {
            if let Some(earcon) = Earcon::for_pattern(pattern) {
                earcon.play(volume);
            }
        }
        match pattern {
            "armed" | "listen" => {
                self.state.borrow_mut().armed = true;
                // Under "whenever I speak" the core is armed all day; only
                // speech (`listen`) should summon the pill there.
                let vad = self.state.borrow().settings.trigger == Trigger::Vad;
                if pattern == "listen" || !vad {
                    self.state.borrow_mut().pill_listening = true;
                    self.indicator.update("listening", "", 0.0);
                }
                self.ui.set_look(Look::Listening, "Listening…");
                self.set_tray(Look::Listening, "Listening");
            }
            "think" => {
                self.state.borrow_mut().pill_listening = false;
                self.indicator.update("thinking", "", 0.0);
                self.ui.set_look(Look::Thinking, "Transcribing…");
                self.set_tray(Look::Thinking, "Transcribing");
            }
            "disarmed" | "off" => {
                self.state.borrow_mut().pill_listening = false;
                self.indicator.update("idle", "", 0.0);
                let close = {
                    let mut s = self.state.borrow_mut();
                    s.armed = false;
                    s.turn_open = false;
                    // The device closes on the *core's* closing state, not
                    // on key-up: in toggle mode the VAD ends the turn well
                    // after the key came up. A key held again in the
                    // meantime means "keep it open" (AD-23's `keyHeld`).
                    !s.key_held && !self.wants_continuous_with(&s.settings)
                };
                if close {
                    self.close_mic();
                }
                self.show_idle();
            }
            "error" => {
                self.state.borrow_mut().pill_listening = false;
                self.indicator.update("error", "", 0.0);
                self.ui.set_look(Look::Error, "Something went wrong");
                self.set_tray(Look::Error, "Problem — open Raneen");
            }
            _ => {}
        }
    }

    fn on_transcript(self: &Rc<Self>, text: &str) {
        // Rule 5: the transcript, never a partial, is what lands in a document.
        let text = text.trim();
        if text.is_empty() {
            self.ui.set_partial("");
            return;
        }
        self.ui.push_transcript(text);
        // Done means gone: the text is being typed where the user is looking.
        self.indicator.update("idle", "", 0.0);
        let (insertion, space) = {
            let s = self.state.borrow();
            (s.settings.insertion, s.settings.trailing_space)
        };
        if insertion != Insertion::Type {
            return;
        }
        let (granted, can_reconnect, locked) = {
            let s = self.state.borrow();
            let granted = s.keyboard.borrow().is_some();
            (granted, s.settings.remote_desktop_token.is_some(), s.locked)
        };
        if locked {
            return;
        }
        if self.state.borrow().keyboard_revoked {
            self.ui
                .toast("Typing is off — the transcript is here, ready to copy");
            return;
        }
        if !granted && !can_reconnect {
            self.ui
                .toast("Typing is not allowed yet — see Dictation › Keyboard access");
            return;
        }
        let mut out = text.to_string();
        if space {
            out.push(' ');
        }
        let display = gtk::gdk::Display::default();
        let typed = portal::typable(&out, |keysym| match &display {
            Some(d) => {
                use gtk::glib::translate::FromGlib;
                // SAFETY: a gdk::Key is a plain keysym; any u32 is valid.
                let key = unsafe { gtk::gdk::Key::from_glib(keysym) };
                d.map_keyval(key).is_some()
            }
            None => true,
        });
        // **Never type while the shortcut is held.** The portal posts key
        // symbols into the same keyboard state the physical keys are in, so
        // with Super still down every letter becomes Super+letter — and
        // Super+L locks the screen. That is exactly what happened when a
        // long hold reached `--max-seconds` and the core sent a transcript
        // mid-turn. Hold it back until the key is released.
        if self.state.borrow().key_held {
            self.state.borrow_mut().pending_typing.push(typed);
        } else {
            let _ = self.type_tx.send_blocking(typed);
        }
    }

    fn flush_typing(&self) {
        let pending = {
            let mut s = self.state.borrow_mut();
            if s.key_held || s.locked {
                return;
            }
            std::mem::take(&mut s.pending_typing)
        };
        for text in pending {
            let _ = self.type_tx.send_blocking(text);
        }
    }

    /// Type one transcript, reconnecting once if the desktop ended the session
    /// since the last one (it does on screen lock). On a mid-text failure only
    /// the remainder is retried, so nothing is typed twice.
    async fn type_now(self: &Rc<Self>, text: &str) {
        let mut remaining: String = text.to_string();
        for attempt in 0..2 {
            if self.state.borrow().keyboard_revoked {
                return;
            }
            let current = self.state.borrow().keyboard.borrow().clone();
            let keyboard = match current {
                Some(k) => k,
                None => {
                    self.connect_keyboard().await;
                    let reconnected = self.state.borrow().keyboard.borrow().clone();
                    match reconnected {
                        Some(k) => k,
                        None => {
                            self.ui
                                .toast("Could not type — allow keyboard access in Dictation");
                            return;
                        }
                    }
                }
            };
            match keyboard.type_text(&remaining).await {
                Ok(()) => return,
                Err((typed, err)) => {
                    eprintln!("raneen: typing stopped after {typed} characters: {err}");
                    remaining = remaining.chars().skip(typed).collect();
                    let shared = self.state.borrow().keyboard.clone();
                    *shared.borrow_mut() = None;
                    if attempt == 1 {
                        self.ui.toast(&format!("Could not type: {err}"));
                        return;
                    }
                    // The usual reason typing fails mid-text is that the
                    // session just ended, and reconnecting at once would undo
                    // a Stop the user pressed a moment ago. `KeyboardClosed`
                    // arrives a second after the close (see
                    // `connect_keyboard`); wait past it and let it decide.
                    glib::timeout_future(Duration::from_millis(1500)).await;
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // The microphone (AD-23)
    // -----------------------------------------------------------------------

    fn wants_continuous(&self) -> bool {
        self.wants_continuous_with(&self.state.borrow().settings)
    }

    fn wants_continuous_with(&self, settings: &Settings) -> bool {
        // The command word has to be heard to be said, so listening for it
        // keeps the device open — the one thing besides "whenever I speak"
        // that does (AD-23, AD-26).
        settings.trigger == Trigger::Vad || command_args(settings).is_some_and(|c| c.word.is_some())
    }

    /// Open the device. Returns false — and says why — if it cannot be, so a
    /// failed open never becomes an armed turn that hears nothing.
    fn open_mic(self: &Rc<Self>) -> bool {
        if self.state.borrow().capture.is_some() {
            return true;
        }
        let (device, socket, silence) = {
            let s = self.state.borrow();
            (
                s.settings.input_device.clone(),
                s.socket.clone(),
                s.settings.silence_frames,
            )
        };
        let started = Instant::now();
        let tx = self.tx.clone();
        match Capture::open(&device, socket, silence, move |err| {
            let _ = tx.send_blocking(Msg::MicFailed(err));
        }) {
            Ok(capture) => {
                eprintln!(
                    "raneen: microphone opened in {} ms",
                    started.elapsed().as_millis()
                );
                self.state.borrow_mut().capture = Some(capture);
                self.ui.set_mic_open(true, &device);
                true
            }
            Err(err) => {
                self.ui.toast(&format!("Microphone unavailable: {err}"));
                self.set_tray(Look::Error, "Microphone unavailable");
                false
            }
        }
    }

    /// Close the device; dropping `Capture` writes the silence tail.
    fn close_mic(&self) {
        let capture = self.state.borrow_mut().capture.take();
        if capture.is_some() {
            drop(capture);
            self.ui.set_mic_open(false, "");
        }
    }

    // -----------------------------------------------------------------------
    // The shortcut
    // -----------------------------------------------------------------------

    async fn bind_shortcut(self: &Rc<Self>, tx: async_channel::Sender<PortalMsg>) {
        match Shortcuts::bind(tx).await {
            Ok(shortcuts) => self.state.borrow_mut().shortcuts = Some(Rc::new(shortcuts)),
            Err(err) => {
                eprintln!("raneen: {err}");
                self.state.borrow_mut().shortcut_error = Some(err.clone());
                self.ui.set_shortcut(None, Some(&err));
                self.refresh_hint();
            }
        }
    }

    fn on_portal(self: &Rc<Self>, msg: &PortalMsg) {
        match msg {
            PortalMsg::Bound(text) => {
                self.state.borrow_mut().shortcut_text = Some(text.clone());
                self.ui.set_shortcut(Some(text), None);
                self.refresh_hint();
            }
            PortalMsg::Pressed => self.on_key_down(),
            PortalMsg::Released => self.on_key_up(),
        }
    }

    fn on_key_down(self: &Rc<Self>) {
        let (trigger, ready) = {
            let s = self.state.borrow();
            (s.settings.trigger, s.ready)
        };
        if !ready {
            self.ui.toast("Still starting — try again in a moment");
            return;
        }
        match trigger {
            Trigger::Hold => {
                let (held, saw_release, since) = {
                    let s = self.state.borrow();
                    (s.key_held, s.saw_release, s.last_down.map(|t| t.elapsed()))
                };
                if held {
                    // Held already: a repeat from a desktop that reports
                    // releases, or — on one that never has — the second
                    // press of press-to-stop.
                    if !saw_release && since.is_some_and(|d| d > Duration::from_millis(700)) {
                        self.state.borrow_mut().key_held = false;
                        self.command(Command::Disarm);
                    }
                    return;
                }
                {
                    let mut s = self.state.borrow_mut();
                    s.key_held = true;
                    s.last_down = Some(Instant::now());
                }
                // Device first, then arm (AD-23).
                if self.open_mic() {
                    self.state.borrow_mut().turn_open = true;
                    self.command(Command::Arm);
                } else {
                    self.state.borrow_mut().key_held = false;
                }
            }
            Trigger::Toggle => {
                if self.state.borrow().turn_open {
                    self.command(Command::Disarm);
                } else if self.open_mic() {
                    self.state.borrow_mut().turn_open = true;
                    self.command(Command::Arm);
                }
            }
            Trigger::Vad => {}
        }
    }

    fn on_key_up(self: &Rc<Self>) {
        let trigger = {
            let mut s = self.state.borrow_mut();
            s.saw_release = true;
            s.settings.trigger
        };
        if trigger == Trigger::Hold && self.state.borrow().key_held {
            self.state.borrow_mut().key_held = false;
            self.command(Command::Disarm);
        }
        // The portal reports release when the first key of the combination
        // comes up; the modifiers may follow a moment later. Give them time
        // before typing anything that was held back.
        let c = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(400), move || {
            if let Some(c) = c.upgrade() {
                c.flush_typing();
            }
        });
    }

    // -----------------------------------------------------------------------
    // Typing
    // -----------------------------------------------------------------------

    async fn connect_keyboard(self: &Rc<Self>) {
        if self.options.no_portals || self.state.borrow().keyboard_asking {
            return;
        }
        let token = {
            let mut s = self.state.borrow_mut();
            s.keyboard_asking = true;
            s.settings.remote_desktop_token.clone()
        };
        let result = Keyboard::connect(token).await;
        self.state.borrow_mut().keyboard_asking = false;
        match result {
            Ok((keyboard, token)) => {
                let keyboard = Rc::new(keyboard);
                let shared = self.state.borrow().keyboard.clone();
                *shared.borrow_mut() = Some(keyboard.clone());
                {
                    let tx = self.tx.clone();
                    glib::spawn_future_local(async move {
                        keyboard.closed().await;
                        // A screen lock ends the session too, and GNOME's
                        // ActiveChanged comes from another sender, so it may
                        // arrive just after this. Wait for it: a lock must
                        // never be mistaken for the user pressing Stop.
                        glib::timeout_future(Duration::from_secs(1)).await;
                        let _ = tx.send(Msg::KeyboardClosed(keyboard)).await;
                    });
                }
                {
                    let mut s = self.state.borrow_mut();
                    s.keyboard_error = None;
                    s.keyboard_revoked = false;
                }
                if token.is_some() {
                    self.update_settings(|s| s.remote_desktop_token = token);
                }
            }
            Err(err) => {
                eprintln!("raneen: {err}");
                // A stale token is the common failure; forget it so the next
                // "Allow" shows the dialog instead of failing the same way.
                self.update_settings(|s| s.remote_desktop_token = None);
                self.state.borrow_mut().keyboard_error = Some(err);
            }
        }
        self.refresh_keyboard();
    }

    // -----------------------------------------------------------------------
    // Downloads
    // -----------------------------------------------------------------------

    fn start_download(self: &Rc<Self>, filename: &str) {
        let Some(model) = catalog::find(filename).copied() else {
            return;
        };
        if self.state.borrow().downloads.contains_key(filename) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut s = self.state.borrow_mut();
            s.downloads.insert(filename.to_string(), cancel.clone());
            s.download_state
                .insert(filename.to_string(), DownloadState::Running(0.0));
        }
        let (ptx, prx) = async_channel::unbounded::<Progress>();
        let tx = self.tx.clone();
        let name = filename.to_string();
        glib::spawn_future_local(async move {
            while let Ok(p) = prx.recv().await {
                let _ = tx.send(Msg::Download(name.clone(), Rc::new(p))).await;
            }
        });
        download::spawn(vec![download::Target::from(&model)], ptx, cancel);
        self.refresh_models();
        if self.state.borrow().helper.is_none() {
            self.set_setup(
                &format!("Downloading {} ({})…", model.title, model.size_label()),
                "Downloading the speech model…",
                None,
            );
        }
    }

    fn on_download(self: &Rc<Self>, filename: &str, progress: &Progress) {
        let finished = !matches!(progress, Progress::Bytes(..));
        if let Some(word) = filename.strip_prefix("wakeword:") {
            {
                let mut s = self.state.borrow_mut();
                let state = match progress {
                    Progress::Bytes(done, total) => {
                        DownloadState::Running(*done as f64 / (*total).max(1) as f64)
                    }
                    Progress::Failed(message) => DownloadState::Failed(message.clone()),
                    Progress::Done | Progress::Cancelled => DownloadState::None,
                };
                s.download_state.insert(filename.to_string(), state);
                if finished {
                    s.downloads.remove(filename);
                }
            }
            self.on_word_download(word, progress);
            return;
        }
        {
            let mut s = self.state.borrow_mut();
            let state = match progress {
                Progress::Bytes(done, total) => {
                    DownloadState::Running(*done as f64 / *total as f64)
                }
                Progress::Done | Progress::Cancelled => DownloadState::None,
                Progress::Failed(message) => DownloadState::Failed(message.clone()),
            };
            s.download_state.insert(filename.to_string(), state);
            if finished {
                s.downloads.remove(filename);
            }
        }
        self.refresh_models();
        match progress {
            Progress::Done => {
                let title = catalog::find(filename).map(|m| m.title).unwrap_or(filename);
                self.ui.toast(&format!("{title} is ready"));
                // First model on this machine: use it and start.
                if self.state.borrow().helper.is_none() {
                    self.update_settings(|s| s.model = filename.to_string());
                    self.refresh_models();
                    self.start_core();
                }
            }
            Progress::Failed(message) => {
                self.ui.toast(message);
                if self.state.borrow().helper.is_none() {
                    self.start_core(); // re-shows the "needs a model" banner
                }
            }
            Progress::Cancelled => {
                if self.state.borrow().helper.is_none() {
                    self.start_core();
                }
            }
            Progress::Bytes(..) => {}
        }
    }

    // -----------------------------------------------------------------------
    // Presentation
    // -----------------------------------------------------------------------

    fn show_idle(&self) {
        let (trigger, text, ready) = {
            let s = self.state.borrow();
            (s.settings.trigger, s.shortcut_text.clone(), s.ready)
        };
        if !ready {
            return;
        }
        let title = match (trigger, text.as_deref().filter(|t| !t.is_empty())) {
            (Trigger::Vad, _) => "Listening for speech",
            (_, Some(_)) => "Ready when you are",
            (_, None) => "Ready",
        };
        self.ui.set_look(Look::Idle, title);
        self.set_tray(Look::Idle, "Ready");
    }

    fn refresh_hint(&self) {
        let s = self.state.borrow();
        self.ui
            .set_hint(s.settings.trigger, s.shortcut_text.as_deref());
    }

    fn refresh_keyboard(&self) {
        let s = self.state.borrow();
        let granted = s.keyboard.borrow().is_some();
        self.ui.set_keyboard(granted, s.keyboard_error.as_deref());
    }

    fn refresh_models(&self) {
        let s = self.state.borrow();
        self.ui.refresh_models(&s.settings, &s.download_state);
    }

    fn refresh_devices(&self) {
        let names: Vec<String> = audio::input_devices().into_iter().map(|d| d.name).collect();
        let selected = self.state.borrow().settings.input_device.clone();
        self.ui.set_devices(&names, &selected);
    }

    fn set_tray(&self, look: Look, status: &str) {
        if let Some(tray) = self.state.borrow().tray.as_ref() {
            tray.set(look, status);
        }
    }

    fn set_problem(&self, title: &str, button: Option<(String, Msg)>) {
        self.ui.set_banner(Some(BannerSpec {
            title: title.to_string(),
            button,
        }));
        self.ui.set_look(Look::Error, "Not ready yet");
        self.set_tray(Look::Error, "Not ready — open Raneen");
    }

    /// First-run work rather than a fault: the banner, but no red.
    fn set_setup(&self, title: &str, headline: &str, button: Option<(String, Msg)>) {
        self.ui.set_banner(Some(BannerSpec {
            title: title.to_string(),
            button,
        }));
        self.ui.set_setup(headline);
        self.set_tray(Look::Idle, "Setting up — open Raneen");
    }

    fn clear_problem(&self) {
        self.ui.set_banner(None);
    }

    fn quit(&self) {
        {
            let mut s = self.state.borrow_mut();
            s.quitting = true;
            for flag in s.downloads.values() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        self.close_mic();
        if let Some(helper) = self.state.borrow_mut().helper.take() {
            helper.stop();
        }
        self.app.quit();
    }

    /// Sample content for screenshots (`--demo`), so every state of the
    /// window can be looked at without a microphone or a model.
    fn fill_demo(&self) {
        {
            let mut s = self.state.borrow_mut();
            s.ready = true;
            s.shortcut_text = Some("Ctrl+Super+Space".into());
        }
        self.ui.set_shortcut(Some("Ctrl+Super+Space"), None);
        self.ui.set_keyboard(true, None);
        self.ui.set_engine("Running whisper-rs · base.en");
        self.refresh_hint();
        for text in [
            "Remind me to send the quarterly numbers to the team before Friday.",
            "The desk mic should feed whichever machine I'm using.",
            "Raneen is audio in, text out.",
        ] {
            self.ui.push_transcript(text);
        }
        self.ui.set_look(Look::Listening, "Listening…");
        self.ui.push_levels(&[2400, 3000, 2600, 2800]);
        self.ui.set_partial("and the Linux app should look");
        self.ui.set_mic_open(true, "");
        self.ui.push_levels(&[2400, 3000, 2600, 2800]);

        self.ui.commands.set_available(true, true);
        self.ui.commands.set_word("hey_jarvis", true, None);
        self.ui.commands.set_listing(&serde_json::json!({
            "commands": [
                {"name": "kvm_switch",
                 "phrases": ["switch {devices} to {target}", "switch to {target}",
                             "move {devices} to {target}"],
                 "learned": ["give {target} {devices}"]},
                {"name": "volume_set", "phrases": ["volume to {level}"], "learned": []},
                {"name": "lock_screen", "phrases": ["lock screen"], "learned": []},
            ],
            "error": null,
        }));
        self.ui.commands.show_match(
            "Switch the keyboard and mouse and right desktop to Linux.",
            "kvm_switch",
            &serde_json::json!({"devices": ["keyboard", "mouse", "right_monitor"], "target": "linux"}),
            "phrase",
            "switch {devices} to {target}",
        );
    }
}

/// What the core needs to run commands, if they are on: the file (created
/// from the starter if missing) and the command word, when it is installed.
/// Without the word, commands still load — Try works — but nothing listens.
fn command_args(settings: &Settings) -> Option<CommandArgs> {
    if !settings.commands_enabled {
        return None;
    }
    let file = commands::ensure_file().ok()?;
    let word = commands::find_word(&settings.command_word)
        .filter(|w| w.is_installed())
        .map(|w| (w.classifier().display().to_string(), w.name.to_string()));
    Some(CommandArgs {
        file: file.display().to_string(),
        word,
    })
}
