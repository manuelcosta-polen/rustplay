// Small helpers shared by the GStreamer-based Linux media backends.
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use crate::{Error, Result};

pub fn init() -> Result<()> {
    static INIT: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| Error::Media(format!("no se pudo iniciar GStreamer: {e}")))
}

pub fn has_element(name: &str) -> bool {
    init().is_ok() && gst::ElementFactory::find(name).is_some()
}

// The first element factory of `candidates` installed on this system.
pub fn first_available<'a>(candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|name| has_element(name))
}

pub fn parse_pipeline(description: &str) -> Result<gst::Pipeline> {
    init()?;
    gst::parse::launch(description)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| Error::Media("la descripción no es una canalización".into()))
}

pub fn element(pipeline: &gst::Pipeline, name: &str) -> Result<gst::Element> {
    pipeline
        .by_name(name)
        .ok_or_else(|| Error::Media(format!("falta el elemento «{name}» en la canalización")))
}

pub fn app_src(pipeline: &gst::Pipeline, name: &str) -> Result<gst_app::AppSrc> {
    element(pipeline, name)?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| Error::Media(format!("«{name}» no es un appsrc")))
}

pub fn app_sink(pipeline: &gst::Pipeline, name: &str) -> Result<gst_app::AppSink> {
    element(pipeline, name)?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| Error::Media(format!("«{name}» no es un appsink")))
}

// Returns the first error posted on the pipeline bus, if any, without blocking.
pub fn check_bus(pipeline: &gst::Pipeline) -> Result<()> {
    let Some(bus) = pipeline.bus() else {
        return Ok(());
    };
    while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
        if let gst::MessageView::Error(err) = msg.view() {
            return Err(Error::Media(format!(
                "{} ({})",
                err.error(),
                err.debug().map(|d| d.to_string()).unwrap_or_default()
            )));
        }
    }
    Ok(())
}

// Converts any raw video sample to tightly packed BGRA.
pub fn sample_to_bgra(sample: &gst::Sample) -> Result<crate::media::screenshot::Image> {
    let caps = sample
        .caps()
        .ok_or_else(|| Error::Media("muestra sin formato".into()))?;
    let info = gst_video::VideoInfo::from_caps(caps)?;
    let target = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", info.width() as i32)
        .field("height", info.height() as i32)
        .build();
    let converted =
        gst_video::convert_sample(sample, &target, Some(gst::ClockTime::from_seconds(2)))?;
    let buffer = converted
        .buffer()
        .ok_or_else(|| Error::Media("muestra sin datos".into()))?;
    let out_info = gst_video::VideoInfo::from_caps(
        converted
            .caps()
            .ok_or_else(|| Error::Media("muestra sin formato".into()))?,
    )?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &out_info)
        .map_err(|_| Error::Media("no se pudo leer la imagen".into()))?;
    let (w, h) = (out_info.width(), out_info.height());
    let stride = out_info.stride()[0] as usize;
    let data = frame
        .plane_data(0)
        .map_err(|e| Error::Media(e.to_string()))?;
    let row = w as usize * 4;
    let mut pixels = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        pixels.extend_from_slice(&data[y * stride..y * stride + row]);
    }
    for alpha in pixels.iter_mut().skip(3).step_by(4) {
        *alpha = 255;
    }
    Ok(crate::media::screenshot::Image {
        width: w,
        height: h,
        pixels,
    })
}
