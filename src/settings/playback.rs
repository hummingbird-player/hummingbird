use serde::{Deserialize, Serialize};

use crate::devices::format::SampleFormat;

use super::equalizer::EqualizerSettings;
use super::replaygain::ReplayGainSettings;

fn default_keep_current_on_queue_clear() -> bool {
    true
}

/// An output device chosen by the user. The name is kept so the device can still be shown while
/// it's disconnected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputDeviceSetting {
    /// The device's UID in the provider used by the current mode (shared or exclusive).
    pub uid: String,
    pub name: String,
}

/// User-set playback settings, to be passed to the playback thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaybackSettings {
    /// Whether or not the playback thread should allow for repeating to be disabled.
    ///
    /// If the option is false (the default), requests to set the RepeatState to NotRepeating will
    /// be processed normally. If the option is set to true, the playback thread will turn all
    /// requests to disable repeating into requests to repeat. In practice, this means that the
    /// repeat mode selection button will cycle from Repeating -> RepeatingOne instead of
    /// NotRepeating -> Repeating -> RepeatingOne.
    ///
    /// Defaults to false.
    #[serde(default)]
    pub always_repeat: bool,

    /// Determines whether or not the playback thread should handle previous track requests by
    /// jumping to the beginning of the track if the current track has been played for more than
    /// 5 seconds.
    ///
    /// If the option is false, requests to go to the previous track always result in the previous
    /// track in the queue being played. If the option is true, requests to go to the previous
    /// track will follow the previously described behavior.
    ///
    /// Currently defaults to false - this may change in the future as this appears to be fairly
    /// controversial (out of everyone I've asked it's been exactly 50/50 whether or not they
    /// prefer this behavior)
    #[serde(default)]
    pub prev_track_jump_first: bool,

    /// Determines whether or not clearing the queue should preserve the currently playing track.
    ///
    /// If the option is false, clearing the queue removes all tracks and stops playback. If the
    /// option is true, the currently playing track will be preserved in the queue when clearing.
    ///
    /// Defaults to true.
    #[serde(default = "default_keep_current_on_queue_clear")]
    pub keep_current_on_queue_clear: bool,

    /// ReplayGain settings.
    #[serde(default)]
    pub replaygain: ReplayGainSettings,

    /// Parametric equalizer settings.
    #[serde(default)]
    pub equalizer: EqualizerSettings,

    /// Whether to prevent the system screensaver and sleep while playing.
    #[serde(default)]
    pub prevent_idle: bool,

    /// Whether to open the output at each track's native sample rate before
    /// falling back to the default output format and Hummingbird's resampler.
    #[serde(default)]
    pub only_resample_when_necessary: bool,

    /// Whether to take exclusive control of the output device, which enables bit-perfect
    /// playback when possible. Only has an effect where a controlled device provider exists.
    #[serde(default, alias = "bit_perfect")]
    pub exclusive: bool,

    /// The output device, or `None` for the system default. Device UIDs differ between shared
    /// and exclusive mode, so this is reset when `exclusive` changes.
    #[serde(default)]
    pub output_device: Option<OutputDeviceSetting>,

    /// The sample format to open the output device with, or `None` to choose automatically.
    #[serde(default)]
    pub output_sample_format: Option<SampleFormat>,

    /// The sample rate to open the output device at, or `None` to choose automatically.
    #[serde(default)]
    pub output_sample_rate: Option<u32>,

    /// When enabled, removes the current track from the queue when it finishes playing.
    ///
    /// Defaults to false.
    #[serde(default)]
    pub consume: bool,
}

impl PlaybackSettings {
    /// Whether exclusive mode is enabled and supported on this platform.
    pub fn exclusive_active(&self) -> bool {
        crate::devices::builtin::CONTROLLED_DEVICE_PROVIDER.is_some() && self.exclusive
    }
}

#[allow(clippy::derivable_impls)]
impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            always_repeat: false,
            prev_track_jump_first: false,
            keep_current_on_queue_clear: true,
            replaygain: ReplayGainSettings::default(),
            equalizer: EqualizerSettings::default(),
            prevent_idle: false,
            only_resample_when_necessary: false,
            exclusive: false,
            output_device: None,
            output_sample_format: None,
            output_sample_rate: None,
            consume: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_bit_perfect_setting_enables_exclusive_mode() {
        let settings: PlaybackSettings = serde_json::from_str(r#"{"bit_perfect": true}"#).unwrap();
        assert!(settings.exclusive);
        assert_eq!(settings.output_device, None);
        assert_eq!(settings.output_sample_format, None);
        assert_eq!(settings.output_sample_rate, None);
    }

    #[test]
    fn output_settings_round_trip() {
        let settings = PlaybackSettings {
            exclusive: true,
            output_device: Some(OutputDeviceSetting {
                uid: "hw:CARD=K7,DEV=0".into(),
                name: "FiiO K7".into(),
            }),
            output_sample_format: Some(SampleFormat::Signed24),
            output_sample_rate: Some(96_000),
            ..PlaybackSettings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(
            serde_json::from_str::<PlaybackSettings>(&json).unwrap(),
            settings
        );
    }
}
