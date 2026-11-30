use std::sync::Arc;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use super::{DecodedFrame, clock_to_ticks, ticks_to_clock};
use crate::media::gpu::GpuDevice;
use crate::media::gst_util;
use crate::{Error, Result};

// Hardware first; the software decoders always work.
const HARDWARE: &[&str] = &["vah264dec", "nvh264dec", "v4l2slh264dec", "v4l2h264dec"];
const SOFTWARE: &[&str] = &["avdec_h264", "openh264dec"];

pub struct H264Decoder {
    pub gpu: Arc<GpuDevice>,
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    hardware: bool,
    size: (u32, u32),
}

// SAFETY: GStreamer objects are thread safe reference-counted handles.
unsafe impl Send for H264Decoder {}

impl H264Decoder {
    pub fn new(gpu: Arc<GpuDevice>) -> Result<Self> {
        gst_util::init()?;
        let forced_software = std::env::var_os("RUSTPLAY_SOFTWARE_DECODE").is_some();
        let mut candidates: Vec<&str> = Vec::new();
        if !forced_software {
            candidates.extend(
                HARDWARE
                    .iter()
                    .copied()
                    .filter(|n| gst_util::has_element(n)),
            );
        }
        candidates.extend(
            SOFTWARE
                .iter()
                .copied()
                .filter(|n| gst_util::has_element(n)),
        );
        let mut last_error = None;
        for name in candidates {
            match Self::build(Arc::clone(&gpu), name) {
                Ok(decoder) => {
                    tracing::info!("decodificador H.264: {name}");
                    return Ok(decoder);
                }
                Err(e) => {
                    tracing::debug!("{name} no disponible: {e}");
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            Error::Media(
                "no hay ningún decodificador H.264 de GStreamer (instala gstreamer1.0-libav o gstreamer1.0-plugins-bad)".into(),
            )
        }))
    }

    fn build(gpu: Arc<GpuDevice>, name: &str) -> Result<Self> {
        let description = format!(
            "appsrc name=src is-live=true format=time do-timestamp=false \
               caps=video/x-h264,stream-format=byte-stream,alignment=au ! \
             h264parse ! {name} name=dec ! \
             appsink name=sink caps=video/x-raw sync=false max-buffers=4 drop=false"
        );
        let pipeline = gst_util::parse_pipeline(&description)?;
        let dec = gst_util::element(&pipeline, "dec")?;
        // Frame threading delays every picture by several frames; slice threading does not.
        if dec.find_property("thread-type").is_some() {
            dec.set_property_from_str("thread-type", "slice");
        }
        if dec.find_property("output-corrupt").is_some() {
            dec.set_property("output-corrupt", false);
        }
        let src = gst_util::app_src(&pipeline, "src")?;
        let sink = gst_util::app_sink(&pipeline, "sink")?;
        pipeline.set_state(gst::State::Playing)?;
        let hardware = !SOFTWARE.contains(&name);
        Ok(Self {
            gpu,
            pipeline,
            src,
            sink,
            hardware,
            size: (0, 0),
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    // Feeds one Annex B access unit; returns a picture when the decoder has one ready.
    pub fn decode(&mut self, access_unit: &[u8], pts: i64) -> Result<Option<DecodedFrame>> {
        let mut buffer = gst::Buffer::from_slice(access_unit.to_vec());
        {
            let b = buffer
                .get_mut()
                .ok_or_else(|| Error::Media("búfer compartido".into()))?;
            b.set_pts(ticks_to_clock(pts));
        }
        self.src
            .push_buffer(buffer)
            .map_err(|e| Error::Media(format!("el decodificador rechazó los datos: {e:?}")))?;
        gst_util::check_bus(&self.pipeline)?;
        // Waits briefly for this picture, then keeps the newest of any that piled up.
        let mut newest = self.sink.try_pull_sample(gst::ClockTime::from_mseconds(20));
        while let Some(more) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            newest = Some(more);
        }
        let Some(sample) = newest else {
            return Ok(None);
        };
        let caps = sample
            .caps()
            .ok_or_else(|| Error::Media("imagen sin formato".into()))?;
        let info = gst_video::VideoInfo::from_caps(caps)?;
        self.size = (info.width(), info.height());
        let pts = clock_to_ticks(sample.buffer().and_then(|b| b.pts()));
        Ok(Some(DecodedFrame {
            sample,
            subresource: 0,
            width: info.width(),
            height: info.height(),
            pts,
        }))
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
