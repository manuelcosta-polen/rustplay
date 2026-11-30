use std::sync::Arc;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use super::{clock_to_ticks, ticks_to_clock};
use crate::media::gpu::GpuDevice;
use crate::media::gst_util;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

pub struct EncodedFrame<'a> {
    pub data: &'a [u8],
    pub pts: i64,
    pub keyframe: bool,
}

// (element, extra properties, is hardware); bitrates are in kbit/s for all of them.
const ENCODERS: &[(&str, &str, bool)] = &[
    (
        "vah264lpenc",
        "rate-control=cbr target-usage=7 key-int-max=0 b-frames=0",
        true,
    ),
    (
        "vah264enc",
        "rate-control=cbr target-usage=7 key-int-max=0 b-frames=0",
        true,
    ),
    (
        "nvh264enc",
        "preset=low-latency-hq rc-mode=cbr zerolatency=true bframes=0",
        true,
    ),
    (
        "x264enc",
        "tune=zerolatency speed-preset=ultrafast key-int-max=0 bframes=0",
        false,
    ),
    ("openh264enc", "complexity=low rate-control=bitrate", false),
];

pub struct H264Encoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    name: String,
    hardware: bool,
    config: EncoderConfig,
    caps_set: bool,
    out: Vec<u8>,
    out_pts: i64,
    out_key: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

// SAFETY: GStreamer objects are thread safe reference-counted handles.
unsafe impl Send for H264Encoder {}

impl H264Encoder {
    pub fn new(_gpu: Arc<GpuDevice>, config: EncoderConfig) -> Result<Self> {
        gst_util::init()?;
        let mut last_error = None;
        for &(name, props, hardware) in ENCODERS {
            if !gst_util::has_element(name) {
                continue;
            }
            match Self::build(name, props, hardware, config) {
                Ok(enc) => {
                    tracing::info!("codificador H.264: {name}");
                    return Ok(enc);
                }
                Err(e) => {
                    tracing::debug!("{name} no disponible: {e}");
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            Error::Media("no hay ningún codificador H.264 (instala gstreamer1.0-plugins-ugly o gstreamer1.0-vaapi)".into())
        }))
    }

    fn build(name: &str, props: &str, hardware: bool, config: EncoderConfig) -> Result<Self> {
        let kbps = (config.bitrate / 1000).max(500);
        let bitrate = if name == "openh264enc" {
            format!("bitrate={}", config.bitrate)
        } else {
            format!("bitrate={kbps}")
        };
        let description = format!(
            "appsrc name=src is-live=true format=time do-timestamp=false ! \
             videoconvert ! videoscale ! video/x-raw,format=NV12,width={w},height={h} ! \
             {name} name=enc {props} {bitrate} ! \
             h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au ! \
             appsink name=sink sync=false max-buffers=8 drop=false",
            w = config.width,
            h = config.height,
        );
        let pipeline = gst_util::parse_pipeline(&description)?;
        let src = gst_util::app_src(&pipeline, "src")?;
        let sink = gst_util::app_sink(&pipeline, "sink")?;
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self {
            pipeline,
            src,
            sink,
            name: name.to_string(),
            hardware,
            config,
            caps_set: false,
            out: Vec::new(),
            out_pts: 0,
            out_key: false,
            sps: None,
            pps: None,
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sps_pps(&self) -> Option<(&[u8], &[u8])> {
        Some((self.sps.as_deref()?, self.pps.as_deref()?))
    }

    pub fn request_keyframe(&mut self) {
        let event = gst_video::DownstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        self.src.send_event(event);
    }

    // Sends a captured picture; returns the output for it when the encoder has it ready within
    // ~30 ms, else it comes back from a later `encode` or `poll_output`.
    pub fn encode(&mut self, frame: &gst::Sample, pts: i64) -> Result<Option<EncodedFrame<'_>>> {
        if !self.caps_set {
            if let Some(caps) = frame.caps() {
                let mut caps = caps.to_owned();
                caps.make_mut().set(
                    "framerate",
                    gst::Fraction::new(self.config.fps.max(1) as i32, 1),
                );
                self.src.set_caps(Some(&caps));
            }
            self.caps_set = true;
        }
        let mut buffer = frame
            .buffer()
            .ok_or_else(|| Error::Media("imagen capturada sin datos".into()))?
            .copy();
        {
            let b = buffer.make_mut();
            b.set_pts(ticks_to_clock(pts));
            b.set_duration(gst::ClockTime::from_nseconds(
                1_000_000_000 / u64::from(self.config.fps.max(1)),
            ));
        }
        self.src
            .push_buffer(buffer)
            .map_err(|e| Error::Media(format!("el codificador rechazó la imagen: {e:?}")))?;
        gst_util::check_bus(&self.pipeline)?;
        let got = self.pull(gst::ClockTime::from_mseconds(30))?;
        Ok(got.then(|| self.frame()))
    }

    pub fn poll_output(&mut self) -> Result<Option<EncodedFrame<'_>>> {
        let got = self.pull(gst::ClockTime::ZERO)?;
        Ok(got.then(|| self.frame()))
    }

    fn pull(&mut self, timeout: gst::ClockTime) -> Result<bool> {
        let Some(sample) = self.sink.try_pull_sample(timeout) else {
            return Ok(false);
        };
        let buffer = sample
            .buffer()
            .ok_or_else(|| Error::Media("salida del codificador vacía".into()))?;
        let map = buffer
            .map_readable()
            .map_err(|e| Error::Media(e.to_string()))?;
        self.out.clear();
        self.out.extend_from_slice(&map);
        self.out_pts = clock_to_ticks(buffer.pts());
        self.out_key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        for unit in crate::media::recorder::nal_units(&self.out) {
            match unit.first().map(|b| b & 0x1f) {
                Some(7) => self.sps = Some(unit.to_vec()),
                Some(8) => self.pps = Some(unit.to_vec()),
                Some(5) => self.out_key = true,
                _ => {}
            }
        }
        Ok(true)
    }

    fn frame(&self) -> EncodedFrame<'_> {
        EncodedFrame {
            data: &self.out,
            pts: self.out_pts,
            keyframe: self.out_key,
        }
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
