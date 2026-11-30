use symphonia_codec_aac::AacDecoder;
use symphonia_codec_alac::AlacDecoder;
use symphonia_core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_ALAC};
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::errors::Error as SymphoniaError;
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

use super::{AudioCodec, AudioFormat, Decoder};
use crate::{Error, Result};
pub fn alac_cookie(
    frames_per_packet: u32,
    sample_rate: u32,
    channels: u8,
    pb: u8,
    mb: u8,
    kb: u8,
) -> [u8; 24] {
    let mut c = [0u8; 24];
    c[0..4].copy_from_slice(&frames_per_packet.to_be_bytes());
    c[4] = 0;
    c[5] = 16;
    c[6] = pb;
    c[7] = mb;
    c[8] = kb;
    c[9] = channels;
    c[10..12].copy_from_slice(&255u16.to_be_bytes());
    c[12..16].copy_from_slice(&0u32.to_be_bytes());
    c[16..20].copy_from_slice(&0u32.to_be_bytes());
    c[20..24].copy_from_slice(&sample_rate.to_be_bytes());
    c
}

pub fn aac_lc_user_data(sample_rate: u32, channels: u16) -> [u8; 14] {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let idx = RATES.iter().position(|&r| r == sample_rate).unwrap_or(4) as u16;
    let asc: u16 = (2 << 11) | (idx << 7) | (channels << 3);
    let mut d = [0u8; 14];
    d[2..4].copy_from_slice(&0x29u16.to_le_bytes());
    d[12..14].copy_from_slice(&asc.to_be_bytes());
    d
}

pub(super) fn pcm_be_decode(packet: &[u8], out: &mut [i16]) -> Result<usize> {
    let samples = packet.len() / 2;
    if samples > out.len() {
        return Err(Error::Media("búfer de salida PCM demasiado pequeño".into()));
    }
    for (o, b) in out.iter_mut().zip(packet.chunks_exact(2)) {
        *o = i16::from_be_bytes([b[0], b[1]]);
    }
    Ok(samples / 2)
}

struct PcmDecoder;

impl Decoder for PcmDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut [i16]) -> Result<usize> {
        pcm_be_decode(packet, out)
    }
}

// ALAC and AAC-LC through Symphonia's pure-Rust decoders.
struct SymphoniaDecoder {
    inner: Box<dyn AudioDecoder>,
    channels: usize,
    scratch: Vec<i16>,
}

impl Decoder for SymphoniaDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut [i16]) -> Result<usize> {
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(0), packet);
        let decoded = match self.inner.decode_ref(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(e)) => {
                tracing::debug!("paquete de audio no decodificable: {e}");
                return Ok(0);
            }
            Err(e) => return Err(Error::Media(format!("decodificador de audio: {e}"))),
        };
        self.scratch.clear();
        decoded.copy_to_vec_interleaved(&mut self.scratch);
        let channels = decoded.spec().channels().count().max(1);
        let frames = self.scratch.len() / channels;
        let want = self.channels;
        if frames * want > out.len() {
            return Err(Error::Media(
                "búfer de salida de audio demasiado pequeño".into(),
            ));
        }
        if channels == want {
            out[..self.scratch.len()].copy_from_slice(&self.scratch);
        } else {
            // Mono to stereo (or any mismatch): repeat or drop channels per frame.
            for f in 0..frames {
                for c in 0..want {
                    out[f * want + c] = self.scratch[f * channels + c.min(channels - 1)];
                }
            }
        }
        Ok(frames)
    }
}

fn open(
    codec: symphonia_core::codecs::audio::AudioCodecId,
    format: &AudioFormat,
    extra: &[u8],
) -> Result<Box<dyn Decoder>> {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(codec)
        .with_sample_rate(format.sample_rate)
        .with_max_frames_per_packet(u64::from(format.frames_per_packet.max(1)))
        .with_extra_data(extra.to_vec().into_boxed_slice());
    let opts = AudioDecoderOptions::default();
    let inner: Box<dyn AudioDecoder> = if codec == CODEC_ID_ALAC {
        Box::new(
            AlacDecoder::try_new(&params, &opts).map_err(|e| Error::Media(format!("ALAC: {e}")))?,
        )
    } else {
        Box::new(
            AacDecoder::try_new(&params, &opts).map_err(|e| Error::Media(format!("AAC: {e}")))?,
        )
    };
    Ok(Box::new(SymphoniaDecoder {
        inner,
        channels: usize::from(format.channels.max(1)),
        scratch: Vec::new(),
    }))
}

pub fn create_alac_decoder(format: &AudioFormat, cookie: &[u8]) -> Result<Box<dyn Decoder>> {
    open(CODEC_ID_ALAC, format, cookie)
}

pub(super) fn create(format: &AudioFormat) -> Result<Box<dyn Decoder>> {
    match format.codec {
        AudioCodec::Pcm => Ok(Box::new(PcmDecoder)),
        AudioCodec::Alac => {
            let cookie = alac_cookie(format.frames_per_packet, format.sample_rate, 2, 40, 10, 14);
            create_alac_decoder(format, &cookie)
        }
        AudioCodec::AacLc => {
            // The last two bytes of the MF user data are the AudioSpecificConfig.
            let asc = aac_lc_user_data(format.sample_rate, format.channels);
            open(CODEC_ID_AAC, format, &asc[12..14])
        }
        AudioCodec::AacEld => Err(Error::NotImplemented("AAC-ELD")),
    }
}
