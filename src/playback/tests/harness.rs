use std::{
    fs,
    path::Path,
    rc::Rc,
    sync::{Mutex, MutexGuard},
};

use tokio::sync::mpsc::unbounded_channel;

use crate::{
    devices::{
        builtin::dummy::DummyDevice,
        errors::{FindError, InfoError, InitializationError, ListError, OpenError},
        format::{FormatInfo, SupportedFormat},
        traits::{Device, DeviceProvider, OutputStream},
    },
    playback::{
        dsp::spectrum::spectrum_tap,
        thread::audio_engine::{AudioEngine, EngineCycleResult},
    },
    test_support::register_test_media_providers,
};

pub fn engine_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    // currently the lock gets poisoned cause stuff's broken
    LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn configure_dummy_device(rate: u32, bit_format: &str, channels: u16) {
    // doesn't get read or changed elsewhere, should be fine
    unsafe {
        std::env::set_var("DEVICE_PROVIDER", "dummy");
        std::env::set_var("HB_DUMMY_SAMPLE_RATE", rate.to_string());
        std::env::set_var("HB_DUMMY_BIT_FORMAT", bit_format);
        std::env::set_var("HB_DUMMY_CHANNELS", channels.to_string());
        std::env::remove_var("HB_DUMMY_BOUNDED_FRAMES");
        std::env::remove_var("HB_DUMMY_DRAIN_FRAMES");
        std::env::remove_var("HB_DUMMY_DIE_AFTER_FRAMES");
    }
}

pub fn configure_bounded_device(capacity: usize, drain: usize) {
    unsafe {
        std::env::set_var("HB_DUMMY_BOUNDED_FRAMES", capacity.to_string());
        std::env::set_var("HB_DUMMY_DRAIN_FRAMES", drain.to_string());
    }
}

pub fn configure_device_death(frames: usize) {
    unsafe {
        std::env::set_var("HB_DUMMY_DIE_AFTER_FRAMES", frames.to_string());
    }
    crate::devices::builtin::dummy::arm_device_death();
}

/// Single-device test provider using `DummyDevice`'s formats under `name`.
pub struct FakeProvider {
    pub name: &'static str,
    pub open: Rc<dyn Fn() -> Box<dyn OutputStream>>,
}

impl DeviceProvider for FakeProvider {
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
        Ok(Box::new(FakeDevice {
            name: self.name,
            open: self.open.clone(),
        }))
    }
}

struct FakeDevice {
    name: &'static str,
    open: Rc<dyn Fn() -> Box<dyn OutputStream>>,
}

impl Device for FakeDevice {
    fn get_default_format(&self) -> Result<FormatInfo, InfoError> {
        Ok(FormatInfo {
            originating_provider: self.name,
            ..DummyDevice {}.get_default_format()?
        })
    }
    fn open_device(&mut self, _: FormatInfo) -> Result<Box<dyn OutputStream>, OpenError> {
        Ok((self.open)())
    }
    fn get_supported_formats(&self) -> Result<Vec<SupportedFormat>, InfoError> {
        let formats = DummyDevice {}.get_supported_formats()?;
        Ok(formats
            .into_iter()
            .map(|format| SupportedFormat {
                originating_provider: self.name,
                ..format
            })
            .collect())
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

/// Initialize a new audio engine that is playing `path` on the dummy device.
pub fn engine_playing(path: &Path) -> AudioEngine {
    register_test_media_providers();

    let mut engine = AudioEngine::new(unbounded_channel().0, spectrum_tap().0);
    engine.initialize().expect("engine initialization failed");
    engine.set_volume(1.0).expect("failed to set volume");
    engine
        .set_replaygain(1.0)
        .expect("failed to set ReplayGain");
    engine
        .open(path, false)
        .expect("failed to open the generated test WAV");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        engine.poll();
        if let Some(result) = engine.take_opened() {
            result.expect("worker could not open the generated test WAV");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker open timed out"
        );
        std::thread::park_timeout(std::time::Duration::from_millis(1));
    }
    loop {
        if engine.process_cycle() != EngineCycleResult::Pending {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "first decode timed out"
        );
        std::thread::park_timeout(std::time::Duration::from_millis(1));
    }
    engine
}

/// Run `process_cycle` until EOF, panicking on fatal errors or if EOF is
/// never reached. Returns the number of cycles run.
pub fn run_to_eof(engine: &mut AudioEngine, max_cycles: usize) -> usize {
    for cycle in 0..max_cycles {
        match engine.process_cycle() {
            EngineCycleResult::SourceEof => engine.finish_playback(),
            EngineCycleResult::Pending => {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
            EngineCycleResult::Eof => return cycle,
            EngineCycleResult::Continue
            | EngineCycleResult::Backpressured
            | EngineCycleResult::NothingToDo => {}
            EngineCycleResult::FatalError(msg) => panic!("fatal engine error: {msg}"),
        }
    }
    panic!("engine did not reach EOF within {max_cycles} cycles");
}

pub fn run_to_source_eof(engine: &mut AudioEngine, max_cycles: usize) {
    for _ in 0..max_cycles {
        match engine.process_cycle() {
            EngineCycleResult::SourceEof => return,
            EngineCycleResult::Pending => {
                std::thread::park_timeout(std::time::Duration::from_millis(1))
            }
            EngineCycleResult::FatalError(error) => panic!("{error}"),
            _ => {}
        }
    }
    panic!("source did not finish within {max_cycles} cycles");
}

pub fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

pub fn constant_signal(frames: usize, channels: usize, value: i16) -> Vec<i16> {
    vec![value; frames * channels]
}

pub fn i16_test_signal(frames: usize, channels: usize) -> Vec<i16> {
    const EDGES: [i16; 6] = [0, i16::MAX, i16::MIN, 1, -1, i16::MIN + 1];
    let mut state = 0x243F_6A88_85A3_08D3;
    (0..frames * channels)
        .map(|i| {
            EDGES
                .get(i)
                .copied()
                .unwrap_or_else(|| (xorshift64(&mut state) & 0xFFFF) as u16 as i16)
        })
        .collect()
}

pub fn f32_test_signal(frames: usize, channels: usize) -> Vec<f32> {
    const EDGES: [f32; 6] = [0.0, 1.0, -1.0, f32::EPSILON, -f32::EPSILON, 0.5];
    let mut state = 0x4528_21E6_38D0_1377;
    (0..frames * channels)
        .map(|i| {
            EDGES.get(i).copied().unwrap_or_else(|| {
                (xorshift64(&mut state) as u32 as i32) as f32 / (i32::MAX as f32 + 1.0)
            })
        })
        .collect()
}

pub fn write_wav_i16(path: &Path, rate: u32, channels: u16, interleaved: &[i16]) {
    let mut data = Vec::with_capacity(interleaved.len() * 2);
    for sample in interleaved {
        data.extend_from_slice(&sample.to_le_bytes());
    }
    write_wav(path, 1, 16, rate, channels, &data, interleaved.len());
}

pub fn write_wav_f32(path: &Path, rate: u32, channels: u16, interleaved: &[f32]) {
    let mut data = Vec::with_capacity(interleaved.len() * 4);
    for sample in interleaved {
        data.extend_from_slice(&sample.to_le_bytes());
    }
    write_wav(path, 3, 32, rate, channels, &data, interleaved.len());
}

fn write_wav(
    path: &Path,
    format_tag: u16,
    bits: u16,
    rate: u32,
    channels: u16,
    data: &[u8],
    samples: usize,
) {
    let block_align = channels * bits / 8;
    let byte_rate = rate * u32::from(block_align);
    // fmt chunk + data chunk header + (for float) a fact chunk
    let fact_len: u32 = if format_tag == 3 { 12 } else { 0 };
    let riff_len = 4 + 24 + fact_len + 8 + data.len() as u32;

    let mut out = Vec::with_capacity(riff_len as usize + 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");

    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&format_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());

    if format_tag == 3 {
        let frames = samples as u32 / u32::from(channels);
        out.extend_from_slice(b"fact");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&frames.to_le_bytes());
    }

    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);

    fs::write(path, out).expect("failed to write test WAV");
}
