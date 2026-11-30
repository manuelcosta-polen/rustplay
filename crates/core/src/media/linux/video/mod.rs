// Video on Linux: H.264 through GStreamer (VA-API when available, else libav/x264), and the
// mirror window through GTK 4.
use gstreamer as gst;

mod decoder;
mod encoder;
mod presenter;

pub use decoder::H264Decoder;
pub use encoder::*;
pub use presenter::{OverlayTexts, Presenter, PresenterOptions, Scaling};

pub struct DecodedFrame {
    // A raw picture in system memory, in whatever format the decoder produced.
    pub sample: gst::Sample,
    pub subresource: u32,
    pub width: u32,
    pub height: u32,
    pub pts: i64,
}

// MF-style 100 ns ticks to GStreamer nanoseconds and back.
pub(crate) fn ticks_to_clock(pts: i64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(pts.max(0) as u64 * 100)
}

pub(crate) fn clock_to_ticks(time: Option<gst::ClockTime>) -> i64 {
    time.map_or(0, |t| (t.nseconds() / 100) as i64)
}
