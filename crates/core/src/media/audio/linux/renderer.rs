// Audio output on Linux through cpal (PulseAudio protocol, served by pipewire-pulse on current
// Debian/Ubuntu, with ALSA as the fallback host). Same contract as the WASAPI renderer: callers
// push interleaved 16-bit stereo at 44.1 kHz into a lock-free ring that the device callback drains.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};

use super::devices::find_output;
use super::{CHANNELS, SAMPLE_RATE};
use crate::{Error, Result};

// Room for the largest playout delay a receiver may add on top of its latency.
pub const MAX_EXTRA_DELAY_MS: u32 = 500;
// Requested device period: ~10 ms keeps latency low without underruns on most systems.
const PERIOD_FRAMES: u32 = 441;

struct Shared {
    stop: AtomicBool,
    volume: AtomicU32,
    flush_seq: AtomicU32,
    flush_target: AtomicU64,
    popped: AtomicU64,
    padding: AtomicU32,
    latency_ns: AtomicU64,
    period_frames: AtomicU32,
    buffer_frames: AtomicU32,
}

pub struct Renderer {
    producer: Producer<i16>,
    shared: Arc<Shared>,
    pushed: u64,
    thread: Option<JoinHandle<()>>,
}

impl Renderer {
    pub fn start(latency_ms: u32) -> Result<Self> {
        Self::start_on(latency_ms, None)
    }

    // Plays on the output with this ID (see `render_devices`), or on the default one when it is
    // `None` or no longer available.
    pub fn start_on(latency_ms: u32, device: Option<&str>) -> Result<Self> {
        let ring_samples =
            ((latency_ms + 200 + MAX_EXTRA_DELAY_MS) as usize * SAMPLE_RATE as usize / 1000)
                * CHANNELS as usize;
        let (producer, consumer) = RingBuffer::<i16>::new(ring_samples);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            flush_seq: AtomicU32::new(0),
            flush_target: AtomicU64::new(0),
            popped: AtomicU64::new(0),
            padding: AtomicU32::new(0),
            latency_ns: AtomicU64::new(0),
            period_frames: AtomicU32::new(0),
            buffer_frames: AtomicU32::new(0),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = Arc::clone(&shared);
        let device = device.map(str::to_owned);
        // cpal streams are not Send on every host, so one thread owns the stream for its lifetime.
        let thread = std::thread::Builder::new()
            .name("rustplay-audio-render".into())
            .spawn(move || render_main(sh, consumer, tx, device))
            .map_err(Error::Io)?;
        match rx.recv() {
            Ok(Ok(())) => Ok(Self {
                producer,
                shared,
                pushed: 0,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(Error::Media(
                "el hilo de audio terminó inesperadamente".into(),
            )),
        }
    }

    pub fn push(&mut self, pcm: &[i16]) -> usize {
        let n = (pcm.len() & !1).min(self.producer.slots());
        if n == 0 {
            return 0;
        }
        if let Ok(mut chunk) = self.producer.write_chunk(n) {
            let (a, b) = chunk.as_mut_slices();
            a.copy_from_slice(&pcm[..a.len()]);
            b.copy_from_slice(&pcm[a.len()..n]);
            chunk.commit_all();
        }
        self.pushed += n as u64;
        n / 2
    }

    pub fn set_volume(&mut self, linear: f32) {
        let v = if linear.is_nan() {
            0.0
        } else {
            linear.clamp(0.0, 1.0)
        };
        self.shared.volume.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn flush(&mut self) {
        self.shared
            .flush_target
            .store(self.pushed, Ordering::Release);
        self.shared.flush_seq.fetch_add(1, Ordering::Release);
    }

    pub fn buffered_frames(&self) -> usize {
        let queued = self
            .pushed
            .saturating_sub(self.shared.popped.load(Ordering::Acquire));
        queued as usize / 2 + self.shared.padding.load(Ordering::Relaxed) as usize
    }

    pub fn free_frames(&self) -> usize {
        self.producer.slots() / 2
    }

    pub fn device_latency(&self) -> Duration {
        Duration::from_nanos(self.shared.latency_ns.load(Ordering::Relaxed))
    }

    pub fn period_frames(&self) -> u32 {
        self.shared.period_frames.load(Ordering::Relaxed)
    }

    pub fn buffer_frames(&self) -> u32 {
        self.shared.buffer_frames.load(Ordering::Relaxed)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

fn pick_device(wanted: Option<&str>) -> Result<cpal::Device> {
    if let Some(id) = wanted {
        if let Some(device) = find_output(id) {
            return Ok(device);
        }
        tracing::warn!("el altavoz elegido no está disponible; se usa el predeterminado");
    }
    cpal::default_host()
        .default_output_device()
        .ok_or_else(|| Error::Media("no hay ninguna salida de audio".into()))
}

fn open_stream(
    shared: &Arc<Shared>,
    consumer: Consumer<i16>,
    wanted: Option<&str>,
) -> Result<cpal::Stream> {
    let device = pick_device(wanted)?;
    // A short fixed period when the device allows it; otherwise the server's default.
    let fixed_ok = device.supported_output_configs().is_ok_and(|mut configs| {
        configs.any(|c| match c.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => (*min..=*max).contains(&PERIOD_FRAMES),
            cpal::SupportedBufferSize::Unknown => false,
        })
    });
    let config = cpal::StreamConfig {
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
        buffer_size: if fixed_ok {
            cpal::BufferSize::Fixed(PERIOD_FRAMES)
        } else {
            cpal::BufferSize::Default
        },
    };
    let sh = Arc::clone(shared);
    let mut consumer = consumer;
    let mut popped = 0u64;
    let mut seen_flush = 0u32;
    let data = move |out: &mut [i16], info: &cpal::OutputCallbackInfo| {
        let ts = info.timestamp();
        let ahead = ts.playback.saturating_duration_since(ts.callback);
        sh.latency_ns
            .store(ahead.as_nanos() as u64, Ordering::Relaxed);
        let frames = (out.len() / CHANNELS as usize) as u32;
        sh.period_frames.store(frames, Ordering::Relaxed);
        sh.buffer_frames.store(frames, Ordering::Relaxed);
        let seq = sh.flush_seq.load(Ordering::Acquire);
        if seq != seen_flush {
            seen_flush = seq;
            let target = sh.flush_target.load(Ordering::Acquire);
            let need = (target.saturating_sub(popped) as usize).min(consumer.slots());
            if need > 0
                && let Ok(c) = consumer.read_chunk(need)
            {
                c.commit_all();
                popped += need as u64;
                sh.popped.store(popped, Ordering::Release);
            }
            out.fill(0);
            return;
        }
        let n = fill(
            out,
            &mut consumer,
            f32::from_bits(sh.volume.load(Ordering::Relaxed)),
        );
        if n > 0 {
            popped += n as u64;
            sh.popped.store(popped, Ordering::Release);
        }
        // Samples handed to the device but not yet heard, as WASAPI's padding.
        let in_device = (ahead.as_nanos() as u64 * u64::from(SAMPLE_RATE) / 1_000_000_000) as u32;
        sh.padding.store(in_device, Ordering::Relaxed);
    };
    let err = |e: cpal::Error| tracing::warn!("fallo del flujo de audio: {e}");
    let stream = match device.build_output_stream::<i16, _, _>(config, data, err, None) {
        Ok(s) => s,
        Err(e) => {
            return Err(Error::Media(format!(
                "no se pudo abrir la salida de audio: {e}"
            )));
        }
    };
    stream
        .play()
        .map_err(|e| Error::Media(format!("no se pudo iniciar el audio: {e}")))?;
    Ok(stream)
}

fn render_main(
    shared: Arc<Shared>,
    consumer: Consumer<i16>,
    ready: std::sync::mpsc::Sender<Result<()>>,
    device: Option<String>,
) {
    let stream = match open_stream(&shared, consumer, device.as_deref()) {
        Ok(s) => {
            let _ = ready.send(Ok(()));
            s
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    while !shared.stop.load(Ordering::Acquire) {
        std::thread::park_timeout(Duration::from_millis(250));
    }
    let _ = stream.pause();
}

fn fill(out: &mut [i16], consumer: &mut Consumer<i16>, gain: f32) -> usize {
    let n = consumer.slots().min(out.len());
    if n > 0
        && let Ok(chunk) = consumer.read_chunk(n)
    {
        let (a, b) = chunk.as_slices();
        out[..a.len()].copy_from_slice(a);
        out[a.len()..n].copy_from_slice(b);
        chunk.commit_all();
        if gain < 1.0 {
            for s in &mut out[..n] {
                *s = (*s as f32 * gain) as i16;
            }
        }
    }
    out[n..].fill(0);
    n
}
