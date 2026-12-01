use std::sync::{Arc, RwLock};

use cntp_i18n::tr;
use gpui::{
    App, AppContext, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, anchored, div, px,
};
use nucleo::Utf32String;
use tracing::error;

use crate::{
    library::{
        db::{self, SortDirection, TrackColumn, playlists, tracks},
        types::Playlist,
    },
    ui::{
        app::Pool,
        components::{
            async_resource::AsyncResource,
            icons::PLAYLIST_ADD,
            modal::modal,
            palette::{
                ExtraItem, ExtraItemProvider, FinderItemLeft, FinderItemRight, Palette, PaletteItem,
            },
        },
        models::{Models, PlaylistEvent},
    },
};

#[derive(Clone, Debug, PartialEq)]
enum TrackList {
    Single(i64),
    Multi(Vec<i64>),
    Albums(Vec<i64>),
    Artists(Vec<i64>),
}

impl TrackList {
    fn from_ids(ids: Vec<i64>) -> Self {
        if ids.len() == 1 {
            TrackList::Single(ids[0])
        } else {
            TrackList::Multi(ids)
        }
    }

    /// Builds a list from tracks gathered from albums or artists, dropping repeats (a track can
    /// belong to more than one selected artist).
    fn from_resolved_ids(ids: Vec<i64>) -> Self {
        let mut seen = rustc_hash::FxHashSet::default();
        Self::from_ids(ids.into_iter().filter(|id| seen.insert(*id)).collect())
    }

    fn first(&self) -> i64 {
        match self {
            TrackList::Single(id) => *id,
            TrackList::Multi(ids) => ids[0],
            TrackList::Albums(_) | TrackList::Artists(_) => {
                panic!("album and artist track lists must be resolved before use")
            }
        }
    }

    fn is_multi(&self) -> bool {
        !matches!(self, TrackList::Single(_))
    }

    fn ids(&self) -> &[i64] {
        match self {
            TrackList::Single(id) => std::slice::from_ref(id),
            TrackList::Multi(ids) => ids,
            TrackList::Albums(_) | TrackList::Artists(_) => &[],
        }
    }
}

type SharedTrackList = Arc<RwLock<TrackList>>;

fn read_track_list(shared: &SharedTrackList) -> TrackList {
    shared.read().expect("poisoned track_list lock").clone()
}

type PlaylistChoice = (TrackList, Playlist, Option<i64>);

impl PaletteItem for PlaylistChoice {
    fn left_content(&self, cx: &mut App) -> Option<FinderItemLeft> {
        self.1.left_content(cx)
    }

    fn middle_content(&self, _cx: &mut App) -> SharedString {
        if self.0.is_multi() {
            tr!("ADD_TO_SELECTED_PLAYLIST", name = self.1.name.0.as_str()).into()
        } else {
            if self.2.is_none() {
                tr!(
                    "ADD_TO_SELECTED_PLAYLIST",
                    "Add to {{name}}",
                    name = self.1.name.0.as_str()
                )
                .into()
            } else {
                tr!(
                    "REMOVE_FROM_SELECTED_PLAYLIST",
                    "Remove from {{name}}",
                    name = self.1.name.0.as_str()
                )
                .into()
            }
        }
    }

    fn right_content(&self, cx: &mut App) -> Option<FinderItemRight> {
        self.1.right_content(cx)
    }
}

type MatcherFunc = Box<dyn Fn(&Arc<PlaylistChoice>, &mut App) -> Utf32String + 'static>;
type OnAccept = Box<dyn Fn(&Arc<PlaylistChoice>, &mut App) + 'static>;

pub struct AddToPlaylist {
    show: Entity<bool>,
    palette: Entity<Palette<PlaylistChoice, MatcherFunc, OnAccept>>,
    track_list: SharedTrackList,
    playlists: Entity<AsyncResource<TrackList, Arc<Vec<PlaylistChoice>>>>,
}

impl AddToPlaylist {
    pub fn new(cx: &mut App, show: Entity<bool>, track_ids: Vec<i64>) -> Entity<Self> {
        Self::new_with_track_list(cx, show, TrackList::from_ids(track_ids))
    }

    pub fn new_album(cx: &mut App, show: Entity<bool>, album_id: i64) -> Entity<Self> {
        Self::new_albums(cx, show, vec![album_id])
    }

    pub fn new_albums(cx: &mut App, show: Entity<bool>, album_ids: Vec<i64>) -> Entity<Self> {
        Self::new_with_track_list(cx, show, TrackList::Albums(album_ids))
    }

    pub fn new_artist(cx: &mut App, show: Entity<bool>, artist_id: i64) -> Entity<Self> {
        Self::new_artists(cx, show, vec![artist_id])
    }

    pub fn new_artists(cx: &mut App, show: Entity<bool>, artist_ids: Vec<i64>) -> Entity<Self> {
        Self::new_with_track_list(cx, show, TrackList::Artists(artist_ids))
    }

    fn new_with_track_list(
        cx: &mut App,
        show: Entity<bool>,
        initial_track_list: TrackList,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let track_list: SharedTrackList = Arc::new(RwLock::new(initial_track_list));
            let initial_track_list = read_track_list(&track_list);
            let playlists_resource: Entity<AsyncResource<TrackList, Arc<Vec<PlaylistChoice>>>> =
                AsyncResource::pending(cx, initial_track_list);

            let track_list_for_observe = track_list.clone();
            cx.observe(&show, move |this: &mut Self, show, cx| {
                if !*show.read(cx) {
                    return;
                }
                let current = read_track_list(&track_list_for_observe);
                let pool = cx.global::<Pool>().0.clone();
                this.playlists.update(cx, |resource, cx| {
                    let load_track_list = current.clone();
                    resource.load(cx, current, async move {
                        load_playlist_choices(&pool, load_track_list).await
                    });
                });

                cx.notify();
            })
            .detach();

            let matcher: MatcherFunc = Box::new(|playlist, _| playlist.1.name.0.to_string().into());

            let show_clone = show.clone();

            let on_accept: OnAccept = Box::new(move |playlist, cx| {
                let track_ids = playlist.0.ids().to_vec();
                let playlist_id = playlist.1.id;

                if track_ids.len() == 1 {
                    let track_id = track_ids[0];
                    let has_track = playlist.2;

                    let pool = cx.global::<Pool>().0.clone();
                    let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();

                    cx.spawn(async move |cx| {
                        let task = if let Some(id) = has_track {
                            crate::RUNTIME
                                .spawn(async move { db::remove_playlist_item(&pool, id).await })
                        } else {
                            crate::RUNTIME.spawn(async move {
                                db::add_playlist_item(&pool, playlist_id, track_id)
                                    .await
                                    .map(|_| ())
                            })
                        };

                        match task.await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                error!("could not remove/add track from playlist: {err:?}");
                                return;
                            }
                            Err(err) => {
                                error!("remove/add from playlist task panicked: {err:?}");
                                return;
                            }
                        }

                        playlist_tracker.update(cx, |_, cx| {
                            cx.emit(PlaylistEvent::PlaylistUpdated(playlist_id));
                        });
                    })
                    .detach();
                } else {
                    let pool = cx.global::<Pool>().0.clone();
                    let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();

                    cx.spawn(async move |cx| {
                        let task = crate::RUNTIME.spawn(async move {
                            for track_id in &track_ids {
                                db::add_playlist_item(&pool, playlist_id, *track_id).await?;
                            }
                            Ok::<(), sqlx::Error>(())
                        });

                        match task.await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                error!("could not add tracks to playlist: {err:?}");
                                return;
                            }
                            Err(err) => {
                                error!("add tracks to playlist task panicked: {err:?}");
                                return;
                            }
                        }

                        playlist_tracker.update(cx, |_, cx| {
                            cx.emit(PlaylistEvent::PlaylistUpdated(playlist_id));
                        });
                    })
                    .detach();
                }

                show_clone.write(cx, false);
            });

            let palette = Palette::new(cx, Vec::new(), matcher, on_accept, &show);
            let palette_for_resource = palette.clone();
            cx.observe(&playlists_resource, move |_, resource, cx| {
                let Some(items) = resource.read(cx).ready().cloned() else {
                    return;
                };
                palette_for_resource.update(cx, |palette, cx| {
                    cx.emit(items.iter().cloned().map(Arc::new).collect::<Vec<_>>());
                    palette.reset(cx);
                });
            })
            .detach();

            let track_list_for_create = track_list.clone();
            let show_for_create = show.clone();
            let provider: ExtraItemProvider = Arc::new(move |query: &str| {
                let name = query.trim();
                if name.is_empty() {
                    return Vec::new();
                }

                let name_string = name.to_string();
                let display = tr!("CREATE_PLAYLIST", name = name_string);

                let show_clone2 = show_for_create.clone();
                let create_track_list = read_track_list(&track_list_for_create);

                vec![ExtraItem {
                    left: Some(FinderItemLeft::Icon(PLAYLIST_ADD.into())),
                    middle: display.into(),
                    right: None,
                    on_accept: Arc::new(move |cx| {
                        let pool = cx.global::<Pool>().0.clone();
                        let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();
                        let name_string = name_string.clone();
                        let create_track_list = create_track_list.clone();

                        cx.spawn(async move |cx| {
                            let task = crate::RUNTIME.spawn(async move {
                                let create_track_ids =
                                    resolve_track_list(&pool, create_track_list).await?;
                                let playlist_id = db::create_playlist(&pool, &name_string).await?;
                                for track_id in create_track_ids.ids() {
                                    db::add_playlist_item(&pool, playlist_id, *track_id).await?;
                                }
                                Ok::<i64, sqlx::Error>(playlist_id)
                            });

                            let playlist_id = match task.await {
                                Ok(Ok(id)) => id,
                                Ok(Err(err)) => {
                                    tracing::error!(
                                        "could not create playlist and add track: {err:?}"
                                    );
                                    return;
                                }
                                Err(err) => {
                                    tracing::error!("create playlist task panicked: {err:?}");
                                    return;
                                }
                            };

                            playlist_tracker.update(cx, |_, cx| {
                                cx.emit(PlaylistEvent::PlaylistUpdated(playlist_id));
                            });
                        })
                        .detach();

                        show_clone2.write(cx, false);
                    }),
                }]
            });

            cx.update_entity(&palette, |palette, cx| {
                palette.register_extra_provider(provider.clone(), cx);
            });

            Self {
                show,
                palette,
                track_list,
                playlists: playlists_resource,
            }
        })
    }

    pub fn set_track_ids(&self, track_ids: Vec<i64>) {
        *self.track_list.write().expect("poisoned track_list lock") =
            TrackList::from_ids(track_ids);
    }
}

async fn load_playlist_choices(
    pool: &sqlx::SqlitePool,
    track_list: TrackList,
) -> anyhow::Result<Arc<Vec<PlaylistChoice>>> {
    let track_list = resolve_track_list(pool, track_list).await?;
    let choices = if track_list.is_multi() {
        playlists()
            .fetch_list(pool)
            .await?
            .into_iter()
            .map(|playlist| (track_list.clone(), playlist, None))
            .collect()
    } else {
        playlists()
            .with_playlist_item(track_list.first())
            .fetch_rows(pool)
            .await?
            .into_iter()
            .map(|row| (track_list.clone(), row.playlist, row.playlist_item_id))
            .collect()
    };
    Ok(Arc::new(choices))
}

async fn resolve_track_list(
    pool: &sqlx::SqlitePool,
    track_list: TrackList,
) -> sqlx::Result<TrackList> {
    match track_list {
        TrackList::Albums(album_ids) => {
            let mut ids = Vec::new();
            for album_id in album_ids {
                ids.extend(
                    tracks()
                        .from_album(album_id)
                        .sort_asc(TrackColumn::TrackNumber)
                        .fetch_ids(pool)
                        .await?,
                );
            }
            Ok(TrackList::from_resolved_ids(ids))
        }
        TrackList::Artists(artist_ids) => {
            let mut ids = Vec::new();
            for artist_id in artist_ids {
                ids.extend(
                    tracks()
                        .from_artist(artist_id)
                        .sort_release(SortDirection::Ascending)
                        .fetch_ids(pool)
                        .await?,
                );
            }
            Ok(TrackList::from_resolved_ids(ids))
        }
        track_list => Ok(track_list),
    }
}

impl Render for AddToPlaylist {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show = self.show.clone();
        let palette = self.palette.clone();
        let show_read = *self.show.read(cx);

        if show_read {
            cx.update_entity(&palette, |palette, cx| {
                palette.focus(window, cx);
            });

            modal()
                .transparent()
                .child(div().w(px(550.0)).h(px(300.0)).child(palette.clone()))
                .on_exit(move |_, cx| {
                    show.update(cx, |show, cx| {
                        *show = false;
                        cx.update_entity(&palette, |palette, cx| {
                            palette.reset(cx);
                        });
                        cx.notify();
                    })
                })
                .into_any_element()
        } else {
            anchored().into_any_element()
        }
    }
}
