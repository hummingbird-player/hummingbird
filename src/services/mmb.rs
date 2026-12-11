pub mod discord;
#[cfg(feature = "proprietary-services")]
pub mod lastfm;
#[cfg(feature = "libre-services")]
pub mod listenbrainz;

use std::{path::PathBuf, sync::Arc};

use crate::{media::metadata::Metadata, playback::thread::PlaybackState};
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::{sync::Mutex, task::JoinHandle};

/// MediaMetadataBroadcastService is a trait that can be implemented by services that wish to
/// display information about the currently playing track. When the currently playing track
/// changes, the service will be provided with the track's metadata, duration, and current
/// playback position.
///
/// The service is responsible for displaying this information in the appropriate manner. For
/// example, a service providing desktop integration should update immediately, while a service
/// that provides scrobbling functionality might want to wait some time before recording the
/// scrobble.
///
/// Events are delivered one at a time, in the order they happened.
///
/// Note that MMBS operations can be performed on the UI thread, and thus services should not
/// perform substantial blocking operations in their MMBS implementations. If, for example, a
/// network request is needed, use an async function to perform the request.
#[async_trait]
pub trait MediaMetadataBroadcastService {
    /// Called when a new track is played.
    async fn new_track(&mut self, file_path: PathBuf);
    /// Called when new metadata is recieved from the codec.
    async fn metadata_recieved(&mut self, info: Arc<Metadata>);
    /// Called when the playback state changes. This includes pausing, unpausing, and stopping.
    async fn state_changed(&mut self, state: PlaybackState);
    /// Called when the position of the currently playing track changes, or when a new track is
    /// played. Time is in seconds.
    async fn position_changed(&mut self, position: u64);
    /// Called when the duration of the currently playing track changes, or when a new track is
    /// played. Time is in seconds.
    async fn duration_changed(&mut self, duration: u64);
    /// Enable or disable the service.
    async fn set_enabled(&mut self, _enabled: bool) {}
}

/// A call to make on a [`MediaMetadataBroadcastService`].
#[derive(Clone)]
pub enum MMBSEvent {
    NewTrack(PathBuf),
    MetadataRecieved(Arc<Metadata>),
    StateChanged(PlaybackState),
    PositionChanged(u64),
    DurationChanged(u64),
    SetEnabled(bool),
}

impl MMBSEvent {
    fn apply(self, service: &mut (dyn MediaMetadataBroadcastService + Send)) -> BoxFuture<'_, ()> {
        match self {
            MMBSEvent::NewTrack(path) => service.new_track(path),
            MMBSEvent::MetadataRecieved(metadata) => service.metadata_recieved(metadata),
            MMBSEvent::StateChanged(state) => service.state_changed(state),
            MMBSEvent::PositionChanged(position) => service.position_changed(position),
            MMBSEvent::DurationChanged(duration) => service.duration_changed(duration),
            MMBSEvent::SetEnabled(enabled) => service.set_enabled(enabled),
        }
    }
}

/// Delivers events to a [`MediaMetadataBroadcastService`] in dispatch order. Each event gets its
/// own task, which waits for the previous event's task to finish before running.
pub struct MMBSHandle {
    service: Arc<Mutex<dyn MediaMetadataBroadcastService + Send>>,
    tail: Option<JoinHandle<()>>,
}

impl MMBSHandle {
    pub fn new(service: impl MediaMetadataBroadcastService + Send + 'static) -> Self {
        MMBSHandle {
            service: Arc::new(Mutex::new(service)),
            tail: None,
        }
    }

    pub fn dispatch(&mut self, event: MMBSEvent) {
        let previous = self.tail.take();
        let service = self.service.clone();

        self.tail = Some(crate::RUNTIME.spawn(async move {
            if let Some(previous) = previous {
                // don't care if the last one panicked, keep going
                let _ = previous.await;
            }

            let mut service = service.lock().await;
            event.apply(&mut *service).await;
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;

    struct Recorder(Arc<StdMutex<Vec<u64>>>);

    #[async_trait]
    impl MediaMetadataBroadcastService for Recorder {
        async fn new_track(&mut self, _: PathBuf) {}
        async fn metadata_recieved(&mut self, _: Arc<Metadata>) {}
        async fn state_changed(&mut self, _: PlaybackState) {}
        async fn position_changed(&mut self, position: u64) {
            // give later tasks a chance to jump ahead, like a network request would
            if position.is_multiple_of(3) {
                tokio::task::yield_now().await;
            }
            self.0.lock().unwrap().push(position);
        }
        async fn duration_changed(&mut self, _: u64) {}
    }

    #[test]
    fn events_are_delivered_in_dispatch_order() {
        let received = Arc::new(StdMutex::new(Vec::new()));
        let mut handle = MMBSHandle::new(Recorder(received.clone()));

        // dispatch from outside the runtime like the UI thread does
        for position in 0..1000 {
            handle.dispatch(MMBSEvent::PositionChanged(position));
        }

        let tail = handle.tail.take().unwrap();
        crate::RUNTIME.block_on(tail).unwrap();

        let received = received.lock().unwrap();
        assert_eq!(*received, (0..1000).collect::<Vec<_>>());
    }
}
