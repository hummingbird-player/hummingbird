pub(crate) mod audio_engine;
mod decoder;
mod device_controller;
mod media_controller;
mod queue_manager;
mod submission_timing;
#[cfg(test)]
mod worker_tests;

use std::{
    path::{Component, Path, PathBuf, Prefix},
    sync::{Arc, RwLock},
    thread::park_timeout,
};

use cntp_i18n::tr;
use itertools::Itertools as _;
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    watch,
};
use tracing::{debug, error, info, warn};

use crate::{
    media::errors::{OpenFailureReason, PlaybackStartError},
    playback::{
        commands, dsp::spectrum::spectrum_tap, events::RepeatState,
        session_storage::PlaybackSessionData,
    },
    settings::{
        equalizer::EqualizerSettings,
        playback::PlaybackSettings,
        replaygain::{ReplayGainAutoHint, calculate_gain},
    },
    toasts::{Toast, emit_toast},
};

use super::{
    events::{PlaybackCommand, PlaybackEvent},
    interface::PlaybackInterface,
    queue::QueueItemData,
};

use audio_engine::{AudioEngine, EngineCycleResult, EngineState};
use queue_manager::{
    DequeueManyResult, DequeueResult, InsertResult, JumpResult, MoveResult, QueueManager,
    QueueNavigationResult, ReplaceResult, Reshuffled, ShuffleResult, UndoResult,
};

// throttle position broadcasts to prevent excees CPU utilization, especially while the application isn't
// focused
const ACTIVE_POSITION_BROADCAST_INTERVAL_MS: u64 = 33;
const BACKGROUND_POSITION_BROADCAST_INTERVAL_MS: u64 = 250;

/// Consecutive no-progress cycles while playing before the current track is skipped.
const MAX_NO_PROGRESS_CYCLES: u32 = 50;

/// How many files in a row from one folder can fail to open before playback stops, so an
/// unreachable share doesn't skip through a whole album.
const MAX_CONSECUTIVE_OPEN_FAILURES: u32 = 3;

/// Sleep after a no-progress cycle, growing exponentially from 2 ms to 50 ms so a persistent error
/// doesn't pin a core.
fn no_progress_backoff(cycles: u32) -> std::time::Duration {
    let shift = cycles.saturating_sub(1).min(5);
    let ms = (2_u64 << shift).min(50);
    std::time::Duration::from_millis(ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Stopped,
    Playing,
    Paused,
}

impl From<EngineState> for PlaybackState {
    fn from(state: EngineState) -> Self {
        match state {
            EngineState::Idle => PlaybackState::Stopped,
            EngineState::Playing => PlaybackState::Playing,
            EngineState::Paused => PlaybackState::Paused,
        }
    }
}

/// The playback thread orchestrates audio playback by coordinating
/// between the audio engine and queue manager.
pub struct PlaybackThread {
    pending_tracks: std::collections::VecDeque<PendingTrack>,
    /// The playback settings. Received on thread startup.
    playback_settings: PlaybackSettings,
    commands_rx: UnboundedReceiver<PlaybackCommand>,
    events_tx: UnboundedSender<PlaybackEvent>,
    /// The last timestamp of the current track in milliseconds. This is used to determine if the
    /// position has changed since the last update.
    last_timestamp: u64,
    /// The last timestamp emitted to the UI and metadata broadcast services.
    last_broadcast_timestamp: u64,
    /// Whether position updates should be emitted at full frequency.
    position_broadcast_active: bool,
    engine: AudioEngine,
    queue: QueueManager,
    /// The volume to apply on startup (restored from persisted settings).
    initial_volume: f64,
    /// Current auto-mode hint for ReplayGain.
    rg_auto_hint: ReplayGainAutoHint,
    /// Cached track gain from last metadata update.
    last_track_gain: Option<f64>,
    /// Cached album gain from last metadata update.
    last_album_gain: Option<f64>,
    stop_after_current: bool,
    /// Consecutive no-progress cycles while playing; drives the backoff and skip.
    no_progress_cycles: u32,
    /// Files that failed to open in a row; cleared when a file opens.
    open_failures: Option<OpenFailures>,
}

struct OpenFailures {
    /// The deepest folder shared by the last `in_folder` failures.
    folder: PathBuf,
    /// Consecutive failures within `folder`.
    in_folder: u32,
    /// All failures in a row, in any folder. Stops playback once every queue item has failed.
    total: usize,
}

struct PendingTrack {
    serial: u64,
    path: std::path::PathBuf,
    queue_position: Option<usize>,
    duration_ms: u64,
    metadata: Option<media_controller::CompleteMetadata>,
}

impl PlaybackThread {
    /// Creates a new playback interface and starts the playback thread.
    pub fn start(
        queue: Arc<RwLock<Vec<QueueItemData>>>,
        playback_settings: PlaybackSettings,
        last_volume: f64,
        session: PlaybackSessionData,
        storage_tx: watch::Sender<PlaybackSessionData>,
    ) -> PlaybackInterface {
        let (commands_tx, commands_rx) = commands::channel();
        let (events_tx, events_rx) = unbounded_channel();
        let engine_events_tx = events_tx.clone();
        let (tap, tap_consumer) = spectrum_tap();
        let wakeup = commands_tx.clone();

        std::thread::Builder::new()
            .name("playback".to_string())
            .spawn(move || {
                wakeup.bind_current_thread();
                drop(wakeup);
                let queue_manager =
                    QueueManager::new(queue, playback_settings.clone(), session, storage_tx);

                let mut thread = PlaybackThread {
                    pending_tracks: std::collections::VecDeque::new(),
                    playback_settings,
                    commands_rx,
                    events_tx,
                    last_timestamp: u64::MAX,
                    last_broadcast_timestamp: u64::MAX,
                    position_broadcast_active: true,
                    engine: AudioEngine::new(engine_events_tx, tap),
                    queue: queue_manager,
                    initial_volume: last_volume,
                    rg_auto_hint: ReplayGainAutoHint::PreferTrack,
                    last_track_gain: None,
                    last_album_gain: None,
                    stop_after_current: false,
                    open_failures: None,
                    no_progress_cycles: 0,
                };

                thread.run();
            })
            .expect("unable to spawn thread");

        PlaybackInterface::new(commands_tx, events_rx, tap_consumer)
    }

    /// Initialize engine and run the main loop.
    pub fn run(&mut self) {
        self.engine.update_settings(&self.playback_settings);

        // Initialize the audio engine (media provider, device provider, initial stream)
        if let Err(e) = self.engine.initialize() {
            error!("Failed to initialize audio engine: {:?}", e);
        }

        self.engine.set_equalizer(&self.playback_settings.equalizer);

        self.set_volume(self.initial_volume);
        self.send_event(PlaybackEvent::RepeatChanged(self.queue.repeat_state()));
        self.send_event(PlaybackEvent::ShuffleToggled(
            self.queue.is_shuffle_enabled(),
            self.queue.current_position().unwrap_or(0),
        ));

        while !self.commands_rx.is_closed() {
            self.main_loop();
            if self.commands_rx.is_closed() {
                break;
            }
            if self.engine.state() != EngineState::Playing {
                if let Some(delay) = self.engine.next_poll_delay() {
                    park_timeout(delay);
                } else {
                    std::thread::park();
                }
            }
        }
        self.engine.stop();
        self.engine.shutdown();
    }

    /// Start command intake and audio playback loop.
    pub fn main_loop(&mut self) {
        self.command_intake();

        // Finish any deferred device work (e.g. an async pause fade) without blocking intake.
        self.engine.poll();
        if self.engine.take_seek_completed() {
            self.update_ts(true);
        }
        if let Some(result) = self.engine.take_opened() {
            match result {
                Ok(duration_ms) => {
                    self.open_failures = None;
                    if let Some(track) = self.pending_tracks.back_mut() {
                        track.duration_ms = duration_ms.unwrap_or(0);
                    }
                    self.process_metadata_update();
                    self.update_ts(true);
                }
                Err(e) => {
                    error!("Unable to open media: {e}");
                    let path = self.pending_tracks.back().map(|track| track.path.clone());
                    let stop_after_current = self.stop_after_current;
                    self.publish_stopped();
                    if let Some(path) = path {
                        self.open_failed(path, &e, stop_after_current);
                    }
                }
            }
        }

        if self.engine.state() == EngineState::Playing {
            if self.play_audio() {
                self.no_progress_cycles = 0;
            } else {
                self.no_progress_cycles = self.no_progress_cycles.saturating_add(1);
                if self.no_progress_cycles >= MAX_NO_PROGRESS_CYCLES {
                    warn!(
                        "engine made no progress for {} cycles; skipping track",
                        self.no_progress_cycles
                    );
                    self.no_progress_cycles = 0;
                    self.next(false, false);
                } else {
                    // we didn't block waiting for the device so we have to sleep here
                    park_timeout(no_progress_backoff(self.no_progress_cycles));
                }
            }
        } else {
            self.no_progress_cycles = 0;
        }

        self.update_ts(false);
        self.broadcast_events();
        while let Some(serial) = self.engine.take_started() {
            let Some(index) = self
                .pending_tracks
                .iter()
                .position(|track| track.serial == serial)
            else {
                continue;
            };
            let track = self.pending_tracks.remove(index).unwrap();
            if let Some(position) = track.queue_position {
                self.send_event(PlaybackEvent::QueuePositionChanged(position));
            }
            self.send_event(PlaybackEvent::SongChanged(track.path));
            self.send_event(PlaybackEvent::DurationChanged(track.duration_ms));
            if let Some(metadata) = track.metadata {
                self.send_event(PlaybackEvent::MetadataUpdate(metadata.metadata));
                self.send_event(PlaybackEvent::AlbumArtUpdate(metadata.album_art));
            }
            self.update_ts(true);
        }
    }

    /// Shows an error for a file that failed to open and skips to the next track. Stops instead
    /// once too many files from one folder have failed in a row.
    fn open_failed(&mut self, path: PathBuf, error: &PlaybackStartError, stop_after_current: bool) {
        let reason = open_failure_text(error);
        emit_toast(Toast::error(tr!(
            "PLAYBACK_FILE_OPEN_FAILED",
            "File {{file}} failed to open: {{reason}}",
            file = crate::util::display_path(&path).as_str(),
            reason = reason.as_str(),
            #description = "{{file}} is the file's full path. {{reason}} is one of the \
                OPEN_FAILURE_* strings, or an untranslated error from the operating system."
        )));

        let failures = next_open_failures(self.open_failures.take(), &path);
        if failures.in_folder >= MAX_CONSECUTIVE_OPEN_FAILURES {
            warn!(
                folder = %failures.folder.display(),
                "too many consecutive open failures, stopping playback"
            );
            emit_toast(
                Toast::error(tr!(
                    "PLAYBACK_STOPPED_OPEN_FAILURES",
                    "Playback stopped because too many files from {{folder}} failed to open in a \
                    row.",
                    folder = crate::util::display_path(&failures.folder).as_str(),
                    #description = "{{folder}} is a folder path, often a network share."
                ))
                .persistent(),
            );
            return;
        }
        if stop_after_current || failures.total >= self.queue.len() {
            return;
        }

        self.open_failures = Some(failures);
        // treated as user-initiated, so the failed item isn't removed or repeated
        self.next(true, false);
    }

    /// Check for updated metadata and album art, and broadcast it to the UI.
    pub fn broadcast_events(&mut self) {
        self.process_metadata_update();
    }

    /// Read incoming commands from the command channel, and process them.
    pub fn command_intake(&mut self) {
        while let Ok(command) = self.commands_rx.try_recv() {
            match command {
                PlaybackCommand::Play => self.play(),
                PlaybackCommand::Pause => self.pause(),
                PlaybackCommand::TogglePlayPause => self.toggle_play_pause(),
                PlaybackCommand::Open(path) => {
                    self.set_stop_after_current(false);
                    if let Err(err) = self.open(&path) {
                        error!(path = %path.display(), ?err, "Failed to open media: {err}");
                    }
                }
                PlaybackCommand::Queue(v) => self.queue_item(&v),
                PlaybackCommand::QueueList(v) => self.queue_list(v),
                PlaybackCommand::InsertAt { item, position } => self.insert_at(&item, position),
                PlaybackCommand::InsertListAt { items, position } => {
                    self.insert_list_at(items, position)
                }
                PlaybackCommand::Next => self.next(true, false),
                PlaybackCommand::Previous => self.previous(),
                PlaybackCommand::ClearQueue => self.clear_queue(),
                PlaybackCommand::Jump(v) => self.jump(v),
                PlaybackCommand::JumpUnshuffled(v) => self.jump_unshuffled(v),
                PlaybackCommand::Seek(v) => self.seek(v),
                PlaybackCommand::SetVolume(v) => self.set_volume(v),
                PlaybackCommand::ReplaceQueue(v) => self.replace_queue(v),
                PlaybackCommand::Stop => self.stop(),
                PlaybackCommand::ToggleShuffle => self.toggle_shuffle(),
                PlaybackCommand::SetRepeat(v) => self.set_repeat(v),
                PlaybackCommand::RemoveItem(idx) => self.remove(idx),
                PlaybackCommand::RemoveItems(indices) => self.remove_many(&indices),
                PlaybackCommand::MoveItem { from, to } => self.move_item(from, to),
                PlaybackCommand::MoveItems { indices, to } => self.move_items(indices, to),
                PlaybackCommand::Undo => self.undo(),
                PlaybackCommand::SettingsChanged(settings) => self.settings_changed(settings),
                PlaybackCommand::SetEqualizer(settings) => self.set_equalizer(settings),
                PlaybackCommand::SetPositionBroadcastActive(active) => {
                    self.set_position_broadcast_active(active)
                }
                PlaybackCommand::ReplaceQueueWithIndex(v, idx) => {
                    self.replace_queue_with_index(v, idx)
                }
                PlaybackCommand::QueueListAndPlay(v) => self.queue_list_and_play(v),
                PlaybackCommand::StopAfterCurrent => self.toggle_stop_after_current(),
                PlaybackCommand::ListOutputDevices => {
                    let list = self.engine.list_output_devices();
                    self.send_event(PlaybackEvent::OutputDevicesListed(list));
                }
            }
        }
    }

    /// Get the current playback state.
    fn state(&self) -> PlaybackState {
        self.engine.state().into()
    }

    /// Pause playback.
    pub fn pause(&mut self) {
        if self.state() == PlaybackState::Paused {
            return;
        }

        if self.state() == PlaybackState::Playing {
            if let Err(e) = self.engine.pause() {
                warn!("Failed to pause: {:?}", e);
            }

            self.send_event(PlaybackEvent::StateChanged(PlaybackState::Paused));
        }
    }

    /// Resume playback. If the last track was the end of the queue, the queue will be restarted.
    pub fn play(&mut self) {
        let current_state = self.state();

        if current_state == PlaybackState::Playing {
            return;
        }

        if current_state == PlaybackState::Paused {
            if let Err(e) = self.engine.play() {
                error!("Failed to resume playback: {:?}", e);
                return;
            }

            if self.state() != current_state {
                self.send_event(PlaybackEvent::StateChanged(self.state()));
            }
            return;
        }

        // If stopped and queue is not empty, start playing from the beginning
        if current_state == PlaybackState::Stopped
            && let Some((first, index)) = self.queue.first_with_index()
        {
            let path = first.get_path().clone();

            if let Err(err) = self.open(&path) {
                error!(path = %path.display(), ?err, "Unable to open file: {err}");
            }
            self.queue.set_position(index);
            self.send_event(PlaybackEvent::QueuePositionChanged(index));
        }
    }

    /// Open a media file and prepare it for playback.
    fn open(&mut self, path: &Path) -> Result<(), PlaybackStartError> {
        self.open_with_resampler(path, false)
    }

    fn open_with_resampler(
        &mut self,
        path: &Path,
        preserve_resampler: bool,
    ) -> Result<(), PlaybackStartError> {
        info!("Opening track '{}'", path.display());

        self.last_track_gain = None;
        self.last_album_gain = None;

        let serial = self.engine.open(path, preserve_resampler)?;
        if !preserve_resampler {
            self.pending_tracks.clear();
        }

        // Enable loop-point-aware decoding if repeat-one is active
        self.engine
            .set_looping(self.queue.repeat_state() == RepeatState::RepeatingOne);

        self.pending_tracks.push_back(PendingTrack {
            serial,
            path: path.to_owned(),
            queue_position: if preserve_resampler {
                self.queue.current_position()
            } else {
                None
            },
            duration_ms: 0,
            metadata: None,
        });

        self.process_metadata_update();

        self.update_ts(true);

        self.send_event(PlaybackEvent::StateChanged(self.state()));

        Ok(())
    }

    fn process_metadata_update(&mut self) {
        if let Some(mut metadata) = self.engine.check_metadata_update() {
            self.last_track_gain = metadata.metadata.replaygain_track_gain;
            self.last_album_gain = metadata.metadata.replaygain_album_gain;

            self.reapply_replaygain();

            if let Some(track) = self.pending_tracks.back_mut() {
                if metadata.metadata.name.is_none() {
                    metadata.metadata.name = track
                        .path
                        .file_stem()
                        .map(|name| name.to_string_lossy().into_owned());
                }

                track.metadata = Some(metadata);
            } else {
                self.send_event(PlaybackEvent::MetadataUpdate(metadata.metadata));
                self.send_event(PlaybackEvent::AlbumArtUpdate(metadata.album_art));
            }
        }
    }

    fn reapply_replaygain(&mut self) {
        let gain = calculate_gain(
            &self.playback_settings.replaygain,
            self.rg_auto_hint,
            self.last_track_gain,
            self.last_album_gain,
        );
        if let Err(e) = self.engine.set_replaygain(gain) {
            warn!("Failed to set ReplayGain: {:?}", e);
        }
    }

    fn recompute_rg_auto_hint(&mut self) -> bool {
        let next_hint = if !self.queue.is_shuffle_enabled() && self.queue.all_items_same_album() {
            ReplayGainAutoHint::PreferAlbum
        } else {
            ReplayGainAutoHint::PreferTrack
        };

        let changed = self.rg_auto_hint != next_hint;
        self.rg_auto_hint = next_hint;
        changed
    }

    fn refresh_rg_auto_hint(&mut self) {
        if self.recompute_rg_auto_hint()
            && self.playback_settings.replaygain.mode
                == crate::settings::replaygain::ReplayGainMode::Auto
        {
            self.reapply_replaygain();
        }
    }

    /// Skip to the next track in the queue.
    fn next(&mut self, user_initiated: bool, preserve_resampler: bool) {
        if user_initiated {
            self.set_stop_after_current(false);
        }

        if self.playback_settings.consume
            && !user_initiated
            && let Some(current_idx) = self.queue.current_position()
        {
            self.remove_with_resampler(current_idx, preserve_resampler);
            return;
        }

        match self.queue.next(user_initiated) {
            QueueNavigationResult::Changed {
                index,
                path,
                reshuffled,
            } => {
                info!("Opening next file in queue at index {}", index);

                if reshuffled == Reshuffled::Reshuffled {
                    self.send_event(PlaybackEvent::QueueUpdated);
                }

                if let Err(err) = self.open_with_resampler(&path, preserve_resampler) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }

                if !preserve_resampler {
                    self.send_event(PlaybackEvent::QueuePositionChanged(index));
                }
            }
            QueueNavigationResult::Unchanged { path } => {
                info!("Repeating current track");
                if let Err(err) = self.open_with_resampler(&path, preserve_resampler) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }
            }
            QueueNavigationResult::EndOfQueue => {
                info!("Playback queue ended, stopping playback");
                if preserve_resampler {
                    self.engine.finish_playback();
                } else {
                    self.stop();
                }
            }
        }
    }

    /// Skip to the previous track in the queue.
    fn previous(&mut self) {
        self.set_stop_after_current(false);

        // If we're past 5 seconds, seek to start instead of going to previous track
        if self.state() == PlaybackState::Playing
            && self.playback_settings.prev_track_jump_first
            && self.last_timestamp > 5_000
        {
            self.seek(0_f64);
            return;
        }

        // Handle stopped state - start playing from the last track
        if self.state() == PlaybackState::Stopped {
            if let Some((last, _)) = self.queue.last_with_index() {
                let path = last.get_path().clone();

                if let Err(err) = self.open(&path) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }
                let last_index = self.queue.len().saturating_sub(1);
                self.queue.set_position(last_index);
                self.send_event(PlaybackEvent::QueuePositionChanged(last_index));
            }
            return;
        }

        match self.queue.previous() {
            QueueNavigationResult::Changed {
                index,
                path,
                reshuffled: _,
            } => {
                info!("Opening previous file in queue at index {}", index);

                if let Err(err) = self.open(&path) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }

                self.send_event(PlaybackEvent::QueuePositionChanged(index));
            }
            QueueNavigationResult::Unchanged { path } => {
                info!("At beginning of queue, replaying current track");
                if let Err(err) = self.open(&path) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }
            }
            QueueNavigationResult::EndOfQueue => {
                // At the beginning of the queue, do nothing
            }
        }
    }

    /// Add a new [`QueueItemData`] to the queue. If nothing is playing, start playing it.
    fn queue_item(&mut self, item: &QueueItemData) {
        info!("Adding file to queue: {}", item);

        let index = self.queue.queue_item(item.clone());
        self.refresh_rg_auto_hint();

        if self.state() == PlaybackState::Stopped {
            if !QueueManager::item_is_playable(item) {
                self.send_event(PlaybackEvent::QueueUpdated);
                return;
            }

            let path = item.get_path();

            if let Err(err) = self.open(path) {
                error!(path = %path.display(), ?err, "Unable to open file: {err}");
            }
            self.queue.set_position(index);
            self.send_event(PlaybackEvent::QueuePositionChanged(index));
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Add a list of [`QueueItemData`] to the queue. If nothing is playing, start playing the
    /// first track.
    /// Appends `items` to the end of the queue and jumps to the first of them.
    fn queue_list_and_play(&mut self, items: Vec<QueueItemData>) {
        if items.is_empty() {
            return;
        }

        let was_stopped = self.state() == PlaybackState::Stopped;
        let start = self.queue.len();
        self.queue_list(items);

        // `queue_list` already starts playback when stopped.
        if !was_stopped {
            self.jump(start);
        }
    }

    fn queue_list(&mut self, items: Vec<QueueItemData>) {
        if items.is_empty() {
            return;
        }

        info!("Adding {} files to queue", items.len());

        let first = items
            .iter()
            .enumerate()
            .find(|(_, item)| QueueManager::item_is_playable(item))
            .map(|(idx, item)| (idx, item.clone()));
        let first_index = self.queue.queue_items(items);
        self.refresh_rg_auto_hint();

        // If stopped, start playing the first item
        if self.state() == PlaybackState::Stopped
            && let Some((relative_idx, first)) = first
        {
            let path = first.get_path();

            if let Err(err) = self.open(path) {
                error!(path = %path.display(), ?err, "Unable to open file: {err}");
            }
            let position = first_index + relative_idx;
            self.queue.set_position(position);
            self.send_event(PlaybackEvent::QueuePositionChanged(position));
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Move an item from one position to another in the queue.
    fn move_item(&mut self, from: usize, to: usize) {
        match self.queue.move_item(from, to, true) {
            MoveResult::Moved => {
                self.send_event(PlaybackEvent::QueueUpdated);
            }
            MoveResult::MovedCurrent { new_position } => {
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));
                self.send_event(PlaybackEvent::QueueUpdated);
            }
            MoveResult::Unchanged => {}
        }
    }

    fn move_items(&mut self, indices: Vec<usize>, to: usize) {
        use crate::playback::thread::queue_manager::MoveItemsResult;
        match self.queue.move_items(indices, to) {
            MoveItemsResult::Moved => {
                self.send_event(PlaybackEvent::QueueUpdated);
            }
            MoveItemsResult::MovedCurrent { new_position } => {
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));
                self.send_event(PlaybackEvent::QueueUpdated);
            }
            MoveItemsResult::Unchanged => {}
        }
    }

    /// Undo the most recent queue mutation.
    fn undo(&mut self) {
        let previous_state = self.state();
        let previous_shuffle = self.queue.is_shuffle_enabled();
        let previous_position = self.queue.current_position();

        match self.queue.undo_last_action() {
            UndoResult::Ok {
                current_idx,
                current_path,
                shuffle,
            } => {
                self.refresh_rg_auto_hint();

                if previous_state != PlaybackState::Stopped {
                    let should_reopen = self.engine.current_path() != Some(current_path.as_path());

                    if should_reopen {
                        if let Err(err) = self.open(&current_path) {
                            error!(path = %current_path.display(), ?err, "Unable to open file: {err}");
                        }

                        if previous_state == PlaybackState::Paused {
                            self.pause();
                        }
                    }
                }

                if previous_shuffle != shuffle {
                    self.send_event(PlaybackEvent::ShuffleToggled(shuffle, current_idx));
                }

                self.send_event(PlaybackEvent::QueueUpdated);

                if previous_position != Some(current_idx) {
                    self.send_event(PlaybackEvent::QueuePositionChanged(current_idx));
                }
            }
            UndoResult::OkNoCurrent { shuffle } => {
                self.refresh_rg_auto_hint();

                if previous_state != PlaybackState::Stopped {
                    self.stop();
                }

                if previous_shuffle != shuffle {
                    self.send_event(PlaybackEvent::ShuffleToggled(shuffle, 0));
                }

                self.send_event(PlaybackEvent::QueueUpdated);

                if previous_position.is_some() {
                    self.send_event(PlaybackEvent::QueuePositionChanged(0));
                }
            }
            UndoResult::None => {}
        }
    }

    /// Remove an item from the queue.
    fn remove(&mut self, idx: usize) {
        self.remove_with_resampler(idx, false);
    }

    fn remove_with_resampler(&mut self, idx: usize, preserve_resampler: bool) {
        match self.queue.dequeue(idx) {
            DequeueResult::Removed { new_position } => {
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueueUpdated);
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));
            }
            DequeueResult::RemovedCurrent { new_path } => {
                self.set_stop_after_current(false);
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueueUpdated);

                // Play the next track if there is one
                if let Some(path) = new_path {
                    if let Err(err) = self.open_with_resampler(&path, preserve_resampler) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    if !preserve_resampler && let Some(pos) = self.queue.current_position() {
                        self.send_event(PlaybackEvent::QueuePositionChanged(pos));
                    }
                } else {
                    if preserve_resampler {
                        self.engine.finish_playback();
                    } else {
                        self.stop();
                    }
                }
            }
            DequeueResult::Unchanged => {}
        }
    }

    fn remove_many(&mut self, indices: &[usize]) {
        match self.queue.dequeue_many(indices.to_vec()) {
            DequeueManyResult::Removed { new_position } => {
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueueUpdated);
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));
            }
            DequeueManyResult::RemovedCurrent { new_path } => {
                self.set_stop_after_current(false);
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueueUpdated);

                if let Some(path) = new_path {
                    if let Err(err) = self.open(&path) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    if let Some(pos) = self.queue.current_position() {
                        self.send_event(PlaybackEvent::QueuePositionChanged(pos));
                    }
                } else {
                    self.stop();
                }
            }
            DequeueManyResult::Unchanged => {}
        }
    }

    /// Insert a [`QueueItemData`] at the specified position in the queue.
    /// If nothing is playing, start playing it.
    fn insert_at(&mut self, item: &QueueItemData, position: usize) {
        info!("Inserting file to queue at position {}: {}", position, item);

        match self.queue.insert_item(position, item.clone()) {
            InsertResult::Inserted { first_index } => {
                self.refresh_rg_auto_hint();
                // If stopped, start playing the inserted item
                if self.state() == PlaybackState::Stopped {
                    if !QueueManager::item_is_playable(item) {
                        self.send_event(PlaybackEvent::QueueUpdated);
                        return;
                    }

                    let path = item.get_path();

                    if let Err(err) = self.open(path) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    self.queue.set_position(first_index);
                    self.send_event(PlaybackEvent::QueuePositionChanged(first_index));
                }
            }
            InsertResult::InsertedMovedCurrent {
                first_index,
                new_position,
            } => {
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));

                // If stopped, start playing the inserted item
                if self.state() == PlaybackState::Stopped {
                    if !QueueManager::item_is_playable(item) {
                        self.send_event(PlaybackEvent::QueueUpdated);
                        return;
                    }

                    let path = item.get_path();

                    if let Err(err) = self.open(path) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    self.queue.set_position(first_index);
                    self.send_event(PlaybackEvent::QueuePositionChanged(first_index));
                }
            }
            InsertResult::Unchanged => {}
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Insert a list of [`QueueItemData`] at the specified position in the queue.
    /// If nothing is playing, start playing the first track.
    fn insert_list_at(&mut self, items: Vec<QueueItemData>, position: usize) {
        if items.is_empty() {
            return;
        }

        info!(
            "Inserting {} files to queue at position {}",
            items.len(),
            position
        );

        let first = items
            .iter()
            .enumerate()
            .find(|(_, item)| QueueManager::item_is_playable(item))
            .map(|(idx, item)| (idx, item.clone()));

        match self.queue.insert_items(position, items) {
            InsertResult::Inserted { first_index } => {
                self.refresh_rg_auto_hint();
                // If stopped, start playing the first inserted item
                if self.state() == PlaybackState::Stopped
                    && let Some((relative_idx, first)) = first
                {
                    let path = first.get_path();

                    if let Err(err) = self.open(path) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    let position = first_index + relative_idx;
                    self.queue.set_position(position);
                    self.send_event(PlaybackEvent::QueuePositionChanged(position));
                }
            }
            InsertResult::InsertedMovedCurrent {
                first_index,
                new_position,
            } => {
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));

                // If stopped, start playing the first inserted item
                if self.state() == PlaybackState::Stopped
                    && let Some((relative_idx, first)) = first
                {
                    let path = first.get_path();

                    if let Err(err) = self.open(path) {
                        error!(path = %path.display(), ?err, "Unable to open file: {err}");
                    }
                    let position = first_index + relative_idx;
                    self.queue.set_position(position);
                    self.send_event(PlaybackEvent::QueuePositionChanged(position));
                }
            }
            InsertResult::Unchanged => {}
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Emit a [`PositionChanged`] event if the timestamp has changed.
    fn update_ts(&mut self, force: bool) {
        if self.engine.has_pending_start() {
            return;
        }
        if let Some(timestamp) = self.engine.position_ms() {
            self.last_timestamp = timestamp;

            if timestamp == self.last_broadcast_timestamp {
                return;
            }

            if !force {
                let min_interval = if self.position_broadcast_active {
                    ACTIVE_POSITION_BROADCAST_INTERVAL_MS
                } else {
                    BACKGROUND_POSITION_BROADCAST_INTERVAL_MS
                };

                if timestamp > self.last_broadcast_timestamp
                    && self.last_broadcast_timestamp.saturating_add(min_interval) > timestamp
                {
                    return;
                }
            }

            self.send_event(PlaybackEvent::PositionChanged(timestamp));
            self.last_broadcast_timestamp = timestamp;
        }
    }

    /// Seek to the specified timestamp (in seconds).
    fn seek(&mut self, timestamp: f64) {
        if let Err(e) = self.engine.seek(timestamp) {
            warn!("Failed to seek: {:?}", e);
        }
    }

    /// Jump to the specified index in the queue.
    fn jump(&mut self, index: usize) {
        match self.queue.jump(index) {
            JumpResult::Jumped { path } => {
                self.set_stop_after_current(false);
                if let Err(err) = self.open(&path) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }
                self.send_event(PlaybackEvent::QueuePositionChanged(index));
            }
            JumpResult::OutOfBounds => {
                warn!("Jump index {} out of bounds", index);
            }
        }
    }

    /// Jump to the specified index in the queue, disregarding shuffling. This means that the
    /// original queue item at the specified index will be played, rather than the shuffled item.
    fn jump_unshuffled(&mut self, index: usize) {
        match self.queue.jump_unshuffled(index) {
            JumpResult::Jumped { path } => {
                self.set_stop_after_current(false);
                if let Err(err) = self.open(&path) {
                    error!(path = %path.display(), ?err, "Unable to open file: {err}");
                }
                // Get the actual position in the (possibly shuffled) queue
                if let Some(pos) = self.queue.current_position() {
                    self.send_event(PlaybackEvent::QueuePositionChanged(pos));
                }
            }
            JumpResult::OutOfBounds => {
                warn!("Jump unshuffled index {} out of bounds", index);
            }
        }
    }

    /// Replace the current queue with the given paths.
    fn replace_queue(&mut self, paths: Vec<QueueItemData>) {
        debug!("Replacing queue with: '{}'", paths.iter().format(":"));
        self.set_stop_after_current(false);

        match self.queue.replace_queue(paths) {
            ReplaceResult::Replaced { first_item } => {
                self.refresh_rg_auto_hint();
                if first_item.is_some()
                    && let Some((_, first_index)) = self.queue.first_with_index()
                {
                    self.jump(first_index);
                }
            }
            ReplaceResult::Empty => {
                self.refresh_rg_auto_hint();
                self.stop();
            }
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    fn replace_queue_with_index(&mut self, paths: Vec<QueueItemData>, idx: usize) {
        self.set_stop_after_current(false);

        match self.queue.replace_queue(paths) {
            ReplaceResult::Replaced { .. } => {
                self.refresh_rg_auto_hint();
                self.jump_unshuffled(idx);
            }
            ReplaceResult::Empty => {
                self.refresh_rg_auto_hint();
                self.stop();
            }
        }

        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Clear the current queue.
    fn clear_queue(&mut self) {
        self.set_stop_after_current(false);

        let keep_current = self.playback_settings.keep_current_on_queue_clear
            && self.state() != PlaybackState::Stopped;
        self.queue.clear(keep_current);
        self.refresh_rg_auto_hint();

        if !keep_current {
            self.stop();
        }

        self.send_event(PlaybackEvent::QueuePositionChanged(
            self.queue.current_position().unwrap_or(0),
        ));
        self.send_event(PlaybackEvent::QueueUpdated);
    }

    /// Stop the current playback.
    fn stop(&mut self) {
        self.engine.stop();
        self.publish_stopped();
    }

    fn publish_stopped(&mut self) {
        self.pending_tracks.clear();
        self.set_stop_after_current(false);
        self.last_track_gain = None;
        self.last_album_gain = None;

        self.send_event(PlaybackEvent::StateChanged(PlaybackState::Stopped));
    }

    fn consume_current_track(&mut self) {
        if self.playback_settings.consume
            && let Some(current_idx) = self.queue.current_position()
            && let DequeueResult::RemovedCurrent { .. } = self.queue.dequeue(current_idx)
        {
            self.refresh_rg_auto_hint();
            self.send_event(PlaybackEvent::QueueUpdated);
        }
    }

    fn toggle_stop_after_current(&mut self) {
        if self.state() != PlaybackState::Stopped {
            self.set_stop_after_current(!self.stop_after_current);
        }
    }

    fn set_stop_after_current(&mut self, stop_after_current: bool) {
        if self.stop_after_current == stop_after_current {
            return;
        }

        self.stop_after_current = stop_after_current;
        self.send_event(PlaybackEvent::StopAfterCurrentChanged(stop_after_current));
    }

    /// Toggle shuffle mode. This will result in the queue being duplicated and shuffled.
    fn toggle_shuffle(&mut self) {
        match self.queue.toggle_shuffle() {
            ShuffleResult::Shuffled => {
                self.refresh_rg_auto_hint();
                let position = self.queue.current_position().unwrap_or(0);

                self.send_event(PlaybackEvent::ShuffleToggled(true, position));
                self.send_event(PlaybackEvent::QueueUpdated);
            }
            ShuffleResult::Unshuffled { new_position } => {
                self.refresh_rg_auto_hint();
                self.send_event(PlaybackEvent::ShuffleToggled(false, new_position));
                self.send_event(PlaybackEvent::QueueUpdated);

                self.send_event(PlaybackEvent::QueuePositionChanged(new_position));
            }
        }
    }

    /// Sets the volume of the playback stream.
    fn set_volume(&mut self, volume: f64) {
        if let Err(e) = self.engine.set_volume(volume) {
            warn!("Failed to set volume: {:?}", e);
        }

        self.send_event(PlaybackEvent::VolumeChanged(volume));
    }

    /// Sets the repeat mode.
    fn set_repeat(&mut self, state: RepeatState) {
        self.queue.set_repeat(state);
        self.engine.set_looping(state == RepeatState::RepeatingOne);

        self.send_event(PlaybackEvent::RepeatChanged(self.queue.repeat_state()));
    }

    /// Toggles between play/pause.
    fn toggle_play_pause(&mut self) {
        match self.state() {
            PlaybackState::Playing => self.pause(),
            PlaybackState::Paused => self.play(),
            _ => {}
        }
    }

    /// Handles a change in playback settings.
    fn settings_changed(&mut self, settings: PlaybackSettings) {
        self.engine.update_settings(&settings);
        self.queue.update_settings(settings.clone());
        self.playback_settings = settings;
        self.send_event(PlaybackEvent::RepeatChanged(self.queue.repeat_state()));
        self.reapply_replaygain();
    }

    /// Applies new equalizer settings live. Persistence happens separately through save_settings.
    fn set_equalizer(&mut self, settings: EqualizerSettings) {
        self.engine.set_equalizer(&settings);
        self.playback_settings.equalizer = settings;
    }

    fn set_position_broadcast_active(&mut self, active: bool) {
        self.position_broadcast_active = active;
        self.update_ts(true);
    }

    /// Process audio samples through the engine and send them to the device. Backpressure is
    /// healthy even when it makes no progress, so only unexpected idle cycles return false.
    fn play_audio(&mut self) -> bool {
        match self.engine.process_cycle() {
            EngineCycleResult::Pending => {
                park_timeout(self.engine.pending_poll_delay());
                true
            }
            EngineCycleResult::Continue => {
                self.update_ts(false);
                true
            }
            EngineCycleResult::Backpressured => {
                park_timeout(std::time::Duration::from_millis(2));
                true
            }
            EngineCycleResult::SourceEof => {
                self.process_metadata_update();
                if !self.engine.source_has_pending_start() {
                    self.pending_tracks.pop_back();
                }
                if self.stop_after_current {
                    self.engine.finish_playback();
                } else {
                    info!("EOF, moving to next song");
                    self.next(false, true);
                }
                true
            }
            EngineCycleResult::Eof => {
                if self.stop_after_current {
                    self.consume_current_track();
                }
                self.engine.complete();
                self.publish_stopped();
                true
            }
            EngineCycleResult::FatalError(msg) => {
                if self.stop_after_current {
                    error!("Fatal error in audio engine: {}, stopping playback", msg);
                    self.consume_current_track();
                    self.stop();
                } else {
                    error!("Fatal error in audio engine: {}, moving to next song", msg);
                    self.next(false, false);
                }
                true
            }
            EngineCycleResult::NothingToDo => false,
        }
    }

    fn send_event(&mut self, event: PlaybackEvent) {
        let _ = self.events_tx.send(event);
    }
}

/// The translated reason a file failed to open, or the original error text when there's no
/// translated message for it.
fn open_failure_text(error: &PlaybackStartError) -> String {
    let reason = match error {
        PlaybackStartError::OpenFailed { reason, .. } => *reason,
        PlaybackStartError::Undecodable | PlaybackStartError::InvalidState => {
            OpenFailureReason::Damaged
        }
        PlaybackStartError::NothingToPlay => {
            return tr!(
                "OPEN_FAILURE_NO_AUDIO",
                "the file contains no audio",
                #description = "Why a file failed to open, shown after \"failed to open:\". \
                    Lowercase, without a trailing period."
            )
            .to_string();
        }
        PlaybackStartError::MediaError(_) => OpenFailureReason::Other,
    };

    let text = match reason {
        OpenFailureReason::NotFound => tr!(
            "OPEN_FAILURE_NOT_FOUND",
            "the file doesn't exist",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::PermissionDenied => tr!(
            "OPEN_FAILURE_PERMISSION_DENIED",
            "permission denied",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::TimedOut => tr!(
            "OPEN_FAILURE_TIMED_OUT",
            "the connection timed out",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::NetworkUnreachable => tr!(
            "OPEN_FAILURE_NETWORK_UNREACHABLE",
            "the network location can't be reached",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::NetworkDisconnected => tr!(
            "OPEN_FAILURE_NETWORK_DISCONNECTED",
            "the network share was disconnected",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::Unsupported => tr!(
            "OPEN_FAILURE_UNSUPPORTED",
            "unsupported file format",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::Damaged => tr!(
            "OPEN_FAILURE_DAMAGED",
            "the file is damaged or in an unsupported format",
            #description = "Why a file failed to open, shown after \"failed to open:\". \
                Lowercase, without a trailing period."
        ),
        OpenFailureReason::Other => {
            return match error {
                PlaybackStartError::OpenFailed { detail, .. }
                | PlaybackStartError::MediaError(detail) => detail.clone(),
                error => error.to_string(),
            };
        }
    };
    text.to_string()
}

/// Adds a failure at `path` to the current run. The run's folder becomes the deepest folder
/// shared with earlier failures; if they only share a filesystem root, a new run starts.
fn next_open_failures(previous: Option<OpenFailures>, path: &Path) -> OpenFailures {
    let own_folder = path.parent().unwrap_or(path).to_path_buf();
    let Some(previous) = previous else {
        return OpenFailures {
            folder: own_folder,
            in_folder: 1,
            total: 1,
        };
    };

    let shared = previous
        .folder
        .components()
        .zip(own_folder.components())
        .take_while(|(a, b)| a == b)
        .map(|(component, _)| component)
        .collect::<PathBuf>();
    let meaningful = shared.components().any(|component| match component {
        Component::Normal(_) => true,
        Component::Prefix(prefix) => {
            matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
        }
        _ => false,
    });

    if meaningful {
        OpenFailures {
            folder: shared,
            in_folder: previous.in_folder + 1,
            total: previous.total + 1,
        }
    } else {
        OpenFailures {
            folder: own_folder,
            in_folder: 1,
            total: previous.total + 1,
        }
    }
}

#[cfg(test)]
mod open_failure_tests {
    use super::*;

    fn run(paths: &[&str]) -> OpenFailures {
        paths
            .iter()
            .fold(None, |previous, path| {
                Some(next_open_failures(previous, Path::new(path)))
            })
            .unwrap()
    }

    #[test]
    fn failures_across_albums_on_one_share_count_toward_the_share() {
        let failures = run(&[
            "/mnt/nas/music/a/1.flac",
            "/mnt/nas/music/b/1.flac",
            "/mnt/nas/music/b/2.flac",
        ]);
        assert_eq!(failures.folder, PathBuf::from("/mnt/nas/music"));
        assert_eq!(failures.in_folder, 3);
    }

    #[test]
    fn a_failure_in_an_unrelated_folder_starts_a_new_run() {
        let failures = run(&["/mnt/nas/a/1.flac", "/home/me/2.flac"]);
        assert_eq!(failures.folder, PathBuf::from("/home/me"));
        assert_eq!(failures.in_folder, 1);
        assert_eq!(failures.total, 2);
    }
}
