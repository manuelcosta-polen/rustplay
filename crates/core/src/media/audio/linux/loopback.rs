// Captures what the computer is playing (the monitor of the default PulseAudio/PipeWire sink)
// as 16-bit stereo at 44.1 kHz, for sending to AirPlay speakers and TVs.

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::{CHANNELS, SAMPLE_RATE};
use crate::media::gst_util;
use crate::{Error, Result};

const WAIT: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    Process,
    Endpoint,
}

pub struct LoopbackCapture {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    pending: Vec<i16>,
    pending_pos: usize,
}

impl LoopbackCapture {
    pub fn start() -> Result<Self> {
        gst_util::init()?;
        let description = format!(
            "pulsesrc device=@DEFAULT_MONITOR@ client-name=RustPlay ! audioconvert ! audioresample ! \
             audio/x-raw,format=S16LE,layout=interleaved,rate={SAMPLE_RATE},channels={CHANNELS} ! \
             appsink name=sink max-buffers=50 drop=true sync=false"
        );
        let pipeline = gst_util::parse_pipeline(&description)?;
        let sink = gst_util::app_sink(&pipeline, "sink")?;
        pipeline.set_state(gst::State::Playing)?;
        tracing::info!(
            "Captura de audio: monitor de la salida predeterminada (PulseAudio/PipeWire)"
        );
        Ok(Self {
            pipeline,
            sink,
            pending: Vec::new(),
            pending_pos: 0,
        })
    }

    pub fn mode(&self) -> CaptureMode {
        CaptureMode::Endpoint
    }

    // Fills `out` with interleaved samples; returns the number of frames written (0 after a
    // short wait without data).
    pub fn read(&mut self, out: &mut [i16]) -> Result<usize> {
        let mut written = self.take_pending(out);
        if written == 0 {
            gst_util::check_bus(&self.pipeline)?;
            let Some(sample) = self
                .sink
                .try_pull_sample(gst::ClockTime::from_nseconds(WAIT.as_nanos() as u64))
            else {
                return Ok(0);
            };
            let Some(buffer) = sample.buffer() else {
                return Ok(0);
            };
            let map = buffer
                .map_readable()
                .map_err(|e| Error::Media(e.to_string()))?;
            let src: Vec<i16> = map
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            let direct = src.len().min(out.len());
            out[..direct].copy_from_slice(&src[..direct]);
            written = direct;
            self.pending.clear();
            self.pending_pos = 0;
            self.pending.extend_from_slice(&src[direct..]);
        }
        Ok(written / 2)
    }

    fn take_pending(&mut self, out: &mut [i16]) -> usize {
        let avail = self.pending.len() - self.pending_pos;
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + n]);
        self.pending_pos += n;
        n
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
