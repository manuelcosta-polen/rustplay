// Screen capture on Linux through the XDG desktop portal (ScreenCast) and PipeWire. It works on
// Wayland and X11 alike; the desktop shows its own dialog to pick the screen or window, and the
// choice is remembered (restore token) so later sessions start without asking again.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use crate::media::gpu::GpuDevice;
use crate::media::gst_util;
use crate::{Error, Result};

const TOKEN_FILE: &str = "screencast-token";

// What the sender shares. On Linux the portal dialog decides which monitor or window; the index
// or handle only says which kind to offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Monitor(u32),
    Window(isize),
}

pub struct CapturedFrame<'a> {
    // NV12 picture in system memory, already at the requested output size.
    pub nv12: &'a gst::Sample,
    pub width: u32,
    pub height: u32,
    pub pts: i64,
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub adapter: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub process: String,
}

// The portal picks the monitor itself, so a single entry stands for "a screen".
pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    Ok(vec![MonitorInfo {
        index: 0,
        name: "Pantalla (se elige en el diálogo del sistema)".into(),
        width: 1920,
        height: 1080,
        adapter: String::new(),
    }])
}

// Windows are chosen in the portal dialog; there is no list to offer beforehand on Wayland.
pub fn list_windows() -> Vec<WindowInfo> {
    Vec::new()
}

struct Portal {
    fd: OwnedFd,
    node: u32,
    // Dropping it ends the portal session (and the stream).
    _stop: mpsc::Sender<()>,
}

pub struct Capturer {
    source: CaptureSource,
    out: (u32, u32),
    draw_cursor: bool,
    max_fps: u32,
    pending: Option<mpsc::Receiver<Result<Portal>>>,
    portal: Option<Portal>,
    pipeline: Option<gst::Pipeline>,
    sink: Option<gst_app::AppSink>,
    last: Option<gst::Sample>,
}

impl Capturer {
    pub fn new(
        _gpu: Arc<GpuDevice>,
        source: CaptureSource,
        out_width: u32,
        out_height: u32,
    ) -> Result<Self> {
        gst_util::init()?;
        if !gst_util::has_element("pipewiresrc") {
            return Err(Error::Media(
                "falta el elemento pipewiresrc de GStreamer (instala gstreamer1.0-pipewire)".into(),
            ));
        }
        Ok(Self {
            source,
            out: (out_width & !1, out_height & !1),
            draw_cursor: true,
            max_fps: 60,
            pending: None,
            portal: None,
            pipeline: None,
            sink: None,
            last: None,
        })
    }

    // Takes effect when the portal session starts (the first `next_frame`).
    pub fn set_draw_cursor(&mut self, draw: bool) {
        self.draw_cursor = draw;
    }

    pub fn set_max_fps(&mut self, fps: u32) {
        self.max_fps = fps.max(1);
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame<'_>>> {
        if self.sink.is_none() && !self.start(timeout)? {
            return Ok(None);
        }
        let (Some(pipeline), Some(sink)) = (&self.pipeline, &self.sink) else {
            return Ok(None);
        };
        gst_util::check_bus(pipeline)?;
        let Some(sample) =
            sink.try_pull_sample(gst::ClockTime::from_nseconds(timeout.as_nanos() as u64))
        else {
            return Ok(None);
        };
        self.last = Some(sample);
        Ok(self.last_frame())
    }

    pub fn last_frame(&self) -> Option<CapturedFrame<'_>> {
        let sample = self.last.as_ref()?;
        let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
        let pts = sample
            .buffer()
            .and_then(|b| b.pts())
            .map_or(0, |t| (t.nseconds() / 100) as i64);
        Some(CapturedFrame {
            nv12: sample,
            width: info.width(),
            height: info.height(),
            pts,
        })
    }

    // Starts the portal session (in the background, since the user may take a while in the
    // dialog) and then the PipeWire pipeline. True once frames can flow.
    fn start(&mut self, timeout: Duration) -> Result<bool> {
        if self.portal.is_none() {
            let rx = match self.pending.take() {
                Some(rx) => rx,
                None => spawn_portal(self.source, self.draw_cursor),
            };
            match rx.recv_timeout(timeout) {
                Ok(portal) => self.portal = Some(portal?),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.pending = Some(rx);
                    return Ok(false);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::Media(
                        "el portal de captura terminó inesperadamente".into(),
                    ));
                }
            }
        }
        let Some(portal) = &self.portal else {
            return Ok(false);
        };
        let description = format!(
            "pipewiresrc fd={fd} path={node} do-timestamp=true keepalive-time=1000 always-copy=true ! \
             videorate drop-only=true max-rate={fps} ! videoconvert ! videoscale add-borders=true ! \
             video/x-raw,format=NV12,width={w},height={h},pixel-aspect-ratio=1/1 ! \
             appsink name=sink sync=false max-buffers=2 drop=true",
            fd = portal.fd.as_raw_fd(),
            node = portal.node,
            fps = self.max_fps,
            w = self.out.0,
            h = self.out.1,
        );
        let pipeline = gst_util::parse_pipeline(&description)?;
        let sink = gst_util::app_sink(&pipeline, "sink")?;
        pipeline.set_state(gst::State::Playing)?;
        self.pipeline = Some(pipeline);
        self.sink = Some(sink);
        Ok(true)
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        if let Some(p) = &self.pipeline {
            let _ = p.set_state(gst::State::Null);
        }
    }
}

fn token_path() -> Option<std::path::PathBuf> {
    crate::identity::data_dir().ok().map(|d| d.join(TOKEN_FILE))
}

// Runs the portal handshake on its own thread with a small Tokio runtime, which also keeps the
// session alive until the Capturer drops its end of the stop channel.
fn spawn_portal(source: CaptureSource, cursor: bool) -> mpsc::Receiver<Result<Portal>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("rustplay-portal".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(Error::Io(e)));
                    return;
                }
            };
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            runtime.block_on(async move {
                let result = async {
                    let proxy = Screencast::new().await.map_err(portal_error)?;
                    let session = proxy
                        .create_session(Default::default())
                        .await
                        .map_err(portal_error)?;
                    let kinds = match source {
                        CaptureSource::Monitor(_) => SourceType::MONITOR,
                        CaptureSource::Window(_) => SourceType::WINDOW,
                    };
                    let token = token_path().and_then(|p| std::fs::read_to_string(p).ok());
                    let options = SelectSourcesOptions::default()
                        .set_cursor_mode(if cursor {
                            CursorMode::EMBEDDED
                        } else {
                            CursorMode::HIDDEN
                        })
                        .set_sources(kinds)
                        .set_multiple(false)
                        .set_persist_mode(PersistMode::ExplicitlyRevoked)
                        .set_restore_token(token.as_deref().map(str::trim));
                    proxy
                        .select_sources(&session, options)
                        .await
                        .map_err(portal_error)?;
                    let streams = proxy
                        .start(&session, None, Default::default())
                        .await
                        .map_err(portal_error)?
                        .response()
                        .map_err(portal_error)?;
                    if let (Some(token), Some(path)) = (streams.restore_token(), token_path()) {
                        let _ = std::fs::write(path, token);
                    }
                    let stream = streams.streams().first().ok_or_else(|| {
                        Error::Media("no se eligió ninguna pantalla ni ventana".into())
                    })?;
                    let node = stream.pipe_wire_node_id();
                    let fd = proxy
                        .open_pipe_wire_remote(&session, Default::default())
                        .await
                        .map_err(portal_error)?;
                    Ok::<_, Error>((proxy, session, fd, node))
                }
                .await;
                match result {
                    Ok((_proxy, session, fd, node)) => {
                        let _ = tx.send(Ok(Portal {
                            fd,
                            node,
                            _stop: stop_tx,
                        }));
                        // Keeps the session open until the Capturer goes away.
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = stop_rx.recv();
                        })
                        .await;
                        let _ = session.close().await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            });
        });
    if let Err(e) = spawned {
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(Error::Io(e)));
        return err_rx;
    }
    rx
}

fn portal_error(e: ashpd::Error) -> Error {
    Error::Media(format!("portal de captura de pantalla: {e}"))
}
