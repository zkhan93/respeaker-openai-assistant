//! The tray icon: a StatusNotifierItem, which is what Ubuntu's AppIndicator
//! extension, KDE, and most panels render.
//!
//! It is the Linux stand-in for the Mac's menu-bar mark, and carries the same
//! four states. Plain GNOME shows nothing without an extension, which is why
//! the window can do everything the tray can (AD-24).

use gtk::gdk_pixbuf::Pixbuf;
use ksni::blocking::TrayMethods;

const MARK_SVG: &[u8] = include_bytes!("../data/icons/com.nexuscraftlabs.Raneen-symbolic.svg");
const BRAND: [u8; 3] = [0xF5, 0x8B, 0x2E];
const ERROR: [u8; 3] = [0xE0, 0x1B, 0x24];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Idle,
    Listening,
    Thinking,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub enum TrayMsg {
    Open,
    Quit,
}

pub struct Tray {
    look: Look,
    status: String,
    icons: Icons,
    tx: async_channel::Sender<TrayMsg>,
}

/// Pre-rendered pixmaps, one set per look. Rendered once on the GTK thread
/// (pixbuf loading is not something to do on the tray's D-Bus thread) and
/// moved into the tray.
#[derive(Clone)]
struct Icons {
    idle: Vec<ksni::Icon>,
    listening: Vec<ksni::Icon>,
    thinking: Vec<ksni::Icon>,
    error: Vec<ksni::Icon>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "raneen".into()
    }
    fn title(&self) -> String {
        "Raneen".into()
    }
    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        match self.look {
            Look::Idle => self.icons.idle.clone(),
            Look::Listening => self.icons.listening.clone(),
            Look::Thinking => self.icons.thinking.clone(),
            Look::Error => self.icons.error.clone(),
        }
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Raneen".into(),
            description: self.status.clone(),
            ..Default::default()
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send_blocking(TrayMsg::Open);
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: self.status.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Open Raneen".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send_blocking(TrayMsg::Open);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send_blocking(TrayMsg::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct TrayHandle(ksni::blocking::Handle<Tray>);

impl TrayHandle {
    /// `None` when there is no StatusNotifierWatcher on the bus — no tray on
    /// this desktop — which is an ordinary configuration, not an error.
    pub fn spawn(tx: async_channel::Sender<TrayMsg>) -> Option<TrayHandle> {
        let icons = Icons {
            idle: render_set(None, [0xff, 0xff, 0xff]),
            listening: render_set(Some((BRAND, true)), [0xff, 0xff, 0xff]),
            thinking: render_set(Some((BRAND, false)), [0xff, 0xff, 0xff]),
            error: render_set(Some((ERROR, true)), [0xff, 0xff, 0xff]),
        };
        let tray = Tray {
            look: Look::Idle,
            status: "Starting…".into(),
            icons,
            tx,
        };
        match tray.spawn() {
            Ok(handle) => Some(TrayHandle(handle)),
            Err(err) => {
                eprintln!("raneen: no tray on this desktop ({err}); the window carries everything");
                None
            }
        }
    }

    pub fn set(&self, look: Look, status: &str) {
        let status = status.to_string();
        self.0.update(move |tray| {
            tray.look = look;
            tray.status = status;
        });
    }
}

fn render_set(disc: Option<([u8; 3], bool)>, mark: [u8; 3]) -> Vec<ksni::Icon> {
    [22, 32, 48]
        .into_iter()
        .filter_map(|size| render(size, disc, mark))
        .collect()
}

/// One pixmap: an optional disc (filled, or a ring) with the mark on top, as
/// ARGB32 in network byte order, which is what the SNI spec asks for.
fn render(size: i32, disc: Option<([u8; 3], bool)>, mark: [u8; 3]) -> Option<ksni::Icon> {
    let inset = if disc.is_some() {
        size as f64 * 0.22
    } else {
        0.0
    };
    let mark_size = (size as f64 - 2.0 * inset).round() as i32;
    let stream = gtk::gio::MemoryInputStream::from_bytes(&gtk::glib::Bytes::from_static(MARK_SVG));
    let pixbuf = Pixbuf::from_stream_at_scale(
        &stream,
        mark_size,
        mark_size,
        true,
        None::<&gtk::gio::Cancellable>,
    )
    .ok()?;
    let (pw, ph) = (pixbuf.width(), pixbuf.height());
    let stride = pixbuf.rowstride() as usize;
    let channels = pixbuf.n_channels() as usize;
    let pixels = pixbuf.read_pixel_bytes();
    let offset_x = (size - pw) / 2;
    let offset_y = (size - ph) / 2;

    let centre = size as f64 / 2.0;
    let radius = size as f64 / 2.0 - 0.5;
    let ring = (size as f64 * 0.09).max(1.5);
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Background: the disc, antialiased over one pixel.
            let (mut r, mut g, mut b, mut a) = (0.0, 0.0, 0.0, 0.0);
            if let Some((color, filled)) = disc {
                let d =
                    ((x as f64 + 0.5 - centre).powi(2) + (y as f64 + 0.5 - centre).powi(2)).sqrt();
                let outer = (radius - d + 0.5).clamp(0.0, 1.0);
                let coverage = if filled {
                    outer
                } else {
                    outer * (d - (radius - ring) + 0.5).clamp(0.0, 1.0)
                };
                r = color[0] as f64;
                g = color[1] as f64;
                b = color[2] as f64;
                a = coverage;
            }
            // Foreground: the mark's alpha, in `mark`'s colour, over it.
            let (mx, my) = (x - offset_x, y - offset_y);
            if mx >= 0 && my >= 0 && mx < pw && my < ph {
                let i = my as usize * stride + mx as usize * channels;
                let ma = if channels == 4 {
                    pixels[i + 3] as f64 / 255.0
                } else {
                    1.0
                };
                if ma > 0.0 {
                    let out_a = ma + a * (1.0 - ma);
                    let blend = |fg: u8, bg: f64| (fg as f64 * ma + bg * a * (1.0 - ma)) / out_a;
                    r = blend(mark[0], r);
                    g = blend(mark[1], g);
                    b = blend(mark[2], b);
                    a = out_a;
                }
            }
            data.extend_from_slice(&[(a * 255.0) as u8, r as u8, g as u8, b as u8]);
        }
    }
    Some(ksni::Icon {
        width: size,
        height: size,
        data,
    })
}
