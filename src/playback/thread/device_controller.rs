use std::sync::Arc;

use tracing::{error, info, warn};

#[cfg(target_os = "linux")]
use crate::devices::builtin::alsa::{self, AlsaProvider};
#[cfg(target_os = "windows")]
use crate::devices::builtin::wasapi::{self, WasapiProvider};
use crate::{
    devices::{
        builtin::{CONTROLLED_DEVICE_PROVIDER, cpal::CpalProvider, dummy::DummyDeviceProvider},
        errors::{FindError, OpenError, ResetError, StateError, SubmissionError},
        format::{ChannelSpec, FormatInfo, SampleFormat, choose_sample_format},
        traits::{Device, DeviceProvider, OutputStream},
    },
    media::pipeline::ChannelConsumers,
    playback::events::{OutputDeviceInfo, OutputDeviceList, OutputFormats},
};

#[cfg(not(feature = "heap-profileable"))]
const DEFAULT_DEVICE_PROVIDER: &str = "cpal";
#[cfg(feature = "heap-profileable")]
const DEFAULT_DEVICE_PROVIDER: &str = "dummy";

/// Sample rates offered for devices that report a continuous range instead of a list.
const STANDARD_SAMPLE_RATES: [u32; 13] = [
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    352_800, 384_000,
];

/// Sample formats the user can choose between.
const SELECTABLE_SAMPLE_FORMATS: [SampleFormat; 5] = [
    SampleFormat::Signed16,
    SampleFormat::Signed24,
    SampleFormat::Signed32,
    SampleFormat::Float32,
    SampleFormat::Float64,
];

// magic numbers for piecewise volume % to float scale function
pub const LN_50: f64 = 3.91202300543_f64;
pub const LINEAR_SCALING_COEFFICIENT: f64 = 0.295751527165_f64;

/// Error type for device controller operations.
#[derive(Debug)]
pub enum DeviceError {
    NoProvider,
    NoDevice,
    NoStream,
    OpenError(OpenError),
    FindError(FindError),
    StateError(StateError),
    ResetError(ResetError),
    SubmissionError(SubmissionError),
}

impl From<OpenError> for DeviceError {
    fn from(e: OpenError) -> Self {
        DeviceError::OpenError(e)
    }
}

impl From<FindError> for DeviceError {
    fn from(e: FindError) -> Self {
        DeviceError::FindError(e)
    }
}

impl From<StateError> for DeviceError {
    fn from(e: StateError) -> Self {
        DeviceError::StateError(e)
    }
}

impl From<ResetError> for DeviceError {
    fn from(e: ResetError) -> Self {
        DeviceError::ResetError(e)
    }
}

impl From<SubmissionError> for DeviceError {
    fn from(e: SubmissionError) -> Self {
        DeviceError::SubmissionError(e)
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceError::NoProvider => write!(f, "No device provider available"),
            DeviceError::NoDevice => write!(f, "No device available"),
            DeviceError::NoStream => write!(f, "No stream available"),
            DeviceError::OpenError(e) => write!(f, "Open error: {:?}", e),
            DeviceError::FindError(e) => write!(f, "Find error: {:?}", e),
            DeviceError::StateError(e) => write!(f, "State error: {:?}", e),
            DeviceError::ResetError(e) => write!(f, "Reset error: {:?}", e),
            DeviceError::SubmissionError(e) => write!(f, "Submission error: {:?}", e),
        }
    }
}

impl std::error::Error for DeviceError {}

/// Controller for audio device and stream management.
///
/// This component handles all interactions with device providers, devices,
/// and output streams, including device selection, stream creation,
/// playback control, and volume management.
pub struct DeviceController {
    device_provider: Option<Box<dyn DeviceProvider>>,
    device: Option<Box<dyn Device>>,
    stream: Option<Box<dyn OutputStream>>,
    current_format: Option<FormatInfo>,
    device_name: Option<Arc<str>>,
    /// Sample rate of the device's default format, refreshed whenever a stream is created.
    default_sample_rate: Option<u32>,
    last_volume: f64,
    last_replaygain: f64,
    conversion_check: bool,
    idle_pause_at: Option<std::time::Instant>,
    /// UID of the device to open, or `None` for the provider's default device.
    selected_device: Option<String>,
    /// Sample format to open the device with when it supports it, overriding the automatic
    /// choice.
    forced_sample_format: Option<SampleFormat>,
    /// `(sample_type, sample_rate)` that `open_device` rejected for the current stream before
    /// falling back to the default format, so `needs_reopen` doesn't retry the same failing
    /// request on every track change.
    failed_request: Option<(SampleFormat, u32)>,
}

impl DeviceController {
    pub fn new() -> Self {
        Self {
            device_provider: None,
            device: None,
            stream: None,
            current_format: None,
            device_name: None,
            default_sample_rate: None,
            last_volume: 1.0,
            last_replaygain: 1.0,
            conversion_check: false,
            idle_pause_at: None,
            selected_device: None,
            forced_sample_format: None,
            failed_request: None,
        }
    }

    /// Sets the device and sample format used by the next `create_stream`. Returns whether
    /// anything changed.
    pub fn set_output(
        &mut self,
        device: Option<String>,
        sample_format: Option<SampleFormat>,
    ) -> bool {
        let changed = self.selected_device != device || self.forced_sample_format != sample_format;
        self.selected_device = device;
        self.forced_sample_format = sample_format;
        changed
    }

    /// The selected device, or the default device if none is selected or it can't be found.
    /// The returned flag is whether the selected device was found.
    fn target_device(&mut self) -> Result<(Box<dyn Device>, bool), DeviceError> {
        let provider = self
            .device_provider
            .as_mut()
            .ok_or(DeviceError::NoProvider)?;
        if let Some(uid) = &self.selected_device {
            match provider.get_device_by_uid(uid) {
                Ok(device) => return Ok((device, true)),
                Err(error) => {
                    warn!("Selected output device {uid} unavailable ({error:?}); using default")
                }
            }
        }
        Ok((provider.get_default_device()?, false))
    }

    /// Lists the provider's devices and the formats the selected device can be opened with.
    pub fn list_devices(&mut self, exclusive: bool) -> OutputDeviceList {
        let mut list = OutputDeviceList {
            exclusive,
            ..Default::default()
        };
        let Some(provider) = self.device_provider.as_mut() else {
            return list;
        };

        match provider.get_devices() {
            Ok(devices) => {
                for device in devices {
                    let (Ok(uid), Ok(name)) = (device.get_uid(), device.get_name()) else {
                        continue;
                    };
                    if !list.devices.iter().any(|d| d.uid == uid) {
                        list.devices.push(OutputDeviceInfo { uid, name });
                    }
                }
            }
            Err(error) => warn!("Failed to list output devices: {error:?}"),
        }

        // exclusive mode locks format/rate to the source, so probing formats is unnecessary and
        // can stall the playback thread or disturb ALSA/WASAPI devices
        if exclusive {
            return list;
        }

        // the open device has already been probed, and probing it again may disturb it
        let open = self.device.as_deref().filter(|open| {
            self.selected_device
                .as_ref()
                .is_none_or(|uid| open.get_uid().is_ok_and(|open| open == *uid))
        });
        let probed = match open {
            Some(device) => Ok((supported_pairs(device), true)),
            None => self
                .target_device()
                .map(|(device, found)| (supported_pairs(&*device), found)),
        };
        match probed {
            Ok((pairs, found)) if !pairs.is_empty() => {
                let device = self.selected_device.clone().filter(|_| found);
                list.formats = Some(OutputFormats { device, pairs });
            }
            Ok(_) => {}
            Err(error) => warn!("No output device to list formats for: {error}"),
        }
        list
    }

    /// Initialize the device provider based on the environment or platform defaults.
    ///
    /// `exclusive` selects [`CONTROLLED_DEVICE_PROVIDER`] where the platform has one. An explicit
    /// `DEVICE_PROVIDER` environment variable always wins.
    pub fn initialize_provider(&mut self, exclusive: bool) {
        let requested_device_provider = std::env::var("DEVICE_PROVIDER").unwrap_or_else(|_| {
            match CONTROLLED_DEVICE_PROVIDER {
                Some(controlled) if exclusive => controlled,
                _ => DEFAULT_DEVICE_PROVIDER,
            }
            .to_string()
        });

        self.initialize_provider_by_name(&requested_device_provider);
    }

    /// Initialize a specific device provider by name.
    pub fn initialize_provider_by_name(&mut self, provider_name: &str) {
        match provider_name {
            "pulse" => {
                warn!("pulseaudio supported by cpal");
                warn!("Falling back to CPAL");
                self.device_provider = Some(Box::new(CpalProvider::default()));
            }
            "win_audiograph" => {
                warn!("win_audiograph support was removed in 0.4");
                warn!("cpal is now feature-complete on windows");
                warn!("Falling back to CPAL");
                self.device_provider = Some(Box::new(CpalProvider::default()));
            }
            "cpal" => {
                self.device_provider = Some(Box::new(CpalProvider::default()));
            }
            "dummy" => {
                self.device_provider = Some(Box::new(DummyDeviceProvider::new()));
            }
            #[cfg(target_os = "linux")]
            alsa::PROVIDER_NAME => {
                self.device_provider = Some(Box::new(AlsaProvider::default()));
            }
            #[cfg(target_os = "windows")]
            wasapi::PROVIDER_NAME => {
                self.device_provider = Some(Box::new(WasapiProvider::default()));
            }
            _ => {
                warn!("Unknown device provider: {}", provider_name);
                warn!("Falling back to CPAL");
                self.device_provider = Some(Box::new(CpalProvider::default()));
            }
        }

        if let Err(e) = self.device_provider.as_mut().unwrap().initialize() {
            error!("Failed to initialize device provider: {}", e);
            warn!("Audio may not play");
        }
    }

    /// Check if a stream is currently open.
    pub fn has_stream(&self) -> bool {
        self.stream.is_some()
    }

    pub fn queued_frames(&self) -> usize {
        self.stream
            .as_ref()
            .map_or(0, |stream| stream.queued_frames())
    }

    pub fn next_poll_delay(&self) -> Option<std::time::Duration> {
        self.stream
            .as_ref()
            .and_then(|stream| stream.next_poll_delay())
            .into_iter()
            .chain(
                self.idle_pause_at
                    .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now())),
            )
            .min()
    }

    /// Create a new stream with the specified channel configuration.
    ///
    /// Requested channels and sample rate override the device's default format. On devices that
    /// require a matching format, `source_format` picks the device sample format that best
    /// preserves the source (see [`choose_sample_format`]).
    /// If opening the requested format fails, retries with the complete default format.
    /// Returns the format that was actually opened.
    pub fn create_stream(
        &mut self,
        channels: Option<ChannelSpec>,
        sample_rate: Option<u32>,
        source_format: Option<SampleFormat>,
    ) -> Result<FormatInfo, DeviceError> {
        self.close_stream();

        let (mut device, _) = self.target_device()?;

        let default_format = device
            .get_default_format()
            .map_err(|_| DeviceError::NoDevice)?;
        self.default_sample_rate = Some(default_format.sample_rate);

        let forced = self.forced_sample_format;
        let requested = (channels.is_some()
            || sample_rate.is_some()
            || source_format.is_some()
            || forced.is_some())
        .then(|| {
            let mut format = FormatInfo {
                originating_provider: default_format.originating_provider,
                sample_type: default_format.sample_type,
                sample_rate: sample_rate.unwrap_or(default_format.sample_rate),
                buffer_size: default_format.buffer_size,
                channels: channels.unwrap_or_else(|| default_format.channels.clone()),
            };
            let sample_type = target_sample_format(&*device, &format, source_format, forced);
            if let Some(forced) = forced
                && sample_type != Some(forced)
            {
                warn!(
                    "Device doesn't support {forced:?} at {} Hz; choosing automatically",
                    format.sample_rate
                );
            }
            if let Some(sample_type) = sample_type {
                if let Some(source) = source_format
                    && forced != Some(sample_type)
                    && sample_type.bits() < source.bits()
                {
                    warn!(
                        "Device has no lossless format for {source:?} at {} Hz; using {sample_type:?}",
                        format.sample_rate
                    );
                }
                format.sample_type = sample_type;
            }
            format
        })
        .filter(|format| *format != default_format);

        let mut failed_request = None;
        let (stream, opened_format) = if let Some(req) = requested {
            match device.open_device(req.clone()) {
                Ok(stream) => (stream, req),
                Err(OpenError::PersistentError) => return Err(OpenError::PersistentError.into()),
                Err(e) => {
                    warn!(
                        ?default_format,
                        "Failed to open device with requested format: {:?}", e
                    );
                    warn!("Falling back to default format");
                    failed_request = Some((req.sample_type, req.sample_rate));
                    (device.open_device(default_format.clone())?, default_format)
                }
            }
        } else {
            (device.open_device(default_format.clone())?, default_format)
        };

        self.stream = Some(stream);
        self.current_format = Some(opened_format.clone());
        self.failed_request = failed_request;
        self.device_name = device.get_name().ok().map(Arc::from);
        self.device = Some(device);

        if let Some(stream) = &mut self.stream {
            stream.set_volume(self.last_volume).ok();
            stream.set_replaygain(self.last_replaygain).ok();
            stream.set_conversion_check(self.conversion_check);
        }

        info!(
            "Opened device: {:?}, format: {:?}, rate: {}, channel_count: {}",
            self.device.as_ref().and_then(|d| d.get_name().ok()),
            opened_format.sample_type,
            opened_format.sample_rate,
            opened_format.channels.count()
        );

        Ok(opened_format)
    }

    /// Whether the current stream differs from what `create_stream(None, sample_rate,
    /// source_format)` would open now. `None` arguments never force a reopen.
    pub fn needs_reopen(
        &self,
        sample_rate: Option<u32>,
        source_format: Option<SampleFormat>,
    ) -> bool {
        let (Some(current), Some(device)) = (&self.current_format, &self.device) else {
            return false;
        };
        let forced = self.forced_sample_format;
        let rate = sample_rate.unwrap_or(current.sample_rate);
        if source_format.is_none()
            && rate == current.sample_rate
            && forced.is_none_or(|forced| forced == current.sample_type)
        {
            return false;
        }
        let mut planned = FormatInfo {
            sample_rate: rate,
            ..current.clone()
        };
        if let Some(sample_type) = target_sample_format(&**device, &planned, source_format, forced)
        {
            planned.sample_type = sample_type;
        }
        if self.failed_request == Some((planned.sample_type, planned.sample_rate)) {
            return false;
        }
        planned.sample_rate != current.sample_rate || planned.sample_type != current.sample_type
    }

    pub fn has_provider(&self) -> bool {
        self.device_provider.is_some()
    }

    /// Close the current stream.
    pub fn close_stream(&mut self) {
        self.idle_pause_at = None;
        if let Some(mut stream) = self.stream.take()
            && let Err(e) = stream.close_stream()
        {
            warn!("Failed to close stream: {:?}", e);
        }
        self.current_format = None;
        self.failed_request = None;
        self.device_name = None;
        self.device = None;
    }

    #[cfg(test)]
    pub(super) fn set_provider(&mut self, provider: Box<dyn DeviceProvider>) {
        self.device_provider = Some(provider);
    }

    /// Start playback on the current stream.
    pub fn play(&mut self) -> Result<(), DeviceError> {
        self.idle_pause_at = None;
        let stream = self.stream.as_mut().ok_or(DeviceError::NoStream)?;
        stream.play()?;
        Ok(())
    }

    /// Pause playback on the current stream.
    pub fn pause(&mut self) -> Result<(), DeviceError> {
        self.idle_pause_at = None;
        let stream = self.stream.as_mut().ok_or(DeviceError::NoStream)?;
        stream.pause()?;
        Ok(())
    }

    /// Advance any deferred stream work (e.g. completing an async pause fade). No-op with no
    /// stream.
    pub fn poll(&mut self) -> Result<(), DeviceError> {
        if self
            .idle_pause_at
            .is_some_and(|deadline| deadline <= std::time::Instant::now())
        {
            self.pause()?;
        }
        if let Some(stream) = &mut self.stream {
            stream.poll()?;
        }
        Ok(())
    }

    /// Reset the stream buffer.
    pub fn reset(&mut self) -> Result<(), DeviceError> {
        self.idle_pause_at = None;
        let stream = self.stream.as_mut().ok_or(DeviceError::NoStream)?;
        stream.reset()?;
        Ok(())
    }

    /// Leave submitted audio untouched, then pause if playback stays idle.
    pub fn finish(&mut self) {
        self.idle_pause_at = self
            .stream
            .as_ref()
            .map(|stream| std::time::Instant::now() + stream.idle_pause_delay());
    }

    /// Consume samples from ring buffer consumers and submit them to the device.
    pub fn consume_from(
        &mut self,
        input: &mut ChannelConsumers<f64>,
    ) -> Result<usize, DeviceError> {
        let stream = self.stream.as_mut().ok_or(DeviceError::NoStream)?;
        let count = stream.consume_from(input)?;
        Ok(count)
    }

    /// Set the playback volume (0.0 to 1.0, already scaled).
    pub fn set_volume(&mut self, volume: f64) -> Result<(), DeviceError> {
        let volume_scaled = if volume >= 0.99_f64 {
            1_f64
        } else if volume > 0.1 {
            f64::exp(LN_50 * volume) / 50_f64
        } else {
            volume * LINEAR_SCALING_COEFFICIENT
        };

        self.last_volume = volume_scaled;

        if let Some(stream) = &mut self.stream {
            stream.set_volume(volume_scaled)?;
        }

        Ok(())
    }

    /// Set the ReplayGain multiplier (linear).
    pub fn set_replaygain(&mut self, gain: f64) -> Result<(), DeviceError> {
        self.last_replaygain = gain;

        if let Some(stream) = &mut self.stream {
            stream.set_replaygain(gain)?;
        }

        Ok(())
    }

    pub fn volume_is_unity(&self) -> bool {
        self.last_volume == 1.0
    }

    pub fn replaygain_is_unity(&self) -> bool {
        self.last_replaygain == 1.0
    }

    pub fn set_conversion_check(&mut self, enabled: bool) {
        self.conversion_check = enabled;
        if let Some(stream) = &mut self.stream {
            stream.set_conversion_check(enabled);
        }
    }

    /// See [`OutputStream::valid_bits`].
    pub fn valid_bits(&self) -> Option<u32> {
        self.stream.as_ref().and_then(|stream| stream.valid_bits())
    }

    /// See [`OutputStream::conversion_exact`].
    pub fn conversion_exact(&self) -> Option<bool> {
        self.stream
            .as_ref()
            .and_then(|stream| stream.conversion_exact())
    }

    pub fn device_name(&self) -> Option<Arc<str>> {
        self.device_name.clone()
    }

    /// Get the current stream format, if a stream is open.
    pub fn current_format(&self) -> Option<&FormatInfo> {
        self.current_format.as_ref()
    }

    /// Sample rate that a stream would get without a requested rate override.
    pub fn default_sample_rate(&self) -> Option<u32> {
        self.default_sample_rate
    }
}

/// Every selectable sample format and rate `device` supports at its default channel count.
fn supported_pairs(device: &dyn Device) -> Vec<(SampleFormat, u32)> {
    let channels = device
        .get_default_format()
        .ok()
        .map(|format| format.channels.count());
    let Ok(supported) = device.get_supported_formats() else {
        return Vec::new();
    };
    let mut pairs: Vec<(SampleFormat, u32)> = Vec::new();
    for format in supported {
        if channels.is_some_and(|channels| channels != format.channels.count())
            || !SELECTABLE_SAMPLE_FORMATS.contains(&format.sample_type)
        {
            continue;
        }
        let (min, max) = format.sample_rates;
        let rates: Vec<u32> = if min == max {
            vec![min]
        } else {
            STANDARD_SAMPLE_RATES
                .into_iter()
                .filter(|rate| (min..=max).contains(rate))
                .collect()
        };
        for rate in rates {
            if !pairs.contains(&(format.sample_type, rate)) {
                pairs.push((format.sample_type, rate));
            }
        }
    }
    pairs
}

/// Whether `device` supports `sample_type` at `format`'s rate and channel count.
fn supports_sample_format(
    device: &dyn Device,
    format: &FormatInfo,
    sample_type: SampleFormat,
) -> bool {
    device.get_supported_formats().is_ok_and(|supported| {
        supported.iter().any(|supported| {
            supported.sample_type == sample_type
                && (supported.sample_rates.0..=supported.sample_rates.1)
                    .contains(&format.sample_rate)
                && supported.channels.count() == format.channels.count()
        })
    })
}

/// `forced` if the device supports it at `format`'s rate and channel count, otherwise the
/// automatic choice from [`matching_sample_format`].
fn target_sample_format(
    device: &dyn Device,
    format: &FormatInfo,
    source_format: Option<SampleFormat>,
    forced: Option<SampleFormat>,
) -> Option<SampleFormat> {
    if let Some(forced) = forced
        && supports_sample_format(device, format, forced)
    {
        return Some(forced);
    }
    matching_sample_format(device, format, source_format)
}

/// For devices that must be fed their exact format, the supported sample format at `format`'s
/// rate and channel count that best preserves `source_format`.
fn matching_sample_format(
    device: &dyn Device,
    format: &FormatInfo,
    source_format: Option<SampleFormat>,
) -> Option<SampleFormat> {
    if !device.requires_matching_format() {
        return None;
    }
    let supported: Vec<SampleFormat> = device
        .get_supported_formats()
        .ok()?
        .into_iter()
        .filter(|supported| {
            (supported.sample_rates.0..=supported.sample_rates.1).contains(&format.sample_rate)
                && supported.channels.count() == format.channels.count()
        })
        .map(|supported| supported.sample_type)
        .collect();
    choose_sample_format(source_format, &supported)
}

impl Default for DeviceController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{
        builtin::dummy::DummyDevice,
        errors::{FindError, InfoError, InitializationError, ListError},
        format::{FormatInfo, SupportedFormat},
        traits::{Device, DeviceProvider},
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::{Duration, Instant},
    };

    struct Output {
        pauses: Rc<Cell<usize>>,
        resets: Rc<Cell<usize>>,
    }

    impl OutputStream for Output {
        fn close_stream(&mut self) -> Result<(), crate::devices::errors::CloseError> {
            Ok(())
        }
        fn needs_input(&self) -> bool {
            true
        }
        fn idle_pause_delay(&self) -> Duration {
            Duration::from_millis(800)
        }
        fn play(&mut self) -> Result<(), StateError> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), StateError> {
            self.pauses.set(self.pauses.get() + 1);
            Ok(())
        }
        fn reset(&mut self) -> Result<(), ResetError> {
            self.resets.set(self.resets.get() + 1);
            Ok(())
        }
        fn set_volume(&mut self, _: f64) -> Result<(), StateError> {
            Ok(())
        }
        fn consume_from(
            &mut self,
            _: &mut ChannelConsumers<f64>,
        ) -> Result<usize, SubmissionError> {
            Ok(0)
        }
    }

    struct FormatProvider {
        attempts: Rc<RefCell<Vec<u32>>>,
    }

    impl DeviceProvider for FormatProvider {
        fn initialize(&mut self) -> Result<(), InitializationError> {
            Ok(())
        }

        fn get_devices(&mut self) -> Result<Vec<Box<dyn Device>>, ListError> {
            Ok(vec![])
        }

        fn get_device_by_uid(&mut self, _: &str) -> Result<Box<dyn Device>, FindError> {
            self.get_default_device()
        }

        fn get_default_device(&mut self) -> Result<Box<dyn Device>, FindError> {
            Ok(Box::new(FormatDevice {
                attempts: self.attempts.clone(),
            }))
        }
    }

    struct FormatDevice {
        attempts: Rc<RefCell<Vec<u32>>>,
    }

    impl Device for FormatDevice {
        fn get_default_format(&self) -> Result<FormatInfo, InfoError> {
            let mut format = DummyDevice {}.get_default_format()?;
            format.sample_rate = 48_000;
            Ok(format)
        }

        fn open_device(&mut self, format: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError> {
            self.attempts.borrow_mut().push(format.sample_rate);
            if format.sample_rate != 48_000 {
                return Err(OpenError::Unknown("unsupported rate".into()));
            }
            Ok(Box::new(Output {
                pauses: Rc::new(Cell::new(0)),
                resets: Rc::new(Cell::new(0)),
            }))
        }

        fn get_supported_formats(&self) -> Result<Vec<SupportedFormat>, InfoError> {
            DummyDevice {}.get_supported_formats()
        }

        fn get_name(&self) -> Result<String, InfoError> {
            DummyDevice {}.get_name()
        }

        fn get_uid(&self) -> Result<String, InfoError> {
            DummyDevice {}.get_uid()
        }

        fn requires_matching_format(&self) -> bool {
            true
        }
    }

    /// Every `(uid, sample format, rate)` a [`ListedDevice`] was opened with.
    type OpenLog = Rc<RefCell<Vec<(&'static str, SampleFormat, u32)>>>;

    /// A device with a configurable name and format list that records what it was opened with.
    struct ListedDevice {
        uid: &'static str,
        formats: Vec<SupportedFormat>,
        opened: OpenLog,
    }

    impl Device for ListedDevice {
        fn get_default_format(&self) -> Result<FormatInfo, InfoError> {
            let mut format = DummyDevice {}.get_default_format()?;
            format.sample_type = SampleFormat::Signed16;
            format.sample_rate = 48_000;
            format.channels = ChannelSpec::Count(2);
            Ok(format)
        }

        fn open_device(&mut self, format: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError> {
            self.opened
                .borrow_mut()
                .push((self.uid, format.sample_type, format.sample_rate));
            Ok(Box::new(Output {
                pauses: Rc::new(Cell::new(0)),
                resets: Rc::new(Cell::new(0)),
            }))
        }

        fn get_supported_formats(&self) -> Result<Vec<SupportedFormat>, InfoError> {
            Ok(self.formats.clone())
        }

        fn get_name(&self) -> Result<String, InfoError> {
            Ok(format!("{} name", self.uid))
        }

        fn get_uid(&self) -> Result<String, InfoError> {
            Ok(self.uid.to_string())
        }

        fn requires_matching_format(&self) -> bool {
            true
        }
    }

    struct ListedProvider {
        opened: OpenLog,
    }

    impl ListedProvider {
        fn device(&self, uid: &'static str) -> ListedDevice {
            let format = |sample_type, rates, channels| SupportedFormat {
                originating_provider: "dummy",
                sample_type,
                sample_rates: rates,
                buffer_size: crate::devices::format::BufferSize::Unknown,
                channels: ChannelSpec::Count(channels),
            };
            let formats = match uid {
                "default" => vec![format(SampleFormat::Signed16, (48_000, 48_000), 2)],
                _ => vec![
                    format(SampleFormat::Signed16, (44_100, 48_000), 2),
                    format(SampleFormat::Signed24, (96_000, 96_000), 2),
                    // other channel counts and unselectable formats aren't offered
                    format(SampleFormat::Signed32, (192_000, 192_000), 6),
                    format(SampleFormat::Unsigned8, (48_000, 48_000), 2),
                ],
            };
            ListedDevice {
                uid,
                formats,
                opened: self.opened.clone(),
            }
        }
    }

    impl DeviceProvider for ListedProvider {
        fn initialize(&mut self) -> Result<(), InitializationError> {
            Ok(())
        }

        fn get_devices(&mut self) -> Result<Vec<Box<dyn Device>>, ListError> {
            Ok(vec![
                Box::new(self.device("default")),
                Box::new(self.device("dac")),
            ])
        }

        fn get_device_by_uid(&mut self, uid: &str) -> Result<Box<dyn Device>, FindError> {
            match uid {
                "dac" => Ok(Box::new(self.device("dac"))),
                _ => Err(FindError::DeviceDoesNotExist),
            }
        }

        fn get_default_device(&mut self) -> Result<Box<dyn Device>, FindError> {
            Ok(Box::new(self.device("default")))
        }
    }

    fn listed_controller() -> (DeviceController, OpenLog) {
        let opened = Rc::new(RefCell::new(Vec::new()));
        let mut controller = DeviceController::new();
        controller.set_provider(Box::new(ListedProvider {
            opened: opened.clone(),
        }));
        (controller, opened)
    }

    #[test]
    fn lists_devices_and_the_selected_devices_formats() {
        let (mut controller, _) = listed_controller();

        let list = controller.list_devices(false);
        assert_eq!(
            list.devices
                .iter()
                .map(|d| (d.uid.as_str(), d.name.as_str()))
                .collect::<Vec<_>>(),
            [("default", "default name"), ("dac", "dac name")]
        );
        assert_eq!(
            list.formats,
            Some(OutputFormats {
                device: None,
                pairs: vec![(SampleFormat::Signed16, 48_000)],
            })
        );

        controller.set_output(Some("dac".into()), None);
        let list = controller.list_devices(false);
        assert!(!list.exclusive);
        assert_eq!(
            list.formats,
            Some(OutputFormats {
                device: Some("dac".into()),
                pairs: vec![
                    (SampleFormat::Signed16, 44_100),
                    (SampleFormat::Signed16, 48_000),
                    (SampleFormat::Signed24, 96_000),
                ],
            })
        );

        // exclusive mode skips format probing because the UI locks format/rate to the source
        let list = controller.list_devices(true);
        assert!(list.exclusive);
        assert_eq!(list.formats, None);

        // a missing device falls back to the default, which the list must not claim to describe
        controller.set_output(Some("unplugged".into()), None);
        let list = controller.list_devices(false);
        assert_eq!(
            list.formats,
            Some(OutputFormats {
                device: None,
                pairs: vec![(SampleFormat::Signed16, 48_000)],
            })
        );
    }

    #[test]
    fn list_devices_leaves_formats_none_without_a_provider() {
        let mut controller = DeviceController::new();
        let list = controller.list_devices(false);
        assert_eq!(list.formats, None);
    }

    #[test]
    fn opens_the_selected_device_with_the_forced_format() {
        let (mut controller, opened) = listed_controller();

        assert!(controller.set_output(Some("dac".into()), Some(SampleFormat::Signed24)));
        assert!(!controller.set_output(Some("dac".into()), Some(SampleFormat::Signed24)));
        let format = controller.create_stream(None, Some(96_000), None).unwrap();
        assert_eq!(
            (format.sample_type, format.sample_rate),
            (SampleFormat::Signed24, 96_000)
        );
        assert!(!controller.needs_reopen(Some(96_000), None));

        // unsupported at this rate, so the automatic choice is used instead
        let format = controller
            .create_stream(None, Some(48_000), Some(SampleFormat::Signed16))
            .unwrap();
        assert_eq!(format.sample_type, SampleFormat::Signed16);
        assert!(!controller.needs_reopen(Some(48_000), Some(SampleFormat::Signed16)));

        controller.set_output(Some("unplugged".into()), None);
        controller.create_stream(None, None, None).unwrap();
        assert_eq!(
            &*opened.borrow(),
            &[
                ("dac", SampleFormat::Signed24, 96_000),
                ("dac", SampleFormat::Signed16, 48_000),
                ("default", SampleFormat::Signed16, 48_000),
            ]
        );
    }

    #[test]
    fn requested_rate_falls_back_to_the_default_format() {
        let attempts = Rc::new(RefCell::new(Vec::new()));
        let mut controller = DeviceController::new();
        controller.set_provider(Box::new(FormatProvider {
            attempts: attempts.clone(),
        }));

        let opened = controller.create_stream(None, Some(44_100), None).unwrap();

        assert_eq!(opened.sample_rate, 48_000);
        assert_eq!(&*attempts.borrow(), &[44_100, 48_000]);
        // repeating the same failing request must not trigger a reopen loop
        assert!(!controller.needs_reopen(Some(44_100), None));
        assert!(controller.needs_reopen(Some(96_000), None));
    }

    #[test]
    fn natural_completion_schedules_a_cancellable_pause_without_resetting() {
        let pauses = Rc::new(Cell::new(0));
        let resets = Rc::new(Cell::new(0));
        let mut device = DeviceController::new();
        device.stream = Some(Box::new(Output {
            pauses: pauses.clone(),
            resets: resets.clone(),
        }));
        let before = Instant::now();
        device.finish();
        assert!(device.idle_pause_at.unwrap() >= before + Duration::from_millis(800));
        device.poll().unwrap();
        assert_eq!((pauses.get(), resets.get()), (0, 0));

        device.idle_pause_at = Some(Instant::now());
        device.play().unwrap();
        device.poll().unwrap();
        assert_eq!(pauses.get(), 0);
        assert!(device.idle_pause_at.is_none());

        device.finish();
        device.idle_pause_at = Some(Instant::now());
        device.poll().unwrap();
        device.poll().unwrap();
        assert_eq!((pauses.get(), resets.get()), (1, 0));

        device.finish();
        device.reset().unwrap();
        assert!(device.idle_pause_at.is_none());
        device.finish();
        device.close_stream();
        assert!(device.idle_pause_at.is_none());
    }
}
