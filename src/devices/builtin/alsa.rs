mod device;
mod eld;
mod format;
#[cfg(test)]
mod hardware_tests;
mod pipewire_info;
mod reserve;
mod session;
mod stream;

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use alsa::{Direction, card, ctl::Ctl};
use tracing::{debug, info};

use crate::devices::{
    builtin::cpal::CpalProvider,
    errors::{FindError, InfoError, InitializationError, ListError, OpenError},
    format::{FormatInfo, SupportedFormat},
    traits::{Device, DeviceProvider, OutputStream},
};

use self::{
    device::{AlsaDevice, FormatCache},
    pipewire_info::{PipeWireOutputs, PipeWireSink},
};

pub const PROVIDER_NAME: &str = "alsa";

/// The `node.name`s of PipeWire's playback sinks (which cpal's PipeWire host uses as device IDs).
/// `None` if PipeWire isn't running.
pub(crate) fn sink_names() -> Option<Vec<String>> {
    Some(
        pipewire_info::query()?
            .sinks
            .into_iter()
            .map(|sink| sink.name)
            .collect(),
    )
}

/// The `node.name` of PipeWire's effective default playback sink. `None` if PipeWire isn't
/// running or has no default sink.
pub(crate) fn default_sink_name() -> Option<String> {
    pipewire_info::query()?.current_sink
}

/// Sample formats and rates the device behind the PipeWire sink named `node_name` natively
/// accepts, ignoring channel counts (PipeWire remixes channels between streams and sinks). Empty
/// if PipeWire doesn't report it.
pub(crate) fn sink_native_formats(
    node_name: &str,
) -> Vec<(crate::devices::format::SampleFormat, u32)> {
    let Some(sink_formats) =
        pipewire_info::sink_formats(pipewire_info::SinkKey::Name(node_name.to_string()))
    else {
        return Vec::new();
    };
    let mut formats = Vec::new();
    for sink in sink_formats {
        for encoding in format::ALL_ENCODINGS
            .into_iter()
            .filter(|e| sink.encodings.contains(e))
        {
            let sample_format = encoding.sample_format();
            for rate in device::PROBE_RATES
                .into_iter()
                .filter(|&r| sink.rates.contains(r))
            {
                if !formats.contains(&(sample_format, rate)) {
                    formats.push((sample_format, rate));
                }
            }
        }
    }
    formats
}

/// PipeWire device names (`alsa_card.*`) by ALSA card ID. Cached because PipeWire doesn't list
/// cards we hold.
static CARD_NAMES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
/// ALSA `(card_id, pcm_device)` by PipeWire sink name. Cached because PipeWire doesn't list
/// sinks for cards we hold.
static SINK_PCMS: LazyLock<Mutex<HashMap<String, (String, u32)>>> = LazyLock::new(Mutex::default);
/// The last default sink PipeWire reported.
static LAST_SINK: Mutex<Option<String>> = Mutex::new(None);
const CARD_WAIT: Duration = Duration::from_millis(250);
const CARD_WAIT_ATTEMPTS: u32 = 8;

#[derive(Debug, PartialEq, Eq)]
enum SinkResolution {
    Alsa {
        /// Index into `devices`.
        index: usize,
        sink: Option<String>,
    },
    /// Non-ALSA default (e.g. Bluetooth), played through the shared output.
    NonAlsa {
        sink: String,
        description: Option<String>,
    },
    /// ALSA sink whose card isn't in PipeWire yet.
    WaitForAlsa(String),
    NoSink,
}

/// Reports PipeWire's sink description instead of ALSA's `"default"` PCM name.
struct FallbackDevice {
    inner: Box<dyn Device>,
    name: Option<String>,
}

impl Device for FallbackDevice {
    fn open_device(&mut self, format: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError> {
        self.inner.open_device(format)
    }

    fn get_supported_formats(&self) -> Result<Vec<SupportedFormat>, InfoError> {
        self.inner.get_supported_formats()
    }

    fn get_default_format(&self) -> Result<FormatInfo, InfoError> {
        self.inner.get_default_format()
    }

    fn get_name(&self) -> Result<String, InfoError> {
        match &self.name {
            Some(name) => Ok(name.clone()),
            None => self.inner.get_name(),
        }
    }

    fn get_uid(&self) -> Result<String, InfoError> {
        self.inner.get_uid()
    }

    fn requires_matching_format(&self) -> bool {
        self.inner.requires_matching_format()
    }
}

fn index_of(devices: &[AlsaDevice], (card_id, pcm_device): &(String, u32)) -> Option<usize> {
    devices
        .iter()
        .position(|d| d.card_id() == card_id && d.pcm_device() == *pcm_device)
}

fn record_sink_pcms(
    devices: &[AlsaDevice],
    sinks: &[PipeWireSink],
    sink_pcms: &mut HashMap<String, (String, u32)>,
) {
    for sink in sinks {
        let Some((card, pcm_device)) = sink.pcm else {
            continue;
        };
        if let Some(device) = devices
            .iter()
            .find(|d| d.card == card && d.pcm_device() == pcm_device)
        {
            sink_pcms.insert(
                sink.name.clone(),
                (device.card_id().to_string(), pcm_device),
            );
        }
    }
}

fn match_sink_to_device(
    devices: &[AlsaDevice],
    sink: &str,
    sink_pcms: &HashMap<String, (String, u32)>,
    card_names: &HashMap<String, String>,
) -> Option<usize> {
    if let Some(pcm) = sink_pcms.get(sink) {
        return index_of(devices, pcm);
    }
    devices.iter().position(|device| {
        card_names
            .get(device.card_id())
            .is_some_and(|card_name| pipewire_info::sink_matches_card(sink, card_name))
    })
}

fn resolve_named_sink(
    devices: &[AlsaDevice],
    sink_name: &str,
    sinks: &[PipeWireSink],
    sink_pcms: &HashMap<String, (String, u32)>,
    card_names: &HashMap<String, String>,
) -> SinkResolution {
    let live = sinks.iter().find(|s| s.name == sink_name);
    let is_alsa = live.is_some_and(|s| s.pcm.is_some()) || sink_name.starts_with("alsa_output.");
    if !is_alsa {
        return SinkResolution::NonAlsa {
            sink: sink_name.to_string(),
            description: live.and_then(|s| s.description.clone()),
        };
    }
    match match_sink_to_device(devices, sink_name, sink_pcms, card_names) {
        Some(index) => SinkResolution::Alsa {
            index,
            sink: Some(sink_name.to_string()),
        },
        None => SinkResolution::WaitForAlsa(sink_name.to_string()),
    }
}

/// Follows `default.audio.sink`, but while the configured sink is missing, stays on a card we
/// hold or are rebuilding, since PipeWire hides a held card's sink and moves the default.
fn resolve_default_sink(
    devices: &[AlsaDevice],
    outputs: &PipeWireOutputs,
    sink_pcms: &HashMap<String, (String, u32)>,
    card_names: &HashMap<String, String>,
    last_device: Option<&(String, u32)>,
    last_sink: Option<&str>,
    is_held_or_rebuilding: impl Fn(i32) -> bool,
) -> SinkResolution {
    let is_live = |sink: &str| outputs.sinks.iter().any(|s| s.name == sink);
    let held = |index: &usize| is_held_or_rebuilding(devices[*index].card);

    if !outputs.configured_sink.as_deref().is_some_and(is_live) {
        if let Some(configured) = outputs.configured_sink.as_deref()
            && let Some(index) =
                match_sink_to_device(devices, configured, sink_pcms, card_names).filter(held)
        {
            return SinkResolution::Alsa {
                index,
                sink: Some(configured.to_string()),
            };
        }
        if let Some(index) = last_device
            .and_then(|last| index_of(devices, last))
            .filter(held)
        {
            return SinkResolution::Alsa { index, sink: None };
        }
    }

    if let Some(current) = outputs.current_sink.as_deref() {
        return resolve_named_sink(devices, current, &outputs.sinks, sink_pcms, card_names);
    }

    if let Some(configured) = outputs.configured_sink.as_deref()
        && (is_live(configured)
            || (configured.starts_with("alsa_output.")
                && !devices.is_empty()
                && outputs.sinks.is_empty()))
    {
        return resolve_named_sink(devices, configured, &outputs.sinks, sink_pcms, card_names);
    }

    if let Some(last) = last_sink
        && let Some(index) = match_sink_to_device(devices, last, sink_pcms, card_names).filter(held)
    {
        return SinkResolution::Alsa {
            index,
            sink: Some(last.to_string()),
        };
    }

    SinkResolution::NoSink
}

#[derive(Default)]
pub struct AlsaProvider {
    /// Probing non-USB cards may take them from the sound server, so results are cached.
    format_cache: FormatCache,
    /// The last `(card_id, pcm_device)` chosen as the default, used when the default sink can't
    /// be matched
    last_device: Option<(String, u32)>,
}

impl Drop for AlsaProvider {
    fn drop(&mut self) {
        // give the cards back before another provider opens a stream on them
        reserve::release_lingering();
    }
}

impl AlsaProvider {
    /// Returns `Alsa` or `NonAlsa`, retrying while PipeWire sets up a card.
    fn default_target(&self, devices: &[AlsaDevice]) -> Option<SinkResolution> {
        for attempt in 0..=CARD_WAIT_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CARD_WAIT);
            }
            let mut outputs = pipewire_info::query()?;
            let resolution = {
                let mut names = CARD_NAMES.lock().unwrap();
                for (name, card_id) in std::mem::take(&mut outputs.cards) {
                    names.insert(card_id, name);
                }
                let mut sink_pcms = SINK_PCMS.lock().unwrap();
                record_sink_pcms(devices, &outputs.sinks, &mut sink_pcms);
                let last_sink = LAST_SINK.lock().unwrap().clone();
                resolve_default_sink(
                    devices,
                    &outputs,
                    &sink_pcms,
                    &names,
                    self.last_device.as_ref(),
                    last_sink.as_deref(),
                    |card| reserve::is_lingering(card) || reserve::recently_released(card),
                )
            };

            match resolution {
                SinkResolution::Alsa {
                    sink: Some(ref sink),
                    ..
                }
                | SinkResolution::NonAlsa { ref sink, .. } => {
                    *LAST_SINK.lock().unwrap() = Some(sink.clone());
                    return Some(resolution);
                }
                SinkResolution::Alsa { .. } => return Some(resolution),
                SinkResolution::WaitForAlsa(sink) => {
                    debug!("card for {sink} not in PipeWire yet; waiting");
                }
                // WirePlumber may still be starting up or setting up the only card
                SinkResolution::NoSink if outputs.sinks.is_empty() && !devices.is_empty() => {}
                SinkResolution::NoSink => return None,
            }
        }
        None
    }

    fn devices(&self) -> Vec<AlsaDevice> {
        let mut devices = Vec::new();
        for card in card::Iter::new().filter_map(Result::ok) {
            let Ok(ctl) = Ctl::from_card(&card, false) else {
                continue;
            };
            let Ok(info) = ctl.card_info() else {
                continue;
            };
            let card_id = info.get_id().unwrap_or_default().to_string();
            let card_name = info.get_name().unwrap_or_default().to_string();

            let playback: Vec<(u32, String)> = alsa::ctl::DeviceIter::new(&ctl)
                .filter_map(|device| {
                    let pcm = ctl.pcm_info(device as u32, 0, Direction::Playback).ok()?;
                    Some((
                        device as u32,
                        pcm.get_name().unwrap_or_default().to_string(),
                    ))
                })
                .collect();
            let several = playback.len() > 1;
            for (pcm_device, pcm_name) in playback {
                let name = if several {
                    format!("{card_name} ({pcm_name})")
                } else {
                    card_name.clone()
                };
                devices.push(AlsaDevice::new(
                    card.get_index(),
                    card_id.clone(),
                    pcm_device,
                    name,
                    self.format_cache.clone(),
                ));
            }
        }
        devices
    }
}

impl DeviceProvider for AlsaProvider {
    fn initialize(&mut self) -> Result<(), InitializationError> {
        self.format_cache.borrow_mut().clear();
        info!("Using ALSA hw devices with device reservation");
        Ok(())
    }

    fn get_devices(&mut self) -> Result<Vec<Box<dyn Device>>, ListError> {
        Ok(self
            .devices()
            .into_iter()
            .map(|device| Box::new(device) as Box<dyn Device>)
            .collect())
    }

    /// The default PipeWire sink's PCM, falling back to CPAL for non-ALSA sinks or the last/first
    /// ALSA device.
    fn get_default_device(&mut self) -> Result<Box<dyn Device>, FindError> {
        let mut devices = self.devices();
        let index = match self.default_target(&devices) {
            Some(SinkResolution::Alsa { index, .. }) => index,
            Some(SinkResolution::NonAlsa { sink, description }) => {
                info!("Default sink {sink} is not an ALSA device; using shared audio output");
                reserve::release_lingering();
                self.last_device = None;
                let inner = CpalProvider::default().get_default_device()?;
                return Ok(Box::new(FallbackDevice {
                    inner,
                    name: description,
                }));
            }
            _ if devices.is_empty() => return Err(FindError::DeviceDoesNotExist),
            _ => self
                .last_device
                .as_ref()
                .and_then(|last| {
                    debug!("default sink not matched to a PCM; staying on {last:?}");
                    index_of(&devices, last)
                })
                .unwrap_or_else(|| {
                    debug!("default sink not matched to a PCM; using the first device");
                    0
                }),
        };
        let device = devices.swap_remove(index);
        self.last_device = Some((device.card_id().to_string(), device.pcm_device()));
        Ok(Box::new(device))
    }

    fn get_device_by_uid(&mut self, id: &str) -> Result<Box<dyn Device>, FindError> {
        self.devices()
            .into_iter()
            .find(|device| device.get_uid().is_ok_and(|uid| uid == id))
            .map(|device| Box::new(device) as Box<dyn Device>)
            .ok_or(FindError::DeviceDoesNotExist)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(card: i32, card_id: &str, pcm_device: u32) -> AlsaDevice {
        AlsaDevice::new(
            card,
            card_id.into(),
            pcm_device,
            String::new(),
            FormatCache::default(),
        )
    }

    fn alsa_sink(name: &str, card: i32, pcm_device: u32) -> PipeWireSink {
        PipeWireSink {
            name: name.into(),
            description: None,
            pcm: Some((card, pcm_device)),
        }
    }

    fn resolve(
        devices: &[AlsaDevice],
        outputs: PipeWireOutputs,
        mut sink_pcms: HashMap<String, (String, u32)>,
        last_device: Option<(&str, u32)>,
        held: impl Fn(i32) -> bool,
    ) -> SinkResolution {
        record_sink_pcms(devices, &outputs.sinks, &mut sink_pcms);
        let last_device =
            last_device.map(|(card_id, pcm_device)| (card_id.to_string(), pcm_device));
        resolve_default_sink(
            devices,
            &outputs,
            &sink_pcms,
            &HashMap::new(),
            last_device.as_ref(),
            None,
            held,
        )
    }

    #[test]
    fn matches_exact_pcm_on_multi_pcm_card() {
        let devices = [
            device(0, "PCH", 0),
            device(0, "PCH", 3),
            device(0, "PCH", 7),
        ];
        let card_names = HashMap::new();
        let mut sink_pcms = HashMap::new();
        let sinks = [
            alsa_sink("alsa_output.pci-0000_00_1f.3.analog-stereo", 0, 0),
            alsa_sink("alsa_output.pci-0000_00_1f.3.hdmi-stereo", 0, 3),
            alsa_sink("alsa_output.pci-0000_00_1f.3.hdmi-stereo-extra1", 0, 7),
        ];

        record_sink_pcms(&devices, &sinks, &mut sink_pcms);

        assert_eq!(
            match_sink_to_device(
                &devices,
                "alsa_output.pci-0000_00_1f.3.hdmi-stereo",
                &sink_pcms,
                &card_names,
            ),
            Some(1)
        );
        assert_eq!(
            match_sink_to_device(
                &devices,
                "alsa_output.pci-0000_00_1f.3.hdmi-stereo-extra1",
                &sink_pcms,
                &card_names,
            ),
            Some(2)
        );
        // PipeWire omits held cards, so the cached mapping persists
        record_sink_pcms(&devices, &[], &mut sink_pcms);
        assert_eq!(
            match_sink_to_device(
                &devices,
                "alsa_output.pci-0000_00_1f.3.hdmi-stereo",
                &sink_pcms,
                &card_names,
            ),
            Some(1)
        );
        record_sink_pcms(
            &devices,
            &[alsa_sink("alsa_output.pci-0000_00_1f.3.hdmi-stereo", 0, 7)],
            &mut sink_pcms,
        );
        assert_eq!(
            match_sink_to_device(
                &devices,
                "alsa_output.pci-0000_00_1f.3.hdmi-stereo",
                &sink_pcms,
                &card_names,
            ),
            Some(2)
        );
    }

    const PCH_ANALOG: &str = "alsa_output.pci-0000_00_1f.3.analog-stereo";
    const HDMI: &str = "alsa_output.pci-0000_01_00.1.hdmi-stereo";
    const K7: &str = "alsa_output.usb-FiiO_K7-00.analog-stereo";
    const BLUETOOTH: &str = "bluez_output.AA_BB_CC_DD_EE_FF.1";

    fn alsa(index: usize, sink: Option<&str>) -> SinkResolution {
        SinkResolution::Alsa {
            index,
            sink: sink.map(str::to_string),
        }
    }

    #[test]
    fn absent_configured_sink_uses_current_default_without_waiting() {
        let devices = [device(0, "PCH", 0), device(1, "HDMI", 3)];
        let outputs = PipeWireOutputs {
            configured_sink: Some(K7.into()),
            current_sink: Some(HDMI.into()),
            sinks: vec![alsa_sink(PCH_ANALOG, 0, 0), alsa_sink(HDMI, 1, 3)],
            ..Default::default()
        };
        let sink_pcms = HashMap::from([(K7.into(), ("K7".into(), 0))]);

        assert_eq!(
            resolve(&devices, outputs, sink_pcms, Some(("K7", 0)), |_| false),
            alsa(1, Some(HDMI))
        );
    }

    #[test]
    fn unplugged_configured_sink_stays_on_held_card() {
        // PCH is hidden while held, so WirePlumber moved the default to HDMI
        let devices = [device(0, "PCH", 0), device(1, "HDMI", 3)];
        let outputs = PipeWireOutputs {
            configured_sink: Some(K7.into()),
            current_sink: Some(HDMI.into()),
            sinks: vec![alsa_sink(HDMI, 1, 3)],
            ..Default::default()
        };

        assert_eq!(
            resolve(
                &devices,
                outputs,
                HashMap::new(),
                Some(("PCH", 0)),
                |card| { card == 0 }
            ),
            alsa(0, None)
        );
    }

    #[test]
    fn held_configured_card_stays_selected_while_pipewire_hides_it() {
        let devices = [device(0, "PCH", 0), device(4, "K7", 0)];
        let outputs = || PipeWireOutputs {
            configured_sink: Some(K7.into()),
            current_sink: Some(PCH_ANALOG.into()),
            sinks: vec![alsa_sink(PCH_ANALOG, 0, 0)],
            ..Default::default()
        };
        let sink_pcms = || HashMap::from([(K7.into(), ("K7".into(), 0))]);

        assert_eq!(
            resolve(&devices, outputs(), sink_pcms(), Some(("K7", 0)), |card| {
                card == 4
            }),
            alsa(1, Some(K7))
        );
        // not held by us (profile off or another app), so follow WirePlumber
        assert_eq!(
            resolve(&devices, outputs(), sink_pcms(), Some(("K7", 0)), |_| false),
            alsa(0, Some(PCH_ANALOG))
        );
    }

    #[test]
    fn held_unconfigured_card_stays_selected_during_reopen() {
        let devices = [device(0, "PCH", 0), device(4, "K7", 0)];
        let outputs = PipeWireOutputs {
            current_sink: Some(PCH_ANALOG.into()),
            sinks: vec![alsa_sink(PCH_ANALOG, 0, 0)],
            ..Default::default()
        };

        assert_eq!(
            resolve(&devices, outputs, HashMap::new(), Some(("K7", 0)), |card| {
                card == 4
            }),
            alsa(1, None)
        );
    }

    #[test]
    fn bluetooth_default_sink_falls_back_to_non_alsa() {
        let devices = [device(0, "PCH", 0)];
        let outputs = PipeWireOutputs {
            configured_sink: Some(BLUETOOTH.into()),
            current_sink: Some(BLUETOOTH.into()),
            sinks: vec![
                alsa_sink(PCH_ANALOG, 0, 0),
                PipeWireSink {
                    name: BLUETOOTH.into(),
                    description: Some("WH-1000XM4".into()),
                    pcm: None,
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            resolve(
                &devices,
                outputs,
                HashMap::new(),
                Some(("PCH", 0)),
                |card| { card == 0 }
            ),
            SinkResolution::NonAlsa {
                sink: BLUETOOTH.into(),
                description: Some("WH-1000XM4".into()),
            }
        );
    }
}
