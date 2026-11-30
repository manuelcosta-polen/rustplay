// The video window for "AirPlay video" (an app hands over a URL, usually HLS): GStreamer's
// playbin plays it, shown in a GTK 4 window with simple controls.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::media::gst_util;
use crate::media::ui::{self, UiHandle};
use crate::{Error, Result};

const SEEK_STEP_SECONDS: f64 = 5.0;
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StartAt {
    Seconds(f64),
    // Fraction of the duration, known only once the media is open.
    Fraction(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerCommand {
    Play,
    Pause,
    Seek(f64),
    // Linear volume, 0.0 (silent) to 1.0.
    Volume(f32),
    Stop,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PlaybackStatus {
    pub opened: bool,
    pub closed: bool,
    pub ended: bool,
    pub failed: bool,
    pub playing: bool,
    pub buffering: bool,
    pub duration: f64,
    pub position: f64,
    pub rate: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayerTexts {
    pub play: String,
    pub pause: String,
    pub fullscreen: String,
    pub exit_fullscreen: String,
    pub stop: String,
    pub volume: String,
    pub mute: String,
    pub unmute: String,
    pub speed: String,
    pub quality: String,
    pub quality_auto: String,
    pub subtitles: String,
    pub subtitles_off: String,
    pub live: String,
}

#[derive(Debug, Clone, Default)]
pub struct PlayerOptions {
    pub title: String,
    pub fullscreen: bool,
    pub always_on_top: bool,
    pub controls: bool,
    pub texts: PlayerTexts,
}

struct Shared {
    status: Mutex<PlaybackStatus>,
    closed: AtomicBool,
}

pub struct VideoPlayer {
    shared: Arc<Shared>,
    commands: mpsc::Sender<PlayerCommand>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPlayer {
    // Opens the window and starts playing `url`. A media that cannot be played is reported later
    // through `status().failed`.
    pub fn open(url: String, start: StartAt, options: PlayerOptions) -> Result<Self> {
        gst_util::init()?;
        let shared = Arc::new(Shared {
            status: Mutex::new(PlaybackStatus::default()),
            closed: AtomicBool::new(false),
        });
        let (commands, command_rx) = mpsc::channel();
        let playbin = gst::ElementFactory::make("playbin3")
            .build()
            .or_else(|_| gst::ElementFactory::make("playbin").build())
            .map_err(|e| Error::Media(format!("falta playbin de GStreamer: {e}")))?;
        playbin.set_property("uri", &url);
        let paintable_sink = gst::ElementFactory::make("gtk4paintablesink").build().ok();
        if let Some(sink) = &paintable_sink {
            playbin.set_property("video-sink", sink);
        }
        let ui_shared = Arc::clone(&shared);
        let ui_commands = commands.clone();
        let ui = ui::run(move || build_window(options, paintable_sink, ui_shared, ui_commands))??;
        let worker_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("rustplay-video".into())
            .spawn(move || run(playbin, start, &command_rx, &worker_shared, ui))
            .map_err(|e| Error::Media(format!("no se pudo crear el hilo de vídeo: {e}")))?;
        Ok(Self {
            shared,
            commands,
            thread: Some(thread),
        })
    }

    pub fn status(&self) -> PlaybackStatus {
        let mut status = *self
            .shared
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.closed = self.shared.closed.load(Ordering::Acquire);
        status
    }

    pub fn command(&self, command: PlayerCommand) {
        let _ = self.commands.send(command);
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        let _ = self.commands.send(PlayerCommand::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone)]
struct Widgets {
    window: gtk::Window,
    play: gtk::Button,
    position: gtk::Scale,
    time: gtk::Label,
    seeking: std::rc::Rc<std::cell::Cell<bool>>,
    texts: PlayerTexts,
}

fn format_time(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn build_window(
    options: PlayerOptions,
    paintable_sink: Option<gst::Element>,
    shared: Arc<Shared>,
    commands: mpsc::Sender<PlayerCommand>,
) -> Result<UiHandle<Widgets>> {
    let window = gtk::Window::builder()
        .title(&options.title)
        .default_width(1280)
        .default_height(720)
        .build();
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    if let Some(sink) = &paintable_sink {
        picture.set_paintable(Some(&sink.property::<gdk::Paintable>("paintable")));
    }
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&picture));

    let play = gtk::Button::from_icon_name("media-playback-pause-symbolic");
    play.set_tooltip_text(Some(&options.texts.pause));
    let position = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
    position.set_hexpand(true);
    position.set_draw_value(false);
    let time = gtk::Label::new(Some("0:00"));
    let full = gtk::Button::from_icon_name("view-fullscreen-symbolic");
    full.set_tooltip_text(Some(&options.texts.fullscreen));
    let stop = gtk::Button::from_icon_name("window-close-symbolic");
    stop.set_tooltip_text(Some(&options.texts.stop));
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.add_css_class("osd");
    bar.add_css_class("toolbar");
    bar.set_valign(gtk::Align::End);
    bar.set_margin_start(16);
    bar.set_margin_end(16);
    bar.set_margin_bottom(16);
    for w in [
        play.upcast_ref::<gtk::Widget>(),
        position.upcast_ref(),
        time.upcast_ref(),
        full.upcast_ref(),
        stop.upcast_ref(),
    ] {
        bar.append(w);
    }
    let revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .valign(gtk::Align::End)
        .child(&bar)
        .reveal_child(options.controls)
        .build();
    overlay.add_overlay(&revealer);
    window.set_child(Some(&overlay));
    window.add_css_class("rustplay-mirror");

    let seeking = std::rc::Rc::new(std::cell::Cell::new(false));
    let widgets = Widgets {
        window: window.clone(),
        play: play.clone(),
        position: position.clone(),
        time,
        seeking,
        texts: options.texts.clone(),
    };
    {
        let tx = commands.clone();
        let sh = Arc::clone(&shared);
        play.connect_clicked(move |_| {
            let playing = sh.status.lock().map(|s| s.playing).unwrap_or(false);
            let _ = tx.send(if playing {
                PlayerCommand::Pause
            } else {
                PlayerCommand::Play
            });
        });
    }
    {
        let tx = commands.clone();
        let w = widgets.clone();
        position.connect_change_value(move |_, _, value| {
            w.seeking.set(true);
            let _ = tx.send(PlayerCommand::Seek(value));
            glib::Propagation::Proceed
        });
    }
    {
        let win = window.clone();
        full.connect_clicked(move |_| {
            if win.is_fullscreen() {
                win.unfullscreen()
            } else {
                win.fullscreen()
            }
        });
        let win = window.clone();
        stop.connect_clicked(move |_| win.close());
    }
    {
        let r = revealer.clone();
        let enabled = options.controls;
        let motion = gtk::EventControllerMotion::new();
        let last = std::rc::Rc::new(std::cell::Cell::new(std::time::Instant::now()));
        let l = std::rc::Rc::clone(&last);
        motion.connect_motion(move |_, _, _| {
            l.set(std::time::Instant::now());
            r.set_reveal_child(enabled);
        });
        window.add_controller(motion);
        let r = revealer.clone();
        let sh = Arc::clone(&shared);
        glib::timeout_add_local(Duration::from_millis(500), move || {
            if sh.closed.load(Ordering::Acquire) {
                return glib::ControlFlow::Break;
            }
            if last.get().elapsed() > Duration::from_millis(2500) {
                r.set_reveal_child(false);
            }
            glib::ControlFlow::Continue
        });
    }
    {
        let tx = commands.clone();
        let sh = Arc::clone(&shared);
        let win = window.clone();
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            let status = sh.status.lock().map(|s| *s).unwrap_or_default();
            match key {
                gdk::Key::space | gdk::Key::k => {
                    let _ = tx.send(if status.playing {
                        PlayerCommand::Pause
                    } else {
                        PlayerCommand::Play
                    });
                }
                gdk::Key::Left => {
                    let _ = tx.send(PlayerCommand::Seek(
                        (status.position - SEEK_STEP_SECONDS).max(0.0),
                    ));
                }
                gdk::Key::Right => {
                    let _ = tx.send(PlayerCommand::Seek(status.position + SEEK_STEP_SECONDS));
                }
                gdk::Key::F11 | gdk::Key::f => {
                    if win.is_fullscreen() {
                        win.unfullscreen()
                    } else {
                        win.fullscreen()
                    }
                }
                gdk::Key::Escape => {
                    if win.is_fullscreen() {
                        win.unfullscreen()
                    } else {
                        win.close()
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
    }
    {
        let sh = Arc::clone(&shared);
        window.connect_close_request(move |_| {
            sh.closed.store(true, Ordering::Release);
            let _ = commands.send(PlayerCommand::Stop);
            glib::Propagation::Proceed
        });
    }
    if options.fullscreen {
        window.fullscreen();
    }
    window.present();
    Ok(UiHandle::new(widgets))
}

fn seconds(t: Option<gst::ClockTime>) -> f64 {
    t.map_or(0.0, |t| t.nseconds() as f64 / 1e9)
}

fn seek(playbin: &gst::Element, to: f64) {
    let to = gst::ClockTime::from_nseconds((to.max(0.0) * 1e9) as u64);
    let _ = playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, to);
}

fn run(
    playbin: gst::Element,
    start: StartAt,
    commands: &mpsc::Receiver<PlayerCommand>,
    shared: &Shared,
    ui: UiHandle<Widgets>,
) {
    let update = |f: &dyn Fn(&mut PlaybackStatus)| {
        if let Ok(mut s) = shared.status.lock() {
            f(&mut s);
        }
    };
    if playbin.set_state(gst::State::Playing).is_err() {
        update(&|s| s.failed = true);
    }
    let bus = playbin.bus();
    let mut start = Some(start);
    let mut want_playing = true;
    let mut last_ui = (f64::NAN, f64::NAN, false);
    loop {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        match commands.recv_timeout(POLL) {
            Ok(PlayerCommand::Play) => {
                want_playing = true;
                let _ = playbin.set_state(gst::State::Playing);
            }
            Ok(PlayerCommand::Pause) => {
                want_playing = false;
                let _ = playbin.set_state(gst::State::Paused);
            }
            Ok(PlayerCommand::Seek(to)) => seek(&playbin, to),
            Ok(PlayerCommand::Volume(v)) => {
                playbin.set_property("volume", f64::from(v.clamp(0.0, 1.0)))
            }
            Ok(PlayerCommand::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        while let Some(msg) = bus.as_ref().and_then(|b| b.pop()) {
            match msg.view() {
                gst::MessageView::Eos(_) => update(&|s| {
                    s.ended = true;
                    s.playing = false;
                }),
                gst::MessageView::Error(e) => {
                    tracing::warn!("vídeo: {} ({:?})", e.error(), e.debug());
                    update(&|s| s.failed = true);
                }
                gst::MessageView::Buffering(b) => {
                    let percent = b.percent();
                    update(&|s| s.buffering = percent < 100);
                    // Live streams keep playing; files pause while they fill the buffer.
                    let target = if percent < 100 {
                        gst::State::Paused
                    } else if want_playing {
                        gst::State::Playing
                    } else {
                        gst::State::Paused
                    };
                    let _ = playbin.set_state(target);
                }
                _ => {}
            }
        }
        let duration = seconds(playbin.query_duration::<gst::ClockTime>());
        let position = seconds(playbin.query_position::<gst::ClockTime>());
        let (_, state, _) = playbin.state(gst::ClockTime::ZERO);
        let playing = state == gst::State::Playing;
        if duration > 0.0
            && let Some(at) = start.take()
        {
            let to = match at {
                StartAt::Seconds(s) => s,
                StartAt::Fraction(f) => f * duration,
            };
            if to > 0.5 {
                seek(&playbin, to);
            }
        }
        update(&|s| {
            s.opened |= duration > 0.0 || playing;
            s.duration = duration;
            s.position = position;
            s.playing = playing;
            s.rate = if s.opened { 1.0 } else { 0.0 };
        });
        if (duration, position, playing) != last_ui {
            last_ui = (duration, position, playing);
            ui.post(move |w| {
                w.position.set_range(0.0, duration.max(1.0));
                if !w.seeking.replace(false) {
                    w.position.set_value(position);
                }
                w.time.set_text(&format!(
                    "{} / {}",
                    format_time(position),
                    format_time(duration)
                ));
                w.play.set_icon_name(if playing {
                    "media-playback-pause-symbolic"
                } else {
                    "media-playback-start-symbolic"
                });
                w.play.set_tooltip_text(Some(if playing {
                    &w.texts.pause
                } else {
                    &w.texts.play
                }));
            });
        }
    }
    let _ = playbin.set_state(gst::State::Null);
    shared.closed.store(true, Ordering::Release);
    ui.post(|w| w.window.destroy());
}
