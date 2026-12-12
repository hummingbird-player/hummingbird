use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use rtrb::{Consumer, Producer, RingBuffer};
use tracing::{debug, error, warn};

use crate::{
    devices::{
        errors::{
            CloseError, ExclusiveAccessError, OpenError, ResetError, StateError, SubmissionError,
        },
        resample::{SampleFrom, SampleInto},
        traits::OutputStream,
        util::{AtomicF64, Scale},
    },
    media::pipeline::{ChannelConsumers, DEFAULT_BUFFER_FRAMES},
};

/// Delay between requesting a fade-out and stopping the device. See the cpal provider.
pub(super) const PAUSE_FADE_WAIT: Duration = Duration::from_millis(50);
/// Internal ring buffer target. Larger than cpal's, since no sound server buffers behind it.
const RING_BUFFER_TARGET: Duration = Duration::from_millis(200);
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DETACH_WAIT: Duration = Duration::from_millis(50);

pub(super) trait ExclusiveSample:
    Copy + Scale + SampleFrom<f64> + SampleInto<f64> + Send + 'static
{
}

impl<T> ExclusiveSample for T where
    T: Copy + Scale + SampleFrom<f64> + SampleInto<f64> + Send + 'static
{
}

/// State shared between a stream and its render thread.
pub(super) struct Shared {
    pub(super) target_gain: AtomicF64,
    pub(super) errored: AtomicBool,
    pub(super) underruns: AtomicU64,
}

#[derive(Debug)]
pub(super) enum AcquireError {
    /// Another application is using the device and won't release it.
    Busy,
    /// The system is configured not to allow exclusive control of the device.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    NotAllowed,
    /// We don't have permission to access the device directly, usually because of a sandbox.
    #[cfg(target_os = "linux")]
    Sandboxed,
    Other(String),
}

pub(super) enum Command {
    /// Acquire the device if needed and start rendering.
    Play(mpsc::Sender<Result<(), AcquireError>>),
    /// Stop rendering. The backend decides when the device is handed back.
    Pause,
    Reset(mpsc::Sender<()>),
}

struct PendingPlay {
    result: mpsc::Receiver<Result<(), AcquireError>>,
    deadline: Instant,
}

struct PendingReset {
    done: mpsc::Receiver<()>,
    /// Armed after any preceding `PendingPlay` finishes (commands run FIFO).
    deadline: Option<Instant>,
}

/// What a backend supplies to [`ExclusiveStream::open`].
pub(super) struct StreamConfig {
    /// The backend's name for logging, for example "WASAPI".
    pub(super) backend: &'static str,
    pub(super) thread_name: &'static str,
    pub(super) rate: u32,
    pub(super) channels: u16,
    /// Significant bits per sample, if fewer than the sample type holds (24-in-32).
    pub(super) valid_bits: Option<u32>,
    /// Timeout for `play` and `reset` replies in `poll`.
    pub(super) command_timeout: Duration,
    /// Shows a toast explaining why the device couldn't be acquired. Not called for `Other`.
    pub(super) report_acquire_error: fn(&AcquireError),
}

pub(super) struct ExclusiveStream<T: ExclusiveSample> {
    config: StreamConfig,
    producer: Producer<T>,
    commands: mpsc::Sender<Command>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    ring_samples: usize,
    /// See `CpalStream::last_user_volume`.
    last_user_volume: f64,
    replaygain: f64,
    pause_at: Option<Instant>,
    pending_play: Option<PendingPlay>,
    pending_reset: Option<PendingReset>,
    /// Play cancelled by `pause`, which the render thread may still be running.
    cancelled_play: Option<mpsc::Receiver<Result<(), AcquireError>>>,
    underruns_reported: u64,
    last_underrun_log: Instant,
    interleave_buffer: Vec<T>,
    /// Frames submitted since the stream opened or was last reset.
    submitted_frames: u64,
    /// `submitted_frames` when a sample last failed to convert exactly to the device format.
    last_inexact_frame: Option<u64>,
    /// Whether `consume_from` checks that each sample converts exactly. Off unless bit-perfect
    /// playback asks for it.
    verify_conversion: bool,
}

pub(super) fn frames_for_duration(sample_rate: u32, duration: Duration) -> u32 {
    ((u64::from(sample_rate) * duration.as_micros() as u64) / 1_000_000).max(1) as u32
}

/// Whether `value` reaches the device unchanged as `sample`. It has to convert to the sample type
/// exactly, and fit within the bits the device actually uses.
fn converts_exactly<T: ExclusiveSample>(value: f64, sample: T, valid_bits: Option<u32>) -> bool {
    // every supported sample type converts to f64 exactly, so a mismatch means the conversion
    // rounded or clipped
    sample.sample_into() == value
        && valid_bits.is_none_or(|bits| {
            // scaling by a power of two is exact, so any fraction is a bit the device drops
            (value * f64::from(1u32 << (bits - 1))).fract() == 0.0
        })
}

impl<T: ExclusiveSample> ExclusiveStream<T> {
    /// Starts `render` on its own thread. The device isn't acquired until `play` is called.
    pub(super) fn open<F>(config: StreamConfig, render: F) -> Result<Self, OpenError>
    where
        F: FnOnce(Consumer<T>, Arc<Shared>, mpsc::Receiver<Command>) + Send + 'static,
    {
        let channels = usize::from(config.channels);
        let ring_frames = frames_for_duration(config.rate, RING_BUFFER_TARGET) as usize;
        let ring_samples = ring_frames * channels;
        let (producer, consumer) = RingBuffer::<T>::new(ring_samples);
        let shared = Arc::new(Shared {
            target_gain: AtomicF64::new(1.0),
            errored: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
        });
        let (commands, receiver) = mpsc::channel();

        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name(config.thread_name.into())
            .spawn(move || render(consumer, thread_shared, receiver))
            .map_err(|e| OpenError::Unknown(e.to_string()))?;

        Ok(Self {
            producer,
            commands,
            thread: Some(thread),
            shared,
            ring_samples,
            last_user_volume: 1.0,
            replaygain: 1.0,
            pause_at: None,
            pending_play: None,
            pending_reset: None,
            cancelled_play: None,
            underruns_reported: 0,
            last_underrun_log: Instant::now(),
            interleave_buffer: Vec::with_capacity(DEFAULT_BUFFER_FRAMES * channels),
            submitted_frames: 0,
            last_inexact_frame: None,
            verify_conversion: false,
            config,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| format!("{} render thread exited", self.config.backend))
    }

    fn no_response(&self) -> String {
        format!("{} render thread did not respond", self.config.backend)
    }

    fn has_pending_command(&self) -> bool {
        self.pending_play.is_some() || self.pending_reset.is_some()
    }

    /// Consumes ready replies, so only call while stopping the render thread.
    fn render_thread_busy(&self) -> bool {
        fn waiting<T>(reply: &mpsc::Receiver<T>) -> bool {
            matches!(reply.try_recv(), Err(TryRecvError::Empty))
        }
        self.pending_play
            .as_ref()
            .is_some_and(|pending| waiting(&pending.result))
            || self
                .pending_reset
                .as_ref()
                .is_some_and(|pending| waiting(&pending.done))
            || self.cancelled_play.as_ref().is_some_and(waiting)
    }

    fn finish_acquire_error(&self, error: AcquireError) -> StateError {
        let reason = match &error {
            AcquireError::Busy => ExclusiveAccessError::DeviceInUse,
            AcquireError::NotAllowed => ExclusiveAccessError::NotAllowed,
            #[cfg(target_os = "linux")]
            AcquireError::Sandboxed => ExclusiveAccessError::Sandboxed,
            AcquireError::Other(message) => return StateError::Unknown(message.clone()),
        };
        (self.config.report_acquire_error)(&error);
        StateError::ExclusiveUnavailable(reason)
    }

    fn stop_render_thread(&mut self) {
        if let Some(thread) = self.thread.take() {
            let busy = self.render_thread_busy();
            // dropping the sender ends the render thread's loop
            let (closed, _) = mpsc::channel();
            self.commands = closed;

            if busy {
                let deadline = Instant::now() + DETACH_WAIT;
                while !thread.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if !thread.is_finished() {
                    warn!(
                        "{} render thread still busy during close; detaching",
                        self.config.backend
                    );
                    return;
                }
            }

            if thread.join().is_err() {
                error!("{} render thread panicked", self.config.backend);
            }
        }
    }

    fn report_underruns(&mut self) {
        let total = self.shared.underruns.load(Ordering::Relaxed);
        if total > self.underruns_reported
            && self.last_underrun_log.elapsed() >= Duration::from_secs(1)
        {
            debug!(
                "{} buffer underran {} time(s) ({} total)",
                self.config.backend,
                total - self.underruns_reported,
                total
            );
            self.underruns_reported = total;
            self.last_underrun_log = Instant::now();
        }
    }
}

#[cfg(test)]
pub(super) fn poll_until_settled(stream: &mut dyn OutputStream) -> Result<(), StateError> {
    while let Some(delay) = stream.next_poll_delay() {
        std::thread::sleep(delay.min(Duration::from_millis(1)));
        stream.poll()?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn play_blocking(stream: &mut dyn OutputStream) -> Result<(), StateError> {
    stream.play()?;
    poll_until_settled(stream)
}

impl<T: ExclusiveSample> Drop for ExclusiveStream<T> {
    fn drop(&mut self) {
        self.stop_render_thread();
    }
}

impl<T: ExclusiveSample> OutputStream for ExclusiveStream<T> {
    fn close_stream(&mut self) -> Result<(), CloseError> {
        self.stop_render_thread();
        Ok(())
    }

    fn needs_input(&self) -> bool {
        !self.has_pending_command() && self.producer.slots() >= usize::from(self.config.channels)
    }

    fn queued_frames(&self) -> usize {
        (self.ring_samples - self.producer.slots()) / usize::from(self.config.channels)
    }

    fn idle_pause_delay(&self) -> Duration {
        Duration::from_secs_f64(
            4.0 * self.ring_samples as f64
                / f64::from(self.config.channels)
                / f64::from(self.config.rate),
        )
    }

    fn valid_bits(&self) -> Option<u32> {
        self.config.valid_bits
    }

    fn set_conversion_check(&mut self, enabled: bool) {
        if self.verify_conversion != enabled {
            self.verify_conversion = enabled;
            self.submitted_frames = 0;
            self.last_inexact_frame = None;
        }
    }

    fn conversion_exact(&self) -> Option<bool> {
        if !self.verify_conversion || self.submitted_frames == 0 {
            return None;
        }
        Some(
            self.last_inexact_frame
                .is_none_or(|frame| self.submitted_frames - frame >= u64::from(self.config.rate)),
        )
    }

    fn next_poll_delay(&self) -> Option<Duration> {
        let pause_delay = self
            .pause_at
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let pending_delay = self.has_pending_command().then_some(PENDING_POLL_INTERVAL);
        pause_delay.into_iter().chain(pending_delay).min()
    }

    fn play(&mut self) -> Result<(), StateError> {
        self.pause_at = None;
        self.shared
            .target_gain
            .store(self.last_user_volume, Ordering::Relaxed);

        if self.pending_play.is_some() {
            return Ok(());
        }

        let (reply, result) = mpsc::channel();
        self.send(Command::Play(reply))
            .map_err(StateError::Unknown)?;
        self.pending_play = Some(PendingPlay {
            result,
            deadline: Instant::now() + self.config.command_timeout,
        });
        Ok(())
    }

    fn pause(&mut self) -> Result<(), StateError> {
        self.shared.target_gain.store(0.0, Ordering::Relaxed);
        if let Some(pending) = self.pending_play.take() {
            self.cancelled_play = Some(pending.result);
            self.pause_at = None;
            self.send(Command::Pause).map_err(StateError::Unknown)?;
            return Ok(());
        }
        self.pause_at = Some(Instant::now() + PAUSE_FADE_WAIT);
        Ok(())
    }

    fn poll(&mut self) -> Result<(), StateError> {
        if let Some(deadline) = self.pause_at
            && Instant::now() >= deadline
        {
            self.pause_at = None;
            self.send(Command::Pause).map_err(StateError::Unknown)?;
        }

        // a timed-out command stays pending, so closing the stream knows the thread is busy
        if let Some(pending) = &self.pending_play {
            match pending.result.try_recv() {
                Ok(Ok(())) => self.pending_play = None,
                Ok(Err(error)) => {
                    self.pending_play = None;
                    return Err(self.finish_acquire_error(error));
                }
                Err(TryRecvError::Empty) if Instant::now() < pending.deadline => {}
                Err(_) => return Err(StateError::Unknown(self.no_response())),
            }
        }

        if self.pending_play.is_none()
            && let Some(pending) = &mut self.pending_reset
        {
            let deadline = *pending
                .deadline
                .get_or_insert_with(|| Instant::now() + self.config.command_timeout);
            match pending.done.try_recv() {
                Ok(()) => self.pending_reset = None,
                Err(TryRecvError::Empty) if Instant::now() < deadline => {}
                Err(_) => return Err(StateError::Unknown(self.no_response())),
            }
        }

        Ok(())
    }

    fn reset(&mut self) -> Result<(), ResetError> {
        if self.pause_at.take().is_some() {
            self.send(Command::Pause).map_err(ResetError::Unknown)?;
        }
        let (reply, done) = mpsc::channel();
        self.send(Command::Reset(reply))
            .map_err(ResetError::Unknown)?;
        let deadline = self
            .pending_play
            .is_none()
            .then(|| Instant::now() + self.config.command_timeout);
        self.pending_reset = Some(PendingReset { done, deadline });
        self.submitted_frames = 0;
        self.last_inexact_frame = None;
        self.interleave_buffer.clear();
        Ok(())
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), StateError> {
        self.last_user_volume = volume;
        if self.pause_at.is_none() {
            self.shared.target_gain.store(volume, Ordering::Relaxed);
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
        if self.shared.errored.load(Ordering::Relaxed) {
            return Err(SubmissionError::DeviceError);
        }
        if self.has_pending_command() {
            return Ok(0);
        }

        self.report_underruns();

        let channel_count = input.channel_count().max(1);
        let capacity_frames = self.interleave_buffer.capacity() / channel_count;
        let writable_frames = self.producer.slots() / channel_count;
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
        if self.verify_conversion {
            let valid_bits = self.config.valid_bits;
            let mut exact = true;
            for i in 0..read {
                for ch in 0..channel_count {
                    let value = staging[ch][i] * rg;
                    let sample = T::sample_from(value);
                    exact &= converts_exactly(value, sample, valid_bits);
                    self.interleave_buffer.push(sample);
                }
            }
            self.submitted_frames += read as u64;
            if !exact {
                self.last_inexact_frame = Some(self.submitted_frames);
            }
        } else {
            for i in 0..read {
                for ch in 0..channel_count {
                    self.interleave_buffer
                        .push(T::sample_from(staging[ch][i] * rg));
                }
            }
        }

        // The render thread only frees space, so this cannot become full after the check above.
        let chunk = self
            .producer
            .write_chunk_uninit(self.interleave_buffer.len())
            .expect("checked ring capacity before consuming input");
        chunk.fill_from_iter(self.interleave_buffer.iter().copied());

        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc::{self, RecvTimeoutError},
        },
        time::{Duration, Instant},
    };

    use intx::I24;

    use crate::{
        devices::{
            errors::{ExclusiveAccessError, StateError},
            traits::OutputStream,
        },
        media::pipeline::ChannelBuffers,
    };

    use super::{
        AcquireError, Command, ExclusiveStream, StreamConfig, converts_exactly, play_blocking,
        poll_until_settled,
    };

    fn exact<T: super::ExclusiveSample>(value: f64, valid_bits: Option<u32>) -> bool {
        converts_exactly(value, T::sample_from(value), valid_bits)
    }

    #[test]
    fn exact_conversion_detects_lost_bits() {
        let s16 = f64::from(-12_345i16) / 32_768.0;
        let s24 = f64::from(1_234_567i32) / 8_388_608.0;
        let s32 = f64::from(1_234_567_891i32) / 2_147_483_648.0;
        assert!(exact::<i16>(s16, None));
        assert!(exact::<I24>(s16, None));
        assert!(exact::<i32>(s24, None));
        assert!(!exact::<i16>(s24, None));
        assert!(exact::<f32>(s24, None));
        // values produced by resampling or gain
        assert!(!exact::<i32>(0.1, None));
        assert!(!exact::<i16>(1.0, None));

        // a 32-bit container with 24 significant bits holds 24-bit audio, but not 32-bit audio
        assert!(exact::<i32>(s32, None));
        assert!(exact::<i32>(s24, Some(24)));
        assert!(!exact::<i32>(s32, Some(24)));
    }

    fn test_config(timeout: Duration, report_acquire_error: fn(&AcquireError)) -> StreamConfig {
        StreamConfig {
            backend: "Test",
            thread_name: "test-exclusive-render",
            rate: 48_000,
            channels: 2,
            valid_bits: None,
            command_timeout: timeout,
            report_acquire_error,
        }
    }

    fn noop_report(_: &AcquireError) {}

    /// Gates Play/Reset replies and logs commands to `seen`.
    struct Gated {
        stream: ExclusiveStream<i16>,
        play: mpsc::Sender<Result<(), AcquireError>>,
        reset: mpsc::Sender<()>,
        seen: mpsc::Receiver<&'static str>,
    }

    fn gated(timeout: Duration, report_acquire_error: fn(&AcquireError)) -> Gated {
        let (play, play_rx) = mpsc::channel();
        let (reset, reset_rx) = mpsc::channel();
        let (seen_tx, seen) = mpsc::channel();
        let stream = ExclusiveStream::open(
            test_config(timeout, report_acquire_error),
            move |_consumer, _shared, commands| {
                for command in commands {
                    match command {
                        Command::Play(reply) => {
                            let _ = seen_tx.send("play");
                            let _ = reply.send(play_rx.recv().unwrap_or(Ok(())));
                        }
                        Command::Pause => {
                            let _ = seen_tx.send("pause");
                        }
                        Command::Reset(reply) => {
                            let _ = seen_tx.send("reset");
                            let _ = reset_rx.recv();
                            let _ = reply.send(());
                        }
                    }
                }
            },
        )
        .unwrap();
        Gated {
            stream,
            play,
            reset,
            seen,
        }
    }

    #[test]
    fn play_and_reset_hold_input_without_blocking() {
        let Gated {
            mut stream,
            play,
            reset,
            seen,
        } = gated(Duration::from_secs(2), noop_report);
        let (mut producers, mut consumers) = ChannelBuffers::<f64>::new(2, 512).split();
        producers
            .write_vecs(&[vec![0.0; 64], vec![0.0; 64]])
            .unwrap();

        let started = Instant::now();
        stream.play().unwrap();
        stream.reset().unwrap();
        // duplicate play while acquiring is coalesced
        stream.play().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "play() and reset() blocked"
        );
        assert!(!stream.needs_input());
        assert!(stream.next_poll_delay().is_some());
        assert_eq!(stream.consume_from(&mut consumers).unwrap(), 0);
        assert_eq!(consumers.potentially_available(), 64);

        play.send(Ok(())).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        stream.poll().unwrap();
        assert_eq!(stream.consume_from(&mut consumers).unwrap(), 0);

        reset.send(()).unwrap();
        poll_until_settled(&mut stream).unwrap();
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), ["play", "reset"]);
        assert!(stream.needs_input());
        assert_eq!(stream.consume_from(&mut consumers).unwrap(), 64);
        stream.close_stream().unwrap();
    }

    #[test]
    fn play_reports_async_acquire_error_on_poll() {
        static REPORTED: AtomicUsize = AtomicUsize::new(0);
        fn count_report(_: &AcquireError) {
            REPORTED.fetch_add(1, Ordering::Relaxed);
        }
        let before = REPORTED.load(Ordering::Relaxed);
        let Gated {
            mut stream, play, ..
        } = gated(Duration::from_secs(2), count_report);

        stream.play().unwrap();
        stream.poll().unwrap();

        play.send(Err(AcquireError::Busy)).unwrap();
        let err = poll_until_settled(&mut stream).unwrap_err();
        assert!(matches!(
            err,
            StateError::ExclusiveUnavailable(ExclusiveAccessError::DeviceInUse)
        ));
        assert_eq!(REPORTED.load(Ordering::Relaxed), before + 1);
        stream.close_stream().unwrap();
    }

    #[test]
    fn pause_cancels_in_flight_play_without_reporting_error() {
        static REPORTED: AtomicUsize = AtomicUsize::new(0);
        fn count_report(_: &AcquireError) {
            REPORTED.fetch_add(1, Ordering::Relaxed);
        }
        let before = REPORTED.load(Ordering::Relaxed);
        let Gated {
            mut stream,
            play,
            seen,
            ..
        } = gated(Duration::from_secs(2), count_report);

        stream.play().unwrap();
        stream.pause().unwrap();
        assert!(stream.next_poll_delay().is_none());

        play.send(Err(AcquireError::Busy)).unwrap();
        let timeout = Duration::from_secs(1);
        assert_eq!(seen.recv_timeout(timeout), Ok("play"));
        assert_eq!(seen.recv_timeout(timeout), Ok("pause"));
        stream.poll().unwrap();
        assert_eq!(REPORTED.load(Ordering::Relaxed), before);
        stream.close_stream().unwrap();
    }

    #[test]
    fn timeout_and_close_do_not_block_on_stuck_render_thread() {
        let Gated {
            mut stream,
            play,
            seen,
            ..
        } = gated(Duration::from_millis(40), noop_report);

        stream.play().unwrap();
        let err = poll_until_settled(&mut stream).unwrap_err();
        assert!(matches!(err, StateError::Unknown(_)));

        let close_started = Instant::now();
        stream.close_stream().unwrap();
        assert!(
            close_started.elapsed() < Duration::from_millis(300),
            "close_stream() blocked on stuck render thread"
        );

        play.send(Ok(())).unwrap();
        let timeout = Duration::from_secs(1);
        assert_eq!(seen.recv_timeout(timeout), Ok("play"));
        assert_eq!(
            seen.recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected),
            "detached thread did not exit"
        );
    }

    #[test]
    fn close_joins_idle_render_thread_synchronously() {
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_thread = cleaned_up.clone();

        let mut stream = ExclusiveStream::<i16>::open(
            test_config(Duration::from_secs(2), noop_report),
            move |_consumer, _shared, commands| {
                while let Ok(command) = commands.recv() {
                    if let Command::Play(reply) = command {
                        let _ = reply.send(Ok(()));
                    }
                }
                // longer than DETACH_WAIT
                std::thread::sleep(Duration::from_millis(120));
                cleaned_up_thread.store(true, Ordering::Relaxed);
            },
        )
        .unwrap();

        play_blocking(&mut stream).unwrap();
        stream.close_stream().unwrap();
        assert!(
            cleaned_up.load(Ordering::Relaxed),
            "idle close returned before render thread finished"
        );
    }
}
