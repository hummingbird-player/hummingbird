#[cfg(target_os = "linux")]
use crate::devices::builtin::alsa;
use crate::devices::resample::SampleInto;
use crate::{
    devices::{
        errors::{
            CloseError, FindError, InfoError, InitializationError, ListError, OpenError,
            ResetError, StateError, SubmissionError,
        },
        format::{BufferSize, ChannelSpec, FormatInfo, SampleFormat, SupportedFormat},
        resample::SampleFrom,
        traits::{Device, DeviceProvider, OutputStream},
        util::{AtomicF64, GainRamp, Scale, read_available},
    },
    media::{
        pipeline::{ChannelConsumers, DEFAULT_BUFFER_FRAMES},
        playback::Mute,
    },
    toasts::{Toast, emit_toast},
    util::make_unknown_error,
};
use cntp_i18n::tr;
use cpal::{
    Host, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Delay between requesting a fade-out and pausing the stream. Must exceed
/// the gain ramp length (15 ms) plus a few callback periods to ensure the
/// audio thread drains a buffer at zero gain.
const PAUSE_FADE_WAIT: Duration = Duration::from_millis(50);
/// Target callback buffer size.
const DEVICE_BUFFER_TARGET: Duration = Duration::from_millis(20);
/// Internal ring buffer target. This stays larger than the device buffer so the
/// decoder can absorb scheduling jitter without underrunning the stream.
const RING_BUFFER_TARGET: Duration = Duration::from_millis(100);

pub struct CpalProvider {
    host: Host,
}

impl Default for CpalProvider {
    fn default() -> Self {
        Self {
            host: cpal::default_host(),
        }
    }
}

impl DeviceProvider for CpalProvider {
    fn initialize(&mut self) -> Result<(), InitializationError> {
        self.host = cpal::default_host();

        info!("Using cpal host {}", self.host.id().name());

        Ok(())
    }

    fn get_devices(&mut self) -> Result<Vec<Box<dyn Device>>, ListError> {
        if self.is_pipewire() {
            return Ok(self.pipewire_sinks());
        }
        Ok(self
            .host
            .output_devices()?
            .map(|dev| self.wrap(dev, PipeWireTarget::Node))
            .collect())
    }

    fn get_default_device(&mut self) -> Result<Box<dyn Device>, FindError> {
        self.host
            .default_output_device()
            .ok_or(FindError::DeviceDoesNotExist)
            .map(|dev| self.wrap(dev, PipeWireTarget::Default))
    }

    fn get_device_by_uid(&mut self, id: &str) -> Result<Box<dyn Device>, FindError> {
        if self.is_pipewire() {
            // the PipeWire host only lists the nodes that existed when it was created,
            // so refresh to pick up newly connected sinks and drop unplugged ones
            self.refresh_host();
        }
        self.host
            .output_devices()?
            .find(|dev| CpalDevice::uid(dev).is_some_and(|uid| uid == id))
            .ok_or(FindError::DeviceDoesNotExist)
            .map(|dev| self.wrap(dev, PipeWireTarget::Node))
    }
}

impl CpalProvider {
    fn is_pipewire(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.host.id() == cpal::HostId::PipeWire
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn refresh_host(&mut self) {
        // default_host() would fall back to ALSA while PipeWire restarts, and nothing switches back
        match cpal::host_from_id(self.host.id()) {
            Ok(host) => self.host = host,
            Err(error) => warn!("Failed to refresh audio host: {error}"),
        }
    }

    fn wrap(&self, device: cpal::Device, target: PipeWireTarget) -> Box<dyn Device> {
        Box::new(CpalDevice {
            device,
            pipewire: self.is_pipewire().then_some(target),
        })
    }

    /// PipeWire's playback sinks. cpal's PipeWire host also lists sources, other applications'
    /// streams and its own placeholder defaults, none of which are output devices.
    #[cfg(target_os = "linux")]
    fn pipewire_sinks(&mut self) -> Vec<Box<dyn Device>> {
        let Some(sinks) = alsa::sink_names() else {
            return Vec::new();
        };
        self.refresh_host();
        let Ok(devices) = self.host.devices() else {
            return Vec::new();
        };
        devices
            .filter(|dev| {
                dev.id()
                    .is_ok_and(|id| sinks.iter().any(|sink| sink == id.id()))
            })
            .map(|dev| self.wrap(dev, PipeWireTarget::Node))
            .collect()
    }

    #[cfg(not(target_os = "linux"))]
    fn pipewire_sinks(&mut self) -> Vec<Box<dyn Device>> {
        Vec::new()
    }
}

#[derive(Clone, Copy)]
enum PipeWireTarget {
    /// Placeholder from `get_default_device()`, which follows the effective default sink.
    Default,
    /// A concrete PipeWire sink whose cpal device ID is its `node.name`.
    Node,
}

struct CpalDevice {
    device: cpal::Device,
    /// Set for devices from cpal's PipeWire host. Its reported formats can't be used for the
    /// settings UI: PipeWire converts whatever it's given to the sink's format, so cpal reports
    /// every format it can send (Float32 included) as supported, even when the device itself only
    /// takes, say, 16-bit integer. See [`CpalDevice::pipewire_formats`].
    pipewire: Option<PipeWireTarget>,
}

impl CpalDevice {
    /// The formats the device behind this PipeWire sink natively accepts, which are reported
    /// instead of cpal's formats (see [`CpalDevice::pipewire`]). `None` if PipeWire doesn't say.
    #[cfg(target_os = "linux")]
    fn pipewire_formats(&self, target: PipeWireTarget) -> Option<Vec<SupportedFormat>> {
        let node_name = match target {
            PipeWireTarget::Default => alsa::default_sink_name()?,
            PipeWireTarget::Node => self.device.id().ok()?.id().to_string(),
        };
        let channels = self.device.default_output_config().ok()?.channels();
        Some(
            alsa::sink_native_formats(&node_name)
                .into_iter()
                .map(|(sample_type, rate)| SupportedFormat {
                    originating_provider: "cpal",
                    sample_type,
                    sample_rates: (rate, rate),
                    buffer_size: BufferSize::Unknown,
                    channels: ChannelSpec::Count(channels),
                })
                .collect(),
        )
    }

    #[cfg(not(target_os = "linux"))]
    fn pipewire_formats(&self, _: PipeWireTarget) -> Option<Vec<SupportedFormat>> {
        None
    }

    /// cpal's stable device ID, falling back to the device's name if the host has none.
    fn uid(device: &cpal::Device) -> Option<String> {
        device
            .id()
            .map(|id| id.to_string())
            .ok()
            .or_else(|| device.description().ok().map(|v| v.name().to_string()))
    }
}

/// Full scale of cpal's 24-bit samples.
const I24_SCALE: f64 = 8_388_608.0;

impl SampleFrom<f64> for cpal::I24 {
    fn sample_from(value: f64) -> Self {
        let scaled = (value * I24_SCALE)
            .round()
            .clamp(-I24_SCALE, I24_SCALE - 1.0);
        cpal::I24::new(scaled as i32).unwrap_or(cpal::I24::new_unchecked(0))
    }
}

impl SampleInto<f64> for cpal::I24 {
    fn sample_into(self) -> f64 {
        f64::from(self.inner()) / I24_SCALE
    }
}

impl Mute for cpal::I24 {
    fn muted() -> Self {
        cpal::I24::new_unchecked(0)
    }
}

impl TryFrom<cpal::SampleFormat> for SampleFormat {
    type Error = InfoError;

    fn try_from(value: cpal::SampleFormat) -> Result<Self, Self::Error> {
        match value {
            cpal::SampleFormat::I8 => Ok(SampleFormat::Signed8),
            cpal::SampleFormat::I16 => Ok(SampleFormat::Signed16),
            cpal::SampleFormat::I24 => Ok(SampleFormat::Signed24),
            cpal::SampleFormat::I32 => Ok(SampleFormat::Signed32),
            cpal::SampleFormat::U8 => Ok(SampleFormat::Unsigned8),
            cpal::SampleFormat::U16 => Ok(SampleFormat::Unsigned16),
            cpal::SampleFormat::U32 => Ok(SampleFormat::Unsigned32),
            cpal::SampleFormat::F32 => Ok(SampleFormat::Float32),
            cpal::SampleFormat::F64 => Ok(SampleFormat::Float64),
            unsupported => Err(InfoError::SampleFmt(unsupported.to_string())),
        }
    }
}

fn cpal_config_from_info(format: &FormatInfo) -> Result<cpal::StreamConfig, ()> {
    if format.originating_provider != "cpal" {
        Err(())
    } else {
        let target_frames = frames_for_duration(format.sample_rate, DEVICE_BUFFER_TARGET);
        let buffer_size = match format.buffer_size {
            BufferSize::Range(min, max) => cpal::BufferSize::Fixed(target_frames.clamp(min, max)),
            BufferSize::Fixed(size) => cpal::BufferSize::Fixed(size),
            BufferSize::Unknown => cpal::BufferSize::Default,
        };

        Ok(cpal::StreamConfig {
            channels: format.channels.count(),
            sample_rate: format.sample_rate,
            buffer_size,
        })
    }
}

fn frames_for_duration(sample_rate: u32, duration: Duration) -> u32 {
    ((u64::from(sample_rate) * duration.as_micros() as u64) / 1_000_000).max(1) as u32
}

trait CpalSample: SizedSample + Default + Send + Sized + 'static + Mute + Scale {}

impl<T> CpalSample for T where T: SizedSample + Default + Send + Sized + 'static + Mute + Scale {}

fn create_stream_internal<T: CpalSample>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    buffer_size: usize,
    target_gain: Arc<AtomicF64>,
    underruns: Arc<AtomicU64>,
) -> Result<(cpal::Stream, Producer<T>, Arc<AtomicBool>), OpenError> {
    let (prod, mut cons) = RingBuffer::<T>::new(buffer_size);
    let channels = config.channels as usize;
    let mut ramp = GainRamp::new(config.sample_rate);

    let device_errored = Arc::new(AtomicBool::new(false));
    let error_flag = device_errored.clone();

    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let read = read_available(&mut cons, data);
            if read < data.len() {
                underruns.fetch_add(1, Ordering::Relaxed);
            }

            let target = target_gain.load(Ordering::Relaxed);
            ramp.apply(data, channels, target);
        },
        move |err: cpal::Error| {
            warn!("cpal stream error: {err}");
            // any other error makes the device controller tear the stream down and reopen it,
            // but after an underrun or a refused real-time priority the stream keeps playing
            if !matches!(
                err.kind(),
                cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
            ) {
                error_flag.store(true, Ordering::Relaxed);
            }
        },
        None,
    );

    if let Ok(stream) = stream {
        Ok((stream, prod, device_errored))
    } else if let Err(err) = stream {
        if err.kind() == cpal::ErrorKind::DeviceBusy {
            emit_toast(
                Toast::error(tr!(
                    "DEVICE_BUSY",
                    "Your default audio device couldn't be opened because it's in use by another \
                    application in Exclusive Mode. You'll have to close the other application and \
                    retry."
                ))
                .persistent(),
            );

            return Err(OpenError::PersistentError);
        }

        Err(err.into())
    } else {
        unreachable!()
    }
}

impl CpalDevice {
    fn create_stream<T>(&mut self, format: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError>
    where
        T: CpalSample + SampleFrom<f64>,
    {
        let config =
            cpal_config_from_info(&format).map_err(|_| OpenError::InvalidConfigProvider)?;
        let channels = format.channels.count();
        let ring_buffer_frames = frames_for_duration(config.sample_rate, RING_BUFFER_TARGET);
        let buffer_size = ring_buffer_frames as usize * channels as usize;
        debug!(
            "CPAL buffer size {buffer_size}, \
            ring buffer {ring_buffer_frames} frames ({buffer_size} samples)",
        );
        info!("Requesting buffer size: {buffer_size}");
        let target_gain = Arc::new(AtomicF64::new(1.0));
        let underruns = Arc::new(AtomicU64::new(0));
        let (stream, prod, device_errored) = create_stream_internal::<T>(
            &self.device,
            config,
            buffer_size,
            target_gain.clone(),
            underruns.clone(),
        )?;

        Ok(Box::new(CpalStream {
            ring_buf: prod,
            stream,
            config,
            buffer_size,
            device: self.device.clone(),
            target_gain,
            last_user_volume: 1.0,
            replaygain: 1.0,
            // worst case: a full pipeline staging buffer, interleaved
            interleave_buffer: Vec::with_capacity(DEFAULT_BUFFER_FRAMES * channels as usize),
            underruns,
            underruns_reported: 0,
            last_underrun_log: Instant::now(),
            device_errored,
            pause_at: None,
        }))
    }
}

impl Device for CpalDevice {
    fn open_device(&mut self, format: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError> {
        if format.originating_provider != "cpal" {
            Err(OpenError::InvalidConfigProvider)
        } else {
            match format.sample_type {
                SampleFormat::Signed8 => self.create_stream::<i8>(format),
                SampleFormat::Signed16 => self.create_stream::<i16>(format),
                SampleFormat::Signed24 => self.create_stream::<cpal::I24>(format),
                SampleFormat::Signed32 => self.create_stream::<i32>(format),
                SampleFormat::Unsigned8 => self.create_stream::<u8>(format),
                SampleFormat::Unsigned16 => self.create_stream::<u16>(format),
                SampleFormat::Unsigned32 => self.create_stream::<u32>(format),
                SampleFormat::Float32 => self.create_stream::<f32>(format),
                SampleFormat::Float64 => self.create_stream::<f64>(format),
                _ => Err(OpenError::InvalidSampleFormat),
            }
        }
    }

    fn get_supported_formats(&self) -> Result<Vec<SupportedFormat>, InfoError> {
        if let Some(target) = self.pipewire {
            return Ok(self.pipewire_formats(target).unwrap_or_default());
        }
        Ok(self
            .device
            .supported_output_configs()?
            .filter_map(|c| {
                let sample_type = c.sample_format().try_into().ok()?;
                Some(SupportedFormat {
                    originating_provider: "cpal",
                    sample_type,
                    sample_rates: (c.min_sample_rate(), c.max_sample_rate()),
                    buffer_size: match c.buffer_size() {
                        &cpal::SupportedBufferSize::Range { min, max } => {
                            BufferSize::Range(min, max)
                        }
                        cpal::SupportedBufferSize::Unknown => BufferSize::Unknown,
                    },
                    channels: ChannelSpec::Count(c.channels()),
                })
            })
            .collect())
    }

    fn get_default_format(&self) -> Result<FormatInfo, InfoError> {
        let format = self.device.default_output_config()?;
        Ok(FormatInfo {
            originating_provider: "cpal",
            sample_type: format.sample_format().try_into()?,
            sample_rate: format.sample_rate(),
            buffer_size: match format.buffer_size() {
                &cpal::SupportedBufferSize::Range { min, max } => BufferSize::Range(min, max),
                cpal::SupportedBufferSize::Unknown => BufferSize::Unknown,
            },
            channels: ChannelSpec::Count(format.channels()),
        })
    }

    fn get_name(&self) -> Result<String, InfoError> {
        self.device
            .description()
            .map_err(|v| v.into())
            .map(|v| v.name().to_string())
    }

    fn get_uid(&self) -> Result<String, InfoError> {
        CpalDevice::uid(&self.device).ok_or(InfoError::None)
    }

    fn requires_matching_format(&self) -> bool {
        false
    }
}

struct CpalStream<T>
where
    T: SizedSample + Default,
{
    pub ring_buf: Producer<T>,
    pub stream: cpal::Stream,
    pub config: cpal::StreamConfig,
    pub device: cpal::Device,
    pub buffer_size: usize,
    pub target_gain: Arc<AtomicF64>,
    /// most recent volume the user asked for. This is tracked separately
    /// from `target_gain` because pause-fades temporarily overwrite the
    /// shared atomic with 0.0. `play()` restores from this field.
    pub last_user_volume: f64,
    pub replaygain: f64,
    pub interleave_buffer: Vec<T>,
    pub underruns: Arc<AtomicU64>,
    /// keep track of the last log, so we don't log the same underrun multiple times
    underruns_reported: u64,
    last_underrun_log: Instant,
    device_errored: Arc<AtomicBool>,
    /// Indicates that the stream is currently fading out and needs to be paused by the specified
    /// time.
    pause_at: Option<Instant>,
}

impl<T> CpalStream<T>
where
    T: SizedSample + Default,
{
    fn report_underruns(&mut self) {
        let total = self.underruns.load(Ordering::Relaxed);
        if total > self.underruns_reported
            && self.last_underrun_log.elapsed() >= Duration::from_secs(1)
        {
            warn!(
                "audio callback underran {} time(s) ({} total)",
                total - self.underruns_reported,
                total
            );
            self.underruns_reported = total;
            self.last_underrun_log = Instant::now();
        }
    }
}

fn idle_pause_delay(samples: usize, channels: u16, rate: u32) -> Duration {
    Duration::from_secs_f64(4.0 * samples as f64 / f64::from(channels) / f64::from(rate))
}

#[cfg(test)]
#[test]
fn idle_pause_delay_counts_frames_not_interleaved_samples() {
    assert_eq!(
        idle_pause_delay(19_200, 2, 48_000),
        Duration::from_millis(800)
    );
    assert_eq!(
        idle_pause_delay(9_600, 1, 48_000),
        Duration::from_millis(800)
    );
}

impl<T> OutputStream for CpalStream<T>
where
    T: CpalSample + SampleFrom<f64>,
{
    fn close_stream(&mut self) -> Result<(), CloseError> {
        Ok(())
    }

    fn needs_input(&self) -> bool {
        self.ring_buf.slots() >= usize::from(self.config.channels)
    }

    fn queued_frames(&self) -> usize {
        (self.buffer_size - self.ring_buf.slots()) / usize::from(self.config.channels)
    }

    fn idle_pause_delay(&self) -> Duration {
        // buffer_size counts interleaved samples, not frames
        idle_pause_delay(
            self.buffer_size,
            self.config.channels,
            self.config.sample_rate,
        )
    }

    fn next_poll_delay(&self) -> Option<Duration> {
        self.pause_at
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn play(&mut self) -> Result<(), StateError> {
        self.pause_at = None;
        self.target_gain
            .store(self.last_user_volume, Ordering::Relaxed);
        self.stream.play().map_err(|v| v.into())
    }

    fn pause(&mut self) -> Result<(), StateError> {
        self.target_gain.store(0.0, Ordering::Relaxed);
        self.pause_at = Some(Instant::now() + PAUSE_FADE_WAIT);
        Ok(())
    }

    fn poll(&mut self) -> Result<(), StateError> {
        if let Some(deadline) = self.pause_at
            && Instant::now() >= deadline
        {
            self.pause_at = None;
            return self.stream.pause().map_err(|v| v.into());
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ResetError> {
        let pause_pending = self.pause_at.take().is_some();
        let (stream, prod, device_errored) = create_stream_internal::<T>(
            &self.device,
            self.config,
            self.buffer_size,
            self.target_gain.clone(),
            self.underruns.clone(),
        )?;

        self.stream = stream;
        self.ring_buf = prod;
        self.device_errored = device_errored;
        self.interleave_buffer.clear();

        if pause_pending && let Err(e) = self.stream.pause() {
            return Err(ResetError::Unknown(e.to_string()));
        }

        Ok(())
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), StateError> {
        self.last_user_volume = volume;
        if self.pause_at.is_none() {
            self.target_gain.store(volume, Ordering::Relaxed);
        }
        Ok(())
    }

    fn set_replaygain(&mut self, gain: f64) -> Result<(), StateError> {
        self.replaygain = gain;
        Ok(())
    }

    #[allow(clippy::needless_range_loop)]
    fn consume_from(
        &mut self,
        input: &mut ChannelConsumers<f64>,
    ) -> Result<usize, SubmissionError> {
        if self.device_errored.load(Ordering::Relaxed) {
            return Err(SubmissionError::DeviceError);
        }

        self.report_underruns();

        let channel_count = input.channel_count().max(1);
        let capacity_frames = self.interleave_buffer.capacity() / input.channel_count().max(1);
        let writable_frames = self.ring_buf.slots() / channel_count;
        let available = input
            .potentially_available()
            .min(capacity_frames)
            .min(writable_frames);
        if available == 0 {
            return Ok(0);
        }

        let read = input.try_read_to_staging(available);
        if read == 0 {
            return Ok(0);
        }

        let staging = input.staging();

        let channel_count = staging.len();
        let rg = self.replaygain;

        self.interleave_buffer.clear();
        debug_assert!(
            read * channel_count <= self.interleave_buffer.capacity(),
            "interleave buffer under-sized at stream creation"
        );

        for i in 0..read {
            for ch in 0..channel_count {
                let sample_f64 = staging[ch][i] * rg;
                self.interleave_buffer.push(T::sample_from(sample_f64));
            }
        }

        // The callback only frees space, so this cannot become full after the check above.
        let chunk = self
            .ring_buf
            .write_chunk_uninit(self.interleave_buffer.len())
            .expect("checked CPAL ring capacity before consuming input");
        chunk.fill_from_iter(self.interleave_buffer.iter().copied());

        Ok(read)
    }
}

make_unknown_error!(OpenError, ResetError);
make_unknown_error!(cpal::Error, StateError);
make_unknown_error!(cpal::Error, InfoError);
make_unknown_error!(cpal::Error, OpenError);
make_unknown_error!(cpal::Error, ListError);
make_unknown_error!(cpal::Error, FindError);
