// The mirror window on Linux: a GTK 4 window showing the decoded pictures.
//
// Pictures reach GTK through `gtk4paintablesink` (GL upload and colour conversion on the GPU)
// when the system has it (package gstreamer1.0-gtk4), or else as BGRA memory textures. The
// window lives on the GTK thread (see `media::ui`); this side only talks to it through shared
// atomics and posted closures, so the mirror thread never blocks on the interface.
//
// Keyboard: F11 / F / double click = fullscreen, Esc = leave fullscreen, M = mute,
// R = start/stop recording, S = screenshot, I = statistics, C = borderless.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::DecodedFrame;
use crate::media::gpu::GpuDevice;
use crate::media::gst_util;
use crate::media::screenshot::Image;
use crate::media::ui::{self, UiHandle};
use crate::{Error, Result};

const IDLE_INTERVAL: Duration = Duration::from_millis(250);
const ANIMATION_INTERVAL: Duration = Duration::from_millis(33);
const CONTROLS_HIDE_AFTER: Duration = Duration::from_millis(2500);
const TOAST_FOR: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Scaling {
    // Whole image with black bars.
    #[default]
    Fit,
    // Fills the window, cropping the edges.
    Fill,
    // Fills the window, distorting the image.
    Stretch,
}

// Already translated tooltips of the hover controls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayTexts {
    pub fullscreen: String,
    pub exit_fullscreen: String,
    pub open_app: String,
    pub stop: String,
    pub record: String,
    pub stop_recording: String,
    pub screenshot: String,
    pub toast_fullscreen: String,
    pub toast_recording: String,
    pub toast_screenshot: String,
    pub toast_mute: String,
    pub toast_blur: String,
    pub toast_cinema: String,
    pub toast_lock: String,
    pub toast_stats: String,
    pub toast_topmost: String,
    pub toast_on: String,
    pub toast_off: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresenterOptions {
    pub fullscreen: bool,
    // Not available to applications on Wayland; ignored there.
    pub always_on_top: bool,
    pub scaling: Scaling,
    pub vsync: bool,
    pub high_quality_scaling: bool,
    pub controls: bool,
    pub open_app_button: bool,
    pub capture_buttons: bool,
    pub stats: bool,
    pub stats_text: String,
    pub borderless: bool,
    pub blur_background: bool,
    pub lock_position: bool,
    pub lock_title: String,
    pub lock_message: String,
    pub overlay: OverlayTexts,
}

#[derive(Default)]
struct Shared {
    closed: AtomicBool,
    open_requested: AtomicBool,
    mute_requested: AtomicBool,
    record_requested: AtomicBool,
    screenshot_requested: AtomicBool,
    muted: AtomicBool,
    recording: AtomicBool,
    stats: AtomicBool,
    fps: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    last_motion_ms: AtomicU64,
}

// The widgets, owned by the GTK thread.
#[derive(Clone)]
struct Widgets {
    window: gtk::Window,
    picture: gtk::Picture,
    stats: gtk::Label,
    toast: gtk::Label,
    lock: gtk::Box,
    lock_title: gtk::Label,
    lock_message: gtk::Label,
    controls: gtk::Revealer,
    fullscreen_button: gtk::Button,
    record_button: gtk::Button,
    screenshot_button: gtk::Button,
    open_button: gtk::Button,
    options: std::rc::Rc<std::cell::RefCell<PresenterOptions>>,
    toast_source: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
}

enum Output {
    // `appsrc ! videoconvert ! gtk4paintablesink`
    Sink {
        pipeline: gst::Pipeline,
        src: gst_app::AppSrc,
        caps: Option<gst::Caps>,
    },
    // BGRA conversion here, memory textures in GTK.
    Memory {
        pipeline: gst::Pipeline,
        src: gst_app::AppSrc,
        sink: gst_app::AppSink,
        caps: Option<gst::Caps>,
    },
}

pub struct Presenter {
    pub gpu: Arc<GpuDevice>,
    shared: Arc<Shared>,
    ui: UiHandle<Widgets>,
    output: Output,
    options: PresenterOptions,
    last: Option<gst::Sample>,
    paused: bool,
    frames: u32,
    frames_since: Instant,
    started: Instant,
    recording_since: Option<Instant>,
    grab: bool,
    grabbed: Option<Image>,
    stats_shown: Arc<Mutex<String>>,
}

// SAFETY: the GStreamer handles are thread safe; GTK objects are only reached through `UiHandle`.
unsafe impl Send for Presenter {}

fn now_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

impl Presenter {
    pub fn new(gpu: Arc<GpuDevice>, title: &str, options: PresenterOptions) -> Result<Self> {
        gst_util::init()?;
        let shared = Arc::new(Shared::default());
        shared.stats.store(options.stats, Ordering::Release);
        let started = Instant::now();
        let use_sink = gst_util::has_element("gtk4paintablesink")
            && std::env::var_os("RUSTPLAY_NO_GL_SINK").is_none();
        let output = if use_sink {
            let pipeline = gst_util::parse_pipeline(
                "appsrc name=src is-live=true format=time do-timestamp=true ! queue max-size-buffers=2 leaky=downstream ! \
                 videoconvert n-threads=0 ! gtk4paintablesink name=sink sync=false",
            )?;
            let src = gst_util::app_src(&pipeline, "src")?;
            Output::Sink {
                pipeline,
                src,
                caps: None,
            }
        } else {
            tracing::info!(
                "gtk4paintablesink no está instalado (gstreamer1.0-gtk4); se usan texturas en memoria"
            );
            let pipeline = gst_util::parse_pipeline(
                "appsrc name=src is-live=true format=time ! videoconvert n-threads=0 ! video/x-raw,format=BGRA ! \
                 appsink name=sink sync=false max-buffers=1 drop=true",
            )?;
            let src = gst_util::app_src(&pipeline, "src")?;
            let sink = gst_util::app_sink(&pipeline, "sink")?;
            Output::Memory {
                pipeline,
                src,
                sink,
                caps: None,
            }
        };
        let paintable_sink = match &output {
            Output::Sink { pipeline, .. } => Some(gst_util::element(pipeline, "sink")?),
            Output::Memory { .. } => None,
        };
        let ui_shared = Arc::clone(&shared);
        let title = title.to_string();
        let ui_options = options.clone();
        let ui =
            ui::run(move || build_window(&title, ui_options, ui_shared, paintable_sink, started))??;
        match &output {
            Output::Sink { pipeline, .. } | Output::Memory { pipeline, .. } => {
                pipeline.set_state(gst::State::Playing)?;
            }
        }
        Ok(Self {
            gpu,
            shared,
            ui,
            output,
            options,
            last: None,
            paused: false,
            frames: 0,
            frames_since: Instant::now(),
            started,
            recording_since: None,
            grab: false,
            grabbed: None,
            stats_shown: Arc::new(Mutex::new(String::new())),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    // GTK paces drawing itself; nothing to wait for.
    pub fn wait_ready(&mut self) {}

    pub fn apply(&mut self, options: PresenterOptions) {
        self.shared.stats.store(options.stats, Ordering::Release);
        self.options = options.clone();
        self.ui.post(move |w| apply_options(w, &options));
    }

    pub fn take_open_request(&self) -> bool {
        self.shared.open_requested.swap(false, Ordering::AcqRel)
    }

    pub fn set_title(&self, title: &str) {
        let title = title.to_string();
        self.ui.post(move |w| w.window.set_title(Some(&title)));
    }

    pub fn take_mute_request(&self) -> bool {
        self.shared.mute_requested.swap(false, Ordering::AcqRel)
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Release);
    }

    pub fn grab_next_window(&mut self) {
        self.grab = true;
        self.grabbed = None;
    }

    pub fn take_window_capture(&mut self) -> Option<Image> {
        self.grabbed.take()
    }

    pub fn take_record_request(&self) -> bool {
        self.shared.record_requested.swap(false, Ordering::AcqRel)
    }

    pub fn take_screenshot_request(&self) -> bool {
        self.shared
            .screenshot_requested
            .swap(false, Ordering::AcqRel)
    }

    pub fn set_recording(&mut self, since: Option<Instant>) {
        self.recording_since = since;
        self.shared
            .recording
            .store(since.is_some(), Ordering::Release);
        let recording = since.is_some();
        self.ui.post(move |w| update_record_button(w, recording));
    }

    // The current picture at its own size as BGRA pixels, or None before the first frame.
    pub fn capture_frame(&mut self) -> Result<Option<Image>> {
        match &self.last {
            Some(sample) => gst_util::sample_to_bgra(sample).map(Some),
            None => Ok(None),
        }
    }

    pub fn idle_interval(&self) -> Duration {
        let moving = now_ms(self.started)
            .saturating_sub(self.shared.last_motion_ms.load(Ordering::Acquire))
            < CONTROLS_HIDE_AFTER.as_millis() as u64;
        if moving || self.shared.stats.load(Ordering::Acquire) {
            ANIMATION_INTERVAL
        } else {
            IDLE_INTERVAL
        }
    }

    pub fn show_waiting(&mut self) -> Result<()> {
        self.paused = false;
        self.ui.post(|w| w.lock.set_visible(false));
        Ok(())
    }

    // Shows the "screen off" backdrop (the device locked or paused mirroring).
    pub fn show_paused(&mut self) -> Result<()> {
        self.paused = true;
        let (title, message) = (
            self.options.lock_title.clone(),
            self.options.lock_message.clone(),
        );
        self.ui.post(move |w| {
            w.lock_title.set_text(&title);
            w.lock_message.set_text(&message);
            w.lock.set_visible(true);
        });
        Ok(())
    }

    // Refreshes the statistics while no video arrives.
    pub fn tick(&mut self) -> Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        if self.frames_since.elapsed() >= Duration::from_secs(2) {
            self.update_fps();
        }
        self.update_stats();
        Ok(())
    }

    pub fn present(&mut self, frame: &DecodedFrame) -> Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        if self.paused {
            self.paused = false;
            self.ui.post(|w| w.lock.set_visible(false));
        }
        self.frames += 1;
        if self.frames_since.elapsed() >= Duration::from_secs(1) {
            self.update_fps();
        }
        self.shared.width.store(frame.width, Ordering::Release);
        self.shared.height.store(frame.height, Ordering::Release);
        self.last = Some(frame.sample.clone());
        if std::mem::take(&mut self.grab) {
            self.grabbed = gst_util::sample_to_bgra(&frame.sample).ok();
        }
        let first = matches!(
            &self.output,
            Output::Sink { caps: None, .. } | Output::Memory { caps: None, .. }
        );
        match &mut self.output {
            Output::Sink {
                pipeline,
                src,
                caps,
            } => {
                push_sample(src, caps, &frame.sample)?;
                gst_util::check_bus(pipeline)?;
            }
            Output::Memory {
                pipeline,
                src,
                sink,
                caps,
            } => {
                push_sample(src, caps, &frame.sample)?;
                gst_util::check_bus(pipeline)?;
                if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
                    let texture = memory_texture(&sample)?;
                    self.ui.post(move |w| {
                        if let Some(texture) = texture.into_inner() {
                            w.picture.set_paintable(Some(&texture));
                        }
                    });
                }
            }
        }
        if first {
            let (fw, fh) = (frame.width as i32, frame.height as i32);
            self.ui.post(move |w| show_first(w, fw, fh));
        }
        self.update_stats();
        Ok(())
    }

    fn update_fps(&mut self) {
        let secs = self.frames_since.elapsed().as_secs_f32().max(0.001);
        self.shared.fps.store(
            (self.frames as f32 / secs).round() as u32,
            Ordering::Release,
        );
        self.frames = 0;
        self.frames_since = Instant::now();
    }

    fn update_stats(&mut self) {
        if !self.shared.stats.load(Ordering::Acquire) {
            return;
        }
        let text = self
            .options
            .stats_text
            .replace(
                "{width}",
                &self.shared.width.load(Ordering::Acquire).to_string(),
            )
            .replace(
                "{height}",
                &self.shared.height.load(Ordering::Acquire).to_string(),
            )
            .replace(
                "{fps}",
                &self.shared.fps.load(Ordering::Acquire).to_string(),
            );
        let mut shown = self
            .stats_shown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *shown != text {
            shown.clone_from(&text);
            self.ui.post(move |w| w.stats.set_text(&text));
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        match &self.output {
            Output::Sink { pipeline, .. } | Output::Memory { pipeline, .. } => {
                let _ = pipeline.set_state(gst::State::Null);
            }
        }
        self.ui.post(|w| w.window.destroy());
    }
}

fn push_sample(
    src: &gst_app::AppSrc,
    caps: &mut Option<gst::Caps>,
    sample: &gst::Sample,
) -> Result<()> {
    if let Some(sample_caps) = sample.caps()
        && caps.as_ref().is_none_or(|c| c.as_ref() != sample_caps)
    {
        let owned = sample_caps.to_owned();
        src.set_caps(Some(&owned));
        *caps = Some(owned);
    }
    let buffer = sample
        .buffer_owned()
        .ok_or_else(|| Error::Media("imagen sin datos".into()))?;
    src.push_buffer(buffer)
        .map_err(|e| Error::Media(format!("la ventana rechazó la imagen: {e:?}")))?;
    Ok(())
}

// A GDK texture can be built off the GTK thread from plain bytes; it is wrapped so it can travel.
struct SendTexture(Option<gdk::MemoryTexture>);
// SAFETY: GdkMemoryTexture is immutable and its creation and reference counting are thread safe.
unsafe impl Send for SendTexture {}
impl SendTexture {
    fn into_inner(self) -> Option<gdk::MemoryTexture> {
        self.0
    }
}

fn memory_texture(sample: &gst::Sample) -> Result<SendTexture> {
    let caps = sample
        .caps()
        .ok_or_else(|| Error::Media("imagen sin formato".into()))?;
    let info = gst_video::VideoInfo::from_caps(caps)?;
    let buffer = sample
        .buffer()
        .ok_or_else(|| Error::Media("imagen sin datos".into()))?;
    let map = buffer
        .map_readable()
        .map_err(|e| Error::Media(e.to_string()))?;
    let bytes = glib::Bytes::from(map.as_slice());
    let texture = gdk::MemoryTexture::new(
        info.width() as i32,
        info.height() as i32,
        gdk::MemoryFormat::B8g8r8a8,
        &bytes,
        info.stride()[0] as usize,
    );
    Ok(SendTexture(Some(texture)))
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tooltip));
    b.add_css_class("osd");
    b.add_css_class("circular");
    b
}

fn build_window(
    title: &str,
    options: PresenterOptions,
    shared: Arc<Shared>,
    paintable_sink: Option<gst::Element>,
    started: Instant,
) -> Result<UiHandle<Widgets>> {
    let window = gtk::Window::builder()
        .title(title)
        .default_width(960)
        .default_height(540)
        .build();
    let provider = gtk::CssProvider::new();
    provider.load_from_data(
        ".rustplay-mirror { background: black; } \
         .rustplay-stats { background: alpha(black, 0.55); color: white; padding: 4px 8px; border-radius: 6px; font-family: monospace; } \
         .rustplay-toast { background: alpha(black, 0.7); color: white; padding: 10px 18px; border-radius: 12px; font-size: 1.2em; } \
         .rustplay-lock { color: white; } .rustplay-lock-title { font-size: 1.6em; font-weight: bold; }",
    );
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&window),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    window.add_css_class("rustplay-mirror");

    let picture = gtk::Picture::new();
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    if let Some(sink) = &paintable_sink {
        let paintable = sink.property::<gdk::Paintable>("paintable");
        picture.set_paintable(Some(&paintable));
    }

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&picture));

    let stats = gtk::Label::new(None);
    stats.add_css_class("rustplay-stats");
    stats.set_halign(gtk::Align::Start);
    stats.set_valign(gtk::Align::Start);
    stats.set_margin_start(12);
    stats.set_margin_top(12);
    overlay.add_overlay(&stats);

    let toast = gtk::Label::new(None);
    toast.add_css_class("rustplay-toast");
    toast.set_halign(gtk::Align::Center);
    toast.set_valign(gtk::Align::Center);
    toast.set_visible(false);
    toast.set_can_target(false);
    overlay.add_overlay(&toast);

    let lock = gtk::Box::new(gtk::Orientation::Vertical, 8);
    lock.add_css_class("rustplay-lock");
    lock.set_halign(gtk::Align::Center);
    lock.set_valign(gtk::Align::Center);
    let lock_icon = gtk::Image::from_icon_name("system-lock-screen-symbolic");
    lock_icon.set_pixel_size(64);
    let lock_title = gtk::Label::new(None);
    lock_title.add_css_class("rustplay-lock-title");
    let lock_message = gtk::Label::new(None);
    lock_message.set_wrap(true);
    lock_message.set_justify(gtk::Justification::Center);
    lock.append(&lock_icon);
    lock.append(&lock_title);
    lock.append(&lock_message);
    lock.set_visible(false);
    overlay.add_overlay(&lock);

    let texts = &options.overlay;
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.set_margin_bottom(18);
    let open_button = icon_button("view-app-grid-symbolic", &texts.open_app);
    let screenshot_button = icon_button("camera-photo-symbolic", &texts.screenshot);
    let record_button = icon_button("media-record-symbolic", &texts.record);
    let fullscreen_button = icon_button("view-fullscreen-symbolic", &texts.fullscreen);
    let stop_button = icon_button("window-close-symbolic", &texts.stop);
    for b in [
        &open_button,
        &screenshot_button,
        &record_button,
        &fullscreen_button,
        &stop_button,
    ] {
        bar.append(b);
    }
    let controls = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .child(&bar)
        .build();
    overlay.add_overlay(&controls);
    window.set_child(Some(&overlay));

    let widgets = Widgets {
        window: window.clone(),
        picture,
        stats,
        toast,
        lock,
        lock_title,
        lock_message,
        controls,
        fullscreen_button,
        record_button,
        screenshot_button,
        open_button,
        options: std::rc::Rc::new(std::cell::RefCell::new(options.clone())),
        toast_source: std::rc::Rc::default(),
    };
    apply_options(&widgets, &options);

    {
        let sh = Arc::clone(&shared);
        window.connect_close_request(move |_| {
            sh.closed.store(true, Ordering::Release);
            glib::Propagation::Proceed
        });
    }
    {
        let sh = Arc::clone(&shared);
        widgets
            .open_button
            .connect_clicked(move |_| sh.open_requested.store(true, Ordering::Release));
        let sh = Arc::clone(&shared);
        widgets
            .screenshot_button
            .connect_clicked(move |_| sh.screenshot_requested.store(true, Ordering::Release));
        let sh = Arc::clone(&shared);
        widgets
            .record_button
            .connect_clicked(move |_| sh.record_requested.store(true, Ordering::Release));
        let w = widgets.clone();
        widgets
            .fullscreen_button
            .connect_clicked(move |_| toggle_fullscreen(&w));
        let win = window.clone();
        stop_button.connect_clicked(move |_| win.close());
    }

    // Controls appear while the pointer moves and fade out after a while.
    let motion = gtk::EventControllerMotion::new();
    {
        let w = widgets.clone();
        let sh = Arc::clone(&shared);
        motion.connect_motion(move |_, _, _| {
            sh.last_motion_ms.store(now_ms(started), Ordering::Release);
            if w.options.borrow().controls {
                w.controls.set_reveal_child(true);
            }
        });
    }
    window.add_controller(motion);
    {
        let w = widgets.clone();
        let sh = Arc::clone(&shared);
        glib::timeout_add_local(Duration::from_millis(500), move || {
            if sh.closed.load(Ordering::Acquire) {
                return glib::ControlFlow::Break;
            }
            let idle = now_ms(started).saturating_sub(sh.last_motion_ms.load(Ordering::Acquire));
            if idle > CONTROLS_HIDE_AFTER.as_millis() as u64 {
                w.controls.set_reveal_child(false);
            }
            w.stats.set_visible(sh.stats.load(Ordering::Acquire));
            glib::ControlFlow::Continue
        });
    }

    let click = gtk::GestureClick::new();
    {
        let w = widgets.clone();
        click.connect_pressed(move |_, n, _, _| {
            if n == 2 {
                toggle_fullscreen(&w);
            }
        });
    }
    widgets.picture.add_controller(click);

    let keys = gtk::EventControllerKey::new();
    {
        let w = widgets.clone();
        let sh = Arc::clone(&shared);
        keys.connect_key_pressed(move |_, key, _, _| {
            let texts = w.options.borrow().overlay.clone();
            let state = |on: bool| {
                if on {
                    texts.toast_on.clone()
                } else {
                    texts.toast_off.clone()
                }
            };
            match key {
                gdk::Key::F11 | gdk::Key::f | gdk::Key::F => toggle_fullscreen(&w),
                gdk::Key::Escape if w.window.is_fullscreen() => toggle_fullscreen(&w),
                gdk::Key::m | gdk::Key::M => {
                    sh.mute_requested.store(true, Ordering::Release);
                    let muted = !sh.muted.load(Ordering::Acquire);
                    show_toast(&w, &format!("{} · {}", texts.toast_mute, state(muted)));
                }
                gdk::Key::r | gdk::Key::R => {
                    sh.record_requested.store(true, Ordering::Release);
                    let recording = !sh.recording.load(Ordering::Acquire);
                    show_toast(
                        &w,
                        &format!("{} · {}", texts.toast_recording, state(recording)),
                    );
                }
                gdk::Key::s | gdk::Key::S => {
                    sh.screenshot_requested.store(true, Ordering::Release);
                    show_toast(&w, &texts.toast_screenshot);
                }
                gdk::Key::i | gdk::Key::I => {
                    let on = !sh.stats.load(Ordering::Acquire);
                    sh.stats.store(on, Ordering::Release);
                    w.stats.set_visible(on);
                    show_toast(&w, &format!("{} · {}", texts.toast_stats, state(on)));
                }
                gdk::Key::c | gdk::Key::C => {
                    let borderless = w.window.is_decorated();
                    w.window.set_decorated(!borderless);
                    show_toast(
                        &w,
                        &format!("{} · {}", texts.toast_cinema, state(borderless)),
                    );
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
    }
    window.add_controller(keys);

    // Hidden until the first picture tells the device's resolution, like on Windows.
    Ok(UiHandle::new(widgets))
}

fn show_first(w: &Widgets, width: i32, height: i32) {
    if !w.window.is_visible() {
        // Fits the picture into ~80% of a 1080p-class screen, keeping its shape.
        let scale = (1440.0 / width.max(1) as f64)
            .min(810.0 / height.max(1) as f64)
            .min(1.0);
        w.window.set_default_size(
            (width as f64 * scale) as i32,
            (height as f64 * scale) as i32,
        );
        w.window.present();
    }
}

fn apply_options(w: &Widgets, options: &PresenterOptions) {
    w.picture.set_content_fit(match options.scaling {
        Scaling::Fit => gtk::ContentFit::Contain,
        Scaling::Fill => gtk::ContentFit::Cover,
        Scaling::Stretch => gtk::ContentFit::Fill,
    });
    if options.fullscreen != w.window.is_fullscreen() {
        if options.fullscreen {
            w.window.fullscreen()
        } else {
            w.window.unfullscreen()
        }
    }
    w.window.set_decorated(!options.borderless);
    w.window.set_resizable(!options.lock_position);
    w.stats.set_visible(options.stats);
    w.open_button.set_visible(options.open_app_button);
    w.record_button.set_visible(options.capture_buttons);
    w.screenshot_button.set_visible(options.capture_buttons);
    if !options.controls {
        w.controls.set_reveal_child(false);
    }
    *w.options.borrow_mut() = options.clone();
    update_fullscreen_button(w);
}

fn toggle_fullscreen(w: &Widgets) {
    if w.window.is_fullscreen() {
        w.window.unfullscreen();
    } else {
        w.window.fullscreen();
    }
    update_fullscreen_button(w);
}

fn update_fullscreen_button(w: &Widgets) {
    let texts = w.options.borrow().overlay.clone();
    // `is_fullscreen` lags the request by a frame; the button shows the requested state.
    let full = w.window.is_fullscreen();
    w.fullscreen_button.set_icon_name(if full {
        "view-restore-symbolic"
    } else {
        "view-fullscreen-symbolic"
    });
    w.fullscreen_button.set_tooltip_text(Some(if full {
        &texts.exit_fullscreen
    } else {
        &texts.fullscreen
    }));
}

fn update_record_button(w: &Widgets, recording: bool) {
    let texts = w.options.borrow().overlay.clone();
    w.record_button.set_icon_name(if recording {
        "media-playback-stop-symbolic"
    } else {
        "media-record-symbolic"
    });
    w.record_button.set_tooltip_text(Some(if recording {
        &texts.stop_recording
    } else {
        &texts.record
    }));
}

fn show_toast(w: &Widgets, text: &str) {
    if text.trim().is_empty() || text.trim() == "·" {
        return;
    }
    w.toast.set_text(text);
    w.toast.set_visible(true);
    if let Some(old) = w.toast_source.borrow_mut().take() {
        old.remove();
    }
    let toast = w.toast.clone();
    let slot = std::rc::Rc::clone(&w.toast_source);
    let id = glib::timeout_add_local_once(TOAST_FOR, move || {
        toast.set_visible(false);
        slot.borrow_mut().take();
    });
    *w.toast_source.borrow_mut() = Some(id);
}
