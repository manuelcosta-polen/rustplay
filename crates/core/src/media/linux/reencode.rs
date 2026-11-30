// Re-encodes decoded pictures to H.264 so a recording can start at any moment. The iPhone sends a
// keyframe (IDR) only when the stream starts or changes, so a recording that has to begin on the
// device's own keyframe would replay everything since then. The encoder makes a keyframe of the
// current picture instead, and the rest follows from it.

use std::sync::Arc;

use super::gpu::GpuDevice;
use super::video::{DecodedFrame, EncoderConfig, H264Encoder};
use crate::{Error, Result};

pub struct Reencoder {
    encoder: H264Encoder,
    size: (u32, u32),
}

impl Reencoder {
    pub fn new(gpu: &Arc<GpuDevice>, width: u32, height: u32) -> Result<Self> {
        let (width, height) = (width & !1, height & !1);
        if width == 0 || height == 0 {
            return Err(Error::Media("imagen demasiado pequeña para grabar".into()));
        }
        let config = EncoderConfig {
            width,
            height,
            fps: 60,
            bitrate: 12_000_000,
        };
        let mut encoder = H264Encoder::new(Arc::clone(gpu), config)?;
        encoder.request_keyframe();
        Ok(Self {
            encoder,
            size: (width, height),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    // Encodes `frame` and hands every finished access unit (data, pts) to `sink`.
    pub fn encode(&mut self, frame: &DecodedFrame, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        if let Some(out) = self.encoder.encode(&frame.sample, frame.pts)? {
            sink(out.data, out.pts);
        }
        while let Some(out) = self.encoder.poll_output()? {
            sink(out.data, out.pts);
        }
        Ok(())
    }
}
