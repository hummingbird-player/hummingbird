//! The `org.freedesktop.ReserveDevice1` device reservation protocol. The original specification
//! is no longer online; `pw-reserve` (<https://docs.pipewire.org/page_man_pw-reserve_1.html>)
//! implements the same protocol.

use std::{
    collections::BTreeMap,
    path::Path,
    pin::pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{
    channel::oneshot,
    executor::block_on,
    future::{Either, select},
};
use tracing::{debug, warn};
use zbus::{
    Connection,
    fdo::{RequestNameFlags, RequestNameReply},
};

const SERVICE_PREFIX: &str = "org.freedesktop.ReserveDevice1.Audio";
const PATH_PREFIX: &str = "/org/freedesktop/ReserveDevice1/Audio";
const INTERFACE: &str = "org.freedesktop.ReserveDevice1";
/// Above WirePlumber (-20) and PulseAudio (0), below JACK (`i32::MAX`).
pub(super) const PRIORITY: i32 = 1;
const APPLICATION_NAME: &str = "Hummingbird";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReserveError {
    /// The holder refused to release the card.
    Busy,
    /// We aren't allowed to own reservation names, usually because of a sandbox.
    Sandboxed,
    Other(String),
}

/// Shared session bus connection. `None` without a session bus, and so without a sound server.
fn connection() -> Option<&'static Connection> {
    static CONNECTION: OnceLock<Option<Connection>> = OnceLock::new();
    CONNECTION
        .get_or_init(|| match block_on(Connection::session()) {
            Ok(connection) => Some(connection),
            Err(error) => {
                warn!("no session bus; ALSA devices will be opened without reservation: {error}");
                None
            }
        })
        .as_ref()
}

fn service_name(card: i32) -> String {
    format!("{SERVICE_PREFIX}{card}")
}

fn object_path(card: i32) -> String {
    format!("{PATH_PREFIX}{card}")
}

fn is_access_denied(error: &zbus::Error) -> bool {
    // depending on what refused the request, this is either an FDO error or a method error
    format!("{error:?}").contains("AccessDenied")
}

/// Timeout for property queries. WirePlumber can be slow to answer while setting up a card.
const QUERY_TIMEOUT: Duration = Duration::from_millis(300);
/// How long to keep a reservation after its stream closes mid-playback, so a stream reopening
/// in another format can reuse it.
const LINGER: Duration = Duration::from_secs(2);
/// How long to keep retrying if the current owner refuses to release the card.
const ACQUIRE_PATIENCE: Duration = Duration::from_millis(2500);

/// Resolves to `None` if `future` takes longer than `timeout`.
async fn with_timeout<F: Future>(future: F, timeout: Duration) -> Option<F::Output> {
    let (timer_tx, timer_rx) = oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        let _ = timer_tx.send(());
    });
    match select(pin!(future), timer_rx).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(_) => None,
    }
}

/// The device name the card's owner publishes (`alsa_card.*` for WirePlumber).
pub(super) fn application_device_name(card: i32) -> Option<String> {
    holder_property(card, "ApplicationDeviceName")
}

/// A string property of the card's owner. `None` if there's no owner or it doesn't respond.
pub(super) fn holder_property(card: i32, property: &str) -> Option<String> {
    let connection = connection()?;
    let name = service_name(card);
    let path = object_path(card);
    let body = (INTERFACE, property);
    let call = connection.call_method(
        Some(name.as_str()),
        path.as_str(),
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &body,
    );
    let reply = block_on(with_timeout(call, QUERY_TIMEOUT))?.ok()?;
    let value: zbus::OwnedVariant = reply.body().deserialize().ok()?;
    String::try_from(value).ok()
}

/// Used to tell a stream that another application has asked for its card over D-Bus.
#[derive(Default)]
pub(super) struct ReleaseSignal {
    requested: AtomicBool,
}

impl ReleaseSignal {
    pub(super) fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(super) fn clear(&self) {
        self.requested.store(false, Ordering::Release);
    }

    fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }
}

enum Owner {
    /// Render thread polling `ReleaseSignal`, or a probe (`None`).
    Active(Option<Arc<ReleaseSignal>>),
    /// The PCM is closed, so release requests are granted at once.
    Closed,
}

struct HolderState {
    owner: Owner,
    /// Card was given away via `RequestRelease`.
    revoked: bool,
    /// Woken once the reservation is dropped.
    waiters: Vec<oneshot::Sender<()>>,
}

/// State shared between a [`Reservation`] and its D-Bus object.
struct Holder {
    state: Mutex<HolderState>,
}

impl Holder {
    fn active(signal: Option<Arc<ReleaseSignal>>) -> Self {
        Self {
            state: Mutex::new(HolderState {
                owner: Owner::Active(signal),
                revoked: false,
                waiters: Vec::new(),
            }),
        }
    }

    /// Reattaches a lingering reservation, or returns `false` if revoked.
    fn try_reuse(&self, signal: Option<Arc<ReleaseSignal>>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.revoked {
            return false;
        }
        state.owner = Owner::Active(signal);
        true
    }

    /// Detaches the stream. Returns `true` if already revoked.
    fn begin_linger(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Owner::Active(signal) = &mut state.owner
            && let Some(signal) = signal.take()
        {
            signal.clear();
        }
        if state.revoked {
            return true;
        }
        state.owner = Owner::Closed;
        false
    }

    /// Marks the holder closed and returns `(revoked, waiters)`.
    fn begin_drop(&self) -> (bool, Vec<oneshot::Sender<()>>) {
        let mut state = self.state.lock().unwrap();
        if let Owner::Active(Some(signal)) = &state.owner {
            signal.clear();
        }
        state.owner = Owner::Closed;
        (state.revoked, std::mem::take(&mut state.waiters))
    }
}

struct ReserveDevice {
    device_name: String,
    holder: Arc<Holder>,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl ReserveDevice {
    async fn request_release(&self, priority: i32) -> bool {
        if priority <= PRIORITY {
            debug!(
                "refused release of {} to priority {priority}",
                self.device_name
            );
            return false;
        }
        let receiver = {
            let mut state = self.holder.state.lock().unwrap();
            state.revoked = true;
            match &state.owner {
                Owner::Active(signal) => {
                    if let Some(signal) = signal {
                        signal.request();
                    }
                    let (sender, receiver) = oneshot::channel();
                    state.waiters.push(sender);
                    Some(receiver)
                }
                Owner::Closed => None,
            }
        };
        if let Some(receiver) = receiver {
            let _ = receiver.await;
        }
        debug!("released {} to priority {priority}", self.device_name);
        true
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> String {
        APPLICATION_NAME.to_string()
    }

    #[zbus(property)]
    fn application_device_name(&self) -> String {
        self.device_name.clone()
    }
}

/// Reservations kept after their stream closed mid-playback, by card. The `u64` stops a stale
/// timer from dropping a newer one.
static LINGERING: Mutex<Vec<(i32, u64, Reservation)>> = Mutex::new(Vec::new());
static LINGER_ID: AtomicU64 = AtomicU64::new(0);
/// Serializes reservation and release per card so an old drop can't tear down a newer one.
static CARD_LOCKS: Mutex<BTreeMap<i32, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

fn card_lock(card: i32) -> Arc<Mutex<()>> {
    CARD_LOCKS.lock().unwrap().entry(card).or_default().clone()
}

/// When we last gave each card back, keyed by card index.
static RELEASED_AT: Mutex<Vec<(i32, Instant)>> = Mutex::new(Vec::new());
/// How long WirePlumber can take to set up a card again after getting it back.
const REBUILD_WINDOW: Duration = Duration::from_secs(5);

/// Whether we gave `card` back recently enough that WirePlumber may still be setting it up.
/// Taking it again then hits a WirePlumber (0.5.19) race that adds a `.2` suffix to the sink
/// name, changing the user's default device.
pub(super) fn recently_released(card: i32) -> bool {
    RELEASED_AT
        .lock()
        .unwrap()
        .iter()
        .any(|(c, at)| *c == card && at.elapsed() < REBUILD_WINDOW)
}

/// A reservation for a card. Dropping it gives the card back.
pub(super) struct Reservation {
    connection: &'static Connection,
    card: i32,
    holder: Arc<Holder>,
    /// Set when released under the card lock so `Drop` skips re-locking.
    released: bool,
}

impl Reservation {
    /// Reserves the card, reusing a lingering reservation or asking the owner to release it.
    /// `Ok(None)` if there's no session bus.
    pub(super) fn acquire(
        card: i32,
        release: Option<Arc<ReleaseSignal>>,
    ) -> Result<Option<Self>, ReserveError> {
        let lock = card_lock(card);
        let _guard = lock.lock().unwrap();
        if let Some(reservation) = take_lingering(card) {
            if reservation.holder.try_reuse(release.clone()) {
                debug!("reusing reservation of ALSA card {card}");
                return Ok(Some(reservation));
            }
            // given away while lingering
            reservation.release_locked();
        }

        let Some(connection) = connection() else {
            return Ok(None);
        };
        let name = service_name(card);
        let name = name.as_str();
        let path = object_path(card);
        let device_name = application_device_name(card).unwrap_or_else(|| format!("hw:{card}"));
        let holder = Arc::new(Holder::active(release));

        let existing = block_on(connection.object_server().at(
            path.as_str(),
            ReserveDevice {
                device_name,
                holder: holder.clone(),
            },
        ))
        .map_err(|e| ReserveError::Other(e.to_string()))?;
        if existing.is_some() {
            return Err(ReserveError::Busy);
        }

        if let Err(error) = block_on(async {
            let flags = RequestNameFlags::DO_NOT_QUEUE | RequestNameFlags::ALLOW_REPLACEMENT;
            // whether we now own the name
            let request = |flags| async move {
                match connection.request_name_with_flags(name, flags).await {
                    Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => Ok(true),
                    Ok(RequestNameReply::Exists | RequestNameReply::InQueue)
                    | Err(zbus::Error::NameTaken) => Ok(false),
                    Err(error) if is_access_denied(&error) => Err(ReserveError::Sandboxed),
                    Err(error) => Err(ReserveError::Other(error.to_string())),
                }
            };

            if request(flags).await? {
                return Ok(());
            }

            // WirePlumber refuses while it's setting up a card, so retry for a bit
            let started = Instant::now();
            let mut delay = Duration::from_millis(100);
            loop {
                let granted = connection
                    .call_method(
                        Some(name),
                        path.as_str(),
                        Some(INTERFACE),
                        "RequestRelease",
                        &(PRIORITY,),
                    )
                    .await
                    .and_then(|reply| reply.body().deserialize::<bool>());
                match granted {
                    Ok(true) => break,
                    Err(error) if is_access_denied(&error) => return Err(ReserveError::Sandboxed),
                    Ok(false) => debug!("{name} refused RequestRelease"),
                    Err(error) => debug!("RequestRelease on {name} failed: {error}"),
                }
                // the owner may have released the name in the meantime
                if request(flags).await? {
                    return Ok(());
                }
                if started.elapsed() + delay > ACQUIRE_PATIENCE {
                    return Err(ReserveError::Busy);
                }
                std::thread::sleep(delay);
                delay *= 2;
            }

            if request(flags | RequestNameFlags::REPLACE_EXISTING).await? {
                Ok(())
            } else {
                Err(ReserveError::Busy)
            }
        }) {
            block_on(tear_down(connection, card, &holder, false));
            return Err(error);
        }

        debug!("reserved ALSA card {card}");
        Ok(Some(Self {
            connection,
            card,
            holder,
            released: false,
        }))
    }

    /// Keeps the reservation for [`LINGER`] after the stream closed the card, so a stream
    /// reopening on it can reuse it. Release requests are granted immediately meanwhile.
    pub(super) fn linger(self) {
        let card = self.card;
        let lock = card_lock(card);
        let _guard = lock.lock().unwrap();
        if self.holder.begin_linger() {
            self.release_locked();
            return;
        }
        if let Some(previous) = take_lingering(card) {
            previous.release_locked();
        }
        let id = LINGER_ID.fetch_add(1, Ordering::Relaxed);
        LINGERING.lock().unwrap().push((card, id, self));

        std::thread::spawn(move || {
            std::thread::sleep(LINGER);
            let lock = card_lock(card);
            let _guard = lock.lock().unwrap();
            let expired = {
                let mut lingering = LINGERING.lock().unwrap();
                lingering
                    .iter()
                    .position(|(_, i, _)| *i == id)
                    .map(|index| lingering.swap_remove(index).2)
            };
            if let Some(expired) = expired {
                expired.release_locked();
            }
        });
    }

    fn release_locked(mut self) {
        self.released = true;
        self.give_back();
    }

    fn give_back(&self) {
        block_on(tear_down(self.connection, self.card, &self.holder, true));
        let mut released = RELEASED_AT.lock().unwrap();
        released.retain(|(card, _)| *card != self.card);
        released.push((self.card, Instant::now()));
        debug!("released ALSA card {}", self.card);
    }
}

async fn tear_down(connection: &Connection, card: i32, holder: &Holder, owns_name: bool) {
    let (revoked, waiters) = holder.begin_drop();
    let name = service_name(card);
    if owns_name
        && !revoked
        && let Err(error) = connection.release_name(name.as_str()).await
    {
        warn!("could not release {name}: {error}");
    }
    let _ = connection
        .object_server()
        .remove::<ReserveDevice, _>(object_path(card).as_str())
        .await;
    drop(waiters);
}

/// Whether we're still holding `card` with a lingering reservation.
pub(super) fn is_lingering(card: i32) -> bool {
    LINGERING.lock().unwrap().iter().any(|(c, _, _)| *c == card)
}

fn take_lingering(card: i32) -> Option<Reservation> {
    let mut lingering = LINGERING.lock().unwrap();
    let index = lingering.iter().position(|(c, _, _)| *c == card)?;
    Some(lingering.swap_remove(index).2)
}

/// Gives back every lingering card. Used when bit-perfect playback is turned off.
pub(super) fn release_lingering() {
    let cards: Vec<_> = LINGERING
        .lock()
        .unwrap()
        .iter()
        .map(|(card, _, _)| *card)
        .collect();
    for card in cards {
        let lock = card_lock(card);
        let _guard = lock.lock().unwrap();
        if let Some(reservation) = take_lingering(card) {
            reservation.release_locked();
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.released {
            let lock = card_lock(self.card);
            let _guard = lock.lock().unwrap();
            self.give_back();
        }
    }
}

/// Whether a Flatpak sandbox lacks the session bus or `/dev/snd` permissions we need. Other
/// sandboxes are detected when they deny access.
pub(super) fn sandbox_blocks_access() -> bool {
    let Ok(info) = std::fs::read_to_string("/.flatpak-info") else {
        return false;
    };
    !Path::new("/dev/snd").exists() || !flatpak_allows_reservation(&info)
}

fn flatpak_allows_reservation(info: &str) -> bool {
    let mut section = "";
    for line in info.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match section {
            // full access to the session bus
            "Context" if key == "sockets" && value.split(';').any(|s| s == "session-bus") => {
                return true;
            }
            "Session Bus Policy"
                if value == "own"
                    && (key == "org.freedesktop.ReserveDevice1.*"
                        || key == "org.freedesktop.*"
                        || key.starts_with(SERVICE_PREFIX)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use futures::executor::block_on;

    use super::{
        Holder, PRIORITY, ReleaseSignal, ReserveDevice, flatpak_allows_reservation, with_timeout,
    };

    fn device(holder: &Arc<Holder>) -> ReserveDevice {
        ReserveDevice {
            device_name: "test".into(),
            holder: holder.clone(),
        }
    }

    #[test]
    fn reads_flatpak_bus_policy() {
        let without = "[Application]\nname=org.example\n\n[Context]\nsockets=wayland;pulseaudio;\n\
                       \n[Session Bus Policy]\norg.mpris.MediaPlayer2.Hummingbird=own\n";
        assert!(!flatpak_allows_reservation(without));

        let with = format!("{without}org.freedesktop.ReserveDevice1.*=own\n");
        assert!(flatpak_allows_reservation(&with));

        let talk_only = format!("{without}org.freedesktop.ReserveDevice1.*=talk\n");
        assert!(!flatpak_allows_reservation(&talk_only));

        let full_bus = "[Context]\nsockets=wayland;session-bus;\n";
        assert!(flatpak_allows_reservation(full_bus));
    }

    #[test]
    fn request_release_waits_until_reservation_drops() {
        // render thread signal and probe (None)
        for signal in [Some(Arc::new(ReleaseSignal::default())), None] {
            let holder = Arc::new(Holder::active(signal.clone()));
            let device = device(&holder);
            let mut fut = Box::pin(device.request_release(PRIORITY + 1));
            let mut cx = Context::from_waker(Waker::noop());
            assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
            assert!(signal.as_ref().is_none_or(|signal| signal.requested()));

            assert!(holder.begin_drop().0);
            assert!(signal.is_none_or(|signal| !signal.requested()));
            let reply = block_on(with_timeout(fut, Duration::from_secs(1)));
            assert_eq!(reply, Some(true));
        }
    }

    #[test]
    fn request_release_returns_immediately_when_closed() {
        let signal = Arc::new(ReleaseSignal::default());
        let holder = Arc::new(Holder::active(Some(signal.clone())));
        assert!(!holder.begin_linger());
        let reply = block_on(with_timeout(
            device(&holder).request_release(PRIORITY + 1),
            Duration::from_secs(1),
        ));
        assert_eq!(reply, Some(true));
        assert!(!holder.try_reuse(Some(signal)));
    }

    #[test]
    fn begin_linger_detects_concurrent_release_and_wakes_on_drop() {
        let signal = Arc::new(ReleaseSignal::default());
        let holder = Arc::new(Holder::active(Some(signal.clone())));
        let device = device(&holder);
        let mut fut = Box::pin(device.request_release(PRIORITY + 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);

        assert!(holder.begin_linger());
        assert!(!signal.requested());
        assert!(holder.begin_drop().0);

        let reply = block_on(with_timeout(fut, Duration::from_secs(1)));
        assert_eq!(reply, Some(true));
    }

    #[test]
    fn request_release_refuses_lower_or_equal_priority() {
        let signal = Arc::new(ReleaseSignal::default());
        let holder = Arc::new(Holder::active(Some(signal.clone())));
        let device = device(&holder);
        assert!(!block_on(device.request_release(PRIORITY)));
        assert!(!block_on(device.request_release(PRIORITY - 10)));
        assert!(!signal.requested());
    }
}
