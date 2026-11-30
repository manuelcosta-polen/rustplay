use cpal::traits::{DeviceTrait, HostTrait};

use crate::{Error, Result};

// An output on the default cpal host (PulseAudio/PipeWire when running, else ALSA): `id` is the
// host's stable device ID string, `name` its human-readable description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

fn device_id(device: &cpal::Device) -> Option<String> {
    device.id().ok().map(|id| id.to_string())
}

// Speakers and headphones, in the order the sound server lists them.
pub fn render_devices() -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .map_err(|e| Error::Media(format!("no se pudieron listar las salidas de audio: {e}")))?;
    Ok(devices
        .filter_map(|d| {
            let id = device_id(&d)?;
            let name = d
                .description()
                .map(|desc| desc.name().to_string())
                .unwrap_or_else(|_| id.clone());
            Some(AudioDevice { id, name })
        })
        .collect())
}

pub(super) fn find_output(id: &str) -> Option<cpal::Device> {
    cpal::default_host()
        .output_devices()
        .ok()?
        .find(|d| device_id(d).as_deref() == Some(id))
}
