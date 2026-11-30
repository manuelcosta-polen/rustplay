// On Linux the GPU is reached through GStreamer (VA-API decoders and encoders) and GTK's
// renderer, so there is no device object to share; this keeps the same API as on Windows.
use std::sync::Arc;

use crate::Result;

#[derive(Debug, Default)]
pub struct GpuDevice {
    _private: (),
}

impl GpuDevice {
    pub fn create() -> Result<Arc<Self>> {
        crate::media::gst_util::init()?;
        Ok(Arc::new(Self::default()))
    }
}
