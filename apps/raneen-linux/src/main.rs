//! Raneen for Linux — the GTK shell around `raneen-core` (AD-24).
//!
//! ```text
//! raneen                      open the window (or present the running one)
//! raneen --hidden             start in the background (autostart)
//! raneen --page models        open on a pane: home, dictation, commands, microphone, models
//! raneen --demo --no-core --no-portals
//!                             sample content and no side effects — for looking
//!                             at the window (README, "Looking at it")
//! ```

mod app;
mod audio;
mod catalog;
mod commands;
mod commands_page;
mod config;
mod download;
mod helper;
mod indicator;
mod portal;
mod protocol;
mod tray;
mod window;

use adw::prelude::*;
use gtk::glib;
use std::cell::RefCell;
use std::rc::Rc;

const STYLE: &str = include_str!("../data/style.css");
const ICON: &[u8] = include_bytes!("../data/icons/com.nexuscraftlabs.Raneen.svg");
const ICON_SYMBOLIC: &[u8] = include_bytes!("../data/icons/com.nexuscraftlabs.Raneen-symbolic.svg");

fn main() -> glib::ExitCode {
    let mut options = app::Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--hidden" => options.hidden = true,
            "--no-core" => options.no_core = true,
            "--no-portals" => options.no_portals = true,
            "--demo" => options.demo = true,
            "--page" => options.page = args.next(),
            "--version" => {
                println!("raneen {}", app::VERSION);
                return glib::ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "usage: raneen [--hidden] [--page NAME] [--demo] [--no-core] [--no-portals]"
                );
                return glib::ExitCode::SUCCESS;
            }
            other => {
                eprintln!("raneen: unknown argument {other}");
                return glib::ExitCode::FAILURE;
            }
        }
    }

    if let Err(err) = gst::init() {
        eprintln!("raneen: GStreamer is not available: {err}");
        return glib::ExitCode::FAILURE;
    }

    // GApplication makes this single-instance for free: a second `raneen`
    // activates the first, which presents its window, and exits.
    // `--demo` runs non-unique: a preview must neither present the real
    // running instance nor take its bus name, which the indicator extension
    // listens on.
    let flags = if options.demo {
        gtk::gio::ApplicationFlags::NON_UNIQUE
    } else {
        gtk::gio::ApplicationFlags::empty()
    };
    let app = adw::Application::builder()
        .application_id(portal::APP_ID)
        .flags(flags)
        .build();
    let controller: Rc<RefCell<Option<Rc<app::Controller>>>> = Rc::new(RefCell::new(None));

    app.connect_startup(|_| {
        install_style();
        install_icons();
    });
    {
        let controller = controller.clone();
        app.connect_activate(move |app| {
            let existing = controller.borrow().clone();
            match existing {
                Some(c) => c.present(),
                None => {
                    // Held so closing the window does not end the process
                    // when the user chose to keep it running; `quit()`
                    // releases it by quitting the application outright.
                    let guard = app.hold();
                    std::mem::forget(guard);
                    let c = app::Controller::start(app, options.clone());
                    *controller.borrow_mut() = Some(c);
                }
            }
        });
    }
    // GApplication parses argv itself; ours were handled above.
    app.run_with_args::<&str>(&[])
}

fn install_style() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(STYLE);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Make the app icon resolvable by name whether or not it is installed: write
/// the embedded SVGs to `~/.cache/raneen/icons` and add that to the theme's
/// search path. An installed copy in `hicolor` still wins.
fn install_icons() {
    let dir = glib::user_cache_dir().join("raneen").join("icons");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(format!("{}.svg", portal::APP_ID)), ICON);
    let _ = std::fs::write(
        dir.join(format!("{}-symbolic.svg", portal::APP_ID)),
        ICON_SYMBOLIC,
    );
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::IconTheme::for_display(&display).add_search_path(&dir);
    }
}
