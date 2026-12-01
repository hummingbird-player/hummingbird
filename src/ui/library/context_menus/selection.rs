//! Context menus for multi-row selections of tracks, albums, and artists.

use std::hash::{Hash, Hasher};

use cntp_i18n::{tr, trn};
use gpui::{
    AnyElement, AnyView, App, AppContext, Context, Entity, IntoElement, SharedString, Window,
    prelude::FluentBuilder,
};
use rustc_hash::FxHasher;

use crate::{
    library::db::{self, playlists},
    ui::{
        app::Pool,
        components::{
            icons::{PLAY, PLAYLIST_ADD, PLAYLIST_REMOVE, PLUS, SHUFFLE, STAR, STAR_FILLED},
            menu::{menu, menu_item, menu_separator},
        },
        library::add_to_playlist::AddToPlaylist,
        models::{LIKED_SONGS_PLAYLIST_ID, Models, PlaylistEvent, toggle_album_like},
    },
};

use super::{
    QueueAction, add_n_to_queue_label, play_n_now_label, queue_album_ids, queue_artist_ids,
    queue_track_ids, rescan_albums, rescan_artists, rescan_track_ids,
};

/// Ids bound into one liked-state lookup.
const LIKED_LOOKUP_CHUNK: usize = 2048;

fn ids_key(kind: &'static str, ids: &[i64]) -> (&'static str, usize) {
    let mut hasher = FxHasher::default();
    ids.hash(&mut hasher);
    (kind, hasher.finish() as usize)
}

struct AddToState {
    show: Entity<bool>,
    add_to: Entity<AddToPlaylist>,
}

/// Keeps the "add to playlist" palette for a selection alive while its menu is shown.
fn add_to_state(
    kind: &'static str,
    ids: &[i64],
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(&mut App, Entity<bool>) -> Entity<AddToPlaylist>,
) -> (Entity<bool>, Entity<AddToPlaylist>) {
    let state = window.use_keyed_state(ids_key(kind, ids), cx, |_, cx| {
        let show = cx.new(|_| false);
        let add_to = build(cx, show.clone());
        AddToState { show, add_to }
    });
    let state = state.read(cx);
    (state.show.clone(), state.add_to.clone())
}

/// Whether every track of a selection is liked, loaded when its menu opens.
struct LikedState {
    all_liked: Option<bool>,
}

fn liked_state(ids: &[i64], window: &mut Window, cx: &mut App) -> Option<bool> {
    let state = window.use_keyed_state(ids_key("multi-track-liked", ids), cx, {
        let ids = ids.to_vec();
        move |_, cx: &mut Context<LikedState>| {
            let pool = cx.global::<Pool>().0.clone();
            let total = ids.len();
            let task = crate::RUNTIME.spawn(async move {
                let mut liked = 0;
                for chunk in ids.chunks(LIKED_LOOKUP_CHUNK) {
                    liked += playlists()
                        .by_id(LIKED_SONGS_PLAYLIST_ID)
                        .playlist_items(chunk.iter().copied())
                        .fetch_rows(&pool)
                        .await?
                        .len();
                }
                Ok::<_, sqlx::Error>(liked)
            });
            cx.spawn(async move |this, cx| {
                let liked = match task.await {
                    Ok(Ok(liked)) => liked,
                    Ok(Err(error)) => {
                        tracing::error!(?error, "could not load liked state for selection");
                        return;
                    }
                    Err(error) => {
                        tracing::error!(?error, "selection liked-state task failed");
                        return;
                    }
                };
                this.update(cx, |state: &mut LikedState, cx| {
                    state.all_liked = Some(liked >= total);
                    cx.notify();
                })
                .ok();
            })
            .detach();
            LikedState { all_liked: None }
        }
    });
    state.read(cx).all_liked
}

/// The playlist a track selection belongs to, so it can be removed from it.
#[derive(Clone)]
pub struct SelectionPlaylistInfo {
    pub playlist_id: i64,
    pub item_ids: Vec<i64>,
}

fn remove_items_from_playlist(info: SelectionPlaylistInfo, cx: &mut App) {
    let pool = cx.global::<Pool>().0.clone();
    let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();
    let playlist_id = info.playlist_id;
    cx.spawn(async move |cx| {
        let task = crate::RUNTIME.spawn(async move {
            for item_id in info.item_ids {
                db::remove_playlist_item(&pool, item_id).await?;
            }
            Ok::<_, sqlx::Error>(())
        });
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(?error, "could not remove tracks from playlist"),
            Err(error) => tracing::error!(?error, "remove-from-playlist task panicked"),
        }
        playlist_tracker.update(cx, |_, cx| {
            cx.emit(PlaylistEvent::PlaylistUpdated(playlist_id));
        });
    })
    .detach();
}

/// The context menu for several selected library tracks, plus the add-to-playlist overlay that
/// must be rendered next to it.
pub fn multi_track_menu(
    track_ids: Vec<i64>,
    playlist: Option<SelectionPlaylistInfo>,
    window: &mut Window,
    cx: &mut App,
) -> (AnyElement, AnyView) {
    let (show_add_to, add_to) = add_to_state("multi-track-add-to", &track_ids, window, cx, {
        let track_ids = track_ids.clone();
        move |cx, show| AddToPlaylist::new(cx, show, track_ids)
    });
    let all_liked = liked_state(&track_ids, window, cx);
    let count = track_ids.len();

    let play_ids = track_ids.clone();
    let next_ids = track_ids.clone();
    let queue_ids = track_ids.clone();
    let like_ids = track_ids.clone();
    let rescan_ids = track_ids;

    let menu = menu()
        .item(menu_item(
            "multi_track_play",
            Some(PLAY),
            play_n_now_label(count),
            move |_, _, cx| queue_track_ids(cx, play_ids.clone(), QueueAction::PlayNow),
        ))
        .item(menu_item(
            "multi_track_play_next",
            None::<SharedString>,
            tr!("PLAY_NEXT"),
            move |_, _, cx| queue_track_ids(cx, next_ids.clone(), QueueAction::PlayNext),
        ))
        .item(menu_item(
            "multi_track_add_to_queue",
            Some(PLUS),
            add_n_to_queue_label(count),
            move |_, _, cx| queue_track_ids(cx, queue_ids.clone(), QueueAction::Append),
        ))
        .item(menu_separator())
        .when_some(all_liked, |menu, all_liked| {
            menu.item(menu_item(
                "multi_track_toggle_like",
                Some(if all_liked { STAR_FILLED } else { STAR }),
                if all_liked {
                    tr!("UNLIKE")
                } else {
                    tr!("LIKE")
                },
                move |_, _, cx| toggle_album_like(like_ids.clone(), all_liked, cx),
            ))
        })
        .item(menu_item(
            "multi_track_add_to_playlist",
            Some(PLAYLIST_ADD),
            tr!("ADD_TO_PLAYLIST"),
            move |_, _, cx| show_add_to.write(cx, true),
        ))
        .item(menu_separator())
        .item(menu_item(
            "multi_track_rescan",
            None::<SharedString>,
            trn!(
                "RESCAN_N_TRACKS",
                "Rescan {{count}} track",
                "Rescan {{count}} tracks",
                count = count
            ),
            move |_, _, cx| rescan_track_ids(cx, rescan_ids.clone()),
        ))
        .when_some(playlist, |menu, info| {
            let remove_count = info.item_ids.len();
            menu.item(menu_separator()).item(menu_item(
                "multi_track_remove_from_playlist",
                Some(PLAYLIST_REMOVE),
                trn!(
                    "REMOVE_N_FROM_PLAYLIST",
                    "Remove {{count}} track from playlist",
                    "Remove {{count}} tracks from playlist",
                    count = remove_count
                ),
                move |_, _, cx| remove_items_from_playlist(info.clone(), cx),
            ))
        })
        .into_any_element();

    (menu, add_to.into())
}

/// A kind of track collection that can be multi-selected.
#[derive(Clone, Copy)]
enum Collection {
    Albums,
    Artists,
}

impl Collection {
    fn queue(self, cx: &mut App, ids: Vec<i64>, action: QueueAction) {
        match self {
            Collection::Albums => queue_album_ids(cx, ids, action),
            Collection::Artists => queue_artist_ids(cx, ids, action),
        }
    }

    fn rescan(self, cx: &mut App, ids: Vec<i64>) {
        match self {
            Collection::Albums => rescan_albums(cx, ids),
            Collection::Artists => rescan_artists(cx, ids),
        }
    }

    fn play_label(self, count: usize) -> SharedString {
        match self {
            Collection::Albums => trn!(
                "PLAY_N_ALBUMS",
                "Play {{count}} album",
                "Play {{count}} albums",
                count = count
            ),
            Collection::Artists => trn!(
                "PLAY_N_ARTISTS",
                "Play {{count}} artist",
                "Play {{count}} artists",
                count = count
            ),
        }
        .into()
    }

    fn rescan_label(self, count: usize) -> SharedString {
        match self {
            Collection::Albums => trn!(
                "RESCAN_N_ALBUMS",
                "Rescan {{count}} album",
                "Rescan {{count}} albums",
                count = count
            ),
            Collection::Artists => trn!(
                "RESCAN_N_ARTISTS",
                "Rescan {{count}} artist",
                "Rescan {{count}} artists",
                count = count
            ),
        }
        .into()
    }
}

fn collection_menu(kind: Collection, ids: Vec<i64>, show_add_to: Entity<bool>) -> AnyElement {
    let count = ids.len();
    let on_action = |action: QueueAction| {
        let ids = ids.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            kind.queue(cx, ids.clone(), action)
        }
    };
    let rescan_ids = ids.clone();

    menu()
        .item(menu_item(
            "multi_collection_play",
            Some(PLAY),
            kind.play_label(count),
            on_action(QueueAction::Replace),
        ))
        .item(menu_item(
            "multi_collection_play_next",
            None::<SharedString>,
            tr!("PLAY_NEXT"),
            on_action(QueueAction::PlayNext),
        ))
        .item(menu_item(
            "multi_collection_shuffle",
            Some(SHUFFLE),
            tr!("SHUFFLE"),
            on_action(QueueAction::Shuffle),
        ))
        .item(menu_item(
            "multi_collection_add_to_queue",
            Some(PLUS),
            tr!("ADD_TO_QUEUE"),
            on_action(QueueAction::Append),
        ))
        .item(menu_separator())
        .item(menu_item(
            "multi_collection_add_to_playlist",
            Some(PLAYLIST_ADD),
            tr!("ADD_TO_PLAYLIST"),
            move |_, _, cx| show_add_to.write(cx, true),
        ))
        .item(menu_separator())
        .item(menu_item(
            "multi_collection_rescan",
            None::<SharedString>,
            kind.rescan_label(count),
            move |_, _, cx| kind.rescan(cx, rescan_ids.clone()),
        ))
        .into_any_element()
}

/// The context menu for several selected albums, plus its add-to-playlist overlay.
pub fn multi_album_menu(
    album_ids: Vec<i64>,
    window: &mut Window,
    cx: &mut App,
) -> (AnyElement, AnyView) {
    let (show_add_to, add_to) = add_to_state("multi-album-add-to", &album_ids, window, cx, {
        let album_ids = album_ids.clone();
        move |cx, show| AddToPlaylist::new_albums(cx, show, album_ids)
    });
    let menu = collection_menu(Collection::Albums, album_ids, show_add_to);
    (menu, add_to.into())
}

/// The context menu for several selected artists, plus its add-to-playlist overlay.
pub fn multi_artist_menu(
    artist_ids: Vec<i64>,
    window: &mut Window,
    cx: &mut App,
) -> (AnyElement, AnyView) {
    let (show_add_to, add_to) = add_to_state("multi-artist-add-to", &artist_ids, window, cx, {
        let artist_ids = artist_ids.clone();
        move |cx, show| AddToPlaylist::new_artists(cx, show, artist_ids)
    });
    let menu = collection_menu(Collection::Artists, artist_ids, show_add_to);
    (menu, add_to.into())
}
