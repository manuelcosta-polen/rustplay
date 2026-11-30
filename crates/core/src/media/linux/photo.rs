// Photos sent by an iPhone or Mac ("AirPlay" from the Photos app), shown in a GTK 4 window with a
// cross-fade between pictures.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};
use image::ImageDecoder;

pub use super::player::{PlayerOptions as PhotoOptions, PlayerTexts as PhotoTexts};
use crate::media::ui::{self, UiHandle};
use crate::{Error, Result};

pub const MAX_SIDE: u32 = 4096;
pub const DISSOLVE_SECONDS: f32 = 0.8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    // Premultiplied BGRA, tightly packed.
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    None,
    Dissolve,
}

#[derive(Debug, Clone)]
pub struct Show {
    pub picture: Arc<Picture>,
    pub transition: Transition,
    // Slow zoom lasting this long; not drawn on Linux yet (the picture stays still).
    pub ken_burns: Option<Duration>,
}

pub fn capped_size(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= MAX_SIDE {
        return (width, height);
    }
    let scale = f64::from(MAX_SIDE) / f64::from(longest);
    (
        ((f64::from(width) * scale).round() as u32).max(1),
        ((f64::from(height) * scale).round() as u32).max(1),
    )
}

// Decodes a JPEG or PNG, upright (EXIF orientation applied) and at most MAX_SIDE on its long side.
pub fn decode(data: &[u8]) -> Result<Picture> {
    let reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| Error::Media(format!("foto ilegible: {e}")))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| Error::Media(format!("foto ilegible: {e}")))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| Error::Media(format!("foto ilegible: {e}")))?;
    img.apply_orientation(orientation);
    let (w, h) = capped_size(img.width(), img.height());
    if (w, h) != (img.width(), img.height()) {
        img = img.resize_exact(w, h, image::imageops::FilterType::Triangle);
    }
    let rgba = img.to_rgba8();
    let mut pixels = rgba.into_raw();
    for px in pixels.chunks_exact_mut(4) {
        let a = u16::from(px[3]);
        let (r, g, b) = (u16::from(px[0]), u16::from(px[1]), u16::from(px[2]));
        px[0] = (b * a / 255) as u8;
        px[1] = (g * a / 255) as u8;
        px[2] = (r * a / 255) as u8;
    }
    Ok(Picture {
        width: w,
        height: h,
        pixels,
    })
}

#[derive(Clone)]
struct Widgets {
    window: gtk::Window,
    stack: gtk::Stack,
    front: std::rc::Rc<std::cell::Cell<bool>>,
}

pub struct PhotoViewer {
    closed: Arc<AtomicBool>,
    ui: UiHandle<Widgets>,
}

impl PhotoViewer {
    // Opens the (empty, black) window.
    pub fn open(options: PhotoOptions) -> Result<Self> {
        let closed = Arc::new(AtomicBool::new(false));
        let ui_closed = Arc::clone(&closed);
        let ui = ui::run(move || build(options, ui_closed))??;
        Ok(Self { closed, ui })
    }

    pub fn show(&self, show: Show) {
        let picture = Arc::clone(&show.picture);
        let transition = show.transition;
        self.ui.post(move |w| {
            let bytes = glib::Bytes::from(picture.pixels.as_slice());
            let texture = gdk::MemoryTexture::new(
                picture.width as i32,
                picture.height as i32,
                gdk::MemoryFormat::B8g8r8a8Premultiplied,
                &bytes,
                picture.width as usize * 4,
            );
            let name = if w.front.get() { "b" } else { "a" };
            w.front.set(!w.front.get());
            if let Some(child) = w.stack.child_by_name(name).and_downcast::<gtk::Picture>() {
                child.set_paintable(Some(&texture));
            }
            w.stack.set_transition_type(match transition {
                Transition::None => gtk::StackTransitionType::None,
                Transition::Dissolve => gtk::StackTransitionType::Crossfade,
            });
            w.stack.set_visible_child_name(name);
            if !w.window.is_visible() {
                w.window.present();
            }
        });
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.ui.post(|w| w.window.destroy());
    }
}

impl Drop for PhotoViewer {
    fn drop(&mut self) {
        self.close();
    }
}

fn build(options: PhotoOptions, closed: Arc<AtomicBool>) -> Result<UiHandle<Widgets>> {
    let window = gtk::Window::builder()
        .title(&options.title)
        .default_width(1280)
        .default_height(800)
        .build();
    let stack = gtk::Stack::new();
    stack.set_transition_duration((DISSOLVE_SECONDS * 1000.0) as u32);
    for name in ["a", "b"] {
        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Contain);
        stack.add_named(&picture, Some(name));
    }
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&stack));
    if options.controls {
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bar.set_halign(gtk::Align::End);
        bar.set_valign(gtk::Align::Start);
        bar.set_margin_top(12);
        bar.set_margin_end(12);
        let full = gtk::Button::from_icon_name("view-fullscreen-symbolic");
        full.set_tooltip_text(Some(&options.texts.fullscreen));
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.set_tooltip_text(Some(&options.texts.stop));
        for b in [&full, &close] {
            b.add_css_class("osd");
            b.add_css_class("circular");
            bar.append(b);
        }
        let win = window.clone();
        full.connect_clicked(move |_| {
            if win.is_fullscreen() {
                win.unfullscreen()
            } else {
                win.fullscreen()
            }
        });
        let win = window.clone();
        close.connect_clicked(move |_| win.close());
        overlay.add_overlay(&bar);
    }
    window.set_child(Some(&overlay));
    if options.fullscreen {
        window.fullscreen();
    }
    let keys = gtk::EventControllerKey::new();
    let win = window.clone();
    keys.connect_key_pressed(move |_, key, _, _| match key {
        gdk::Key::F11 | gdk::Key::f => {
            if win.is_fullscreen() {
                win.unfullscreen()
            } else {
                win.fullscreen()
            }
            glib::Propagation::Stop
        }
        gdk::Key::Escape => {
            if win.is_fullscreen() {
                win.unfullscreen()
            } else {
                win.close()
            }
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    window.add_controller(keys);
    window.connect_close_request(move |_| {
        closed.store(true, Ordering::Release);
        glib::Propagation::Proceed
    });
    window.add_css_class("rustplay-mirror");
    window.present();
    Ok(UiHandle::new(Widgets {
        window,
        stack,
        front: std::rc::Rc::default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_the_long_side() {
        assert_eq!(capped_size(8000, 4000), (4096, 2048));
        assert_eq!(capped_size(100, 50), (100, 50));
    }
}
