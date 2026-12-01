use std::{
    hash::{Hash, Hasher},
    path::PathBuf,
    rc::Rc,
};

use cntp_i18n::tr;
use gpui::{prelude::FluentBuilder, *};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use crate::{
    library::{
        db::{playlists, tracks},
        types::Track,
    },
    playback::queue::QueueItemData,
    settings::SettingsGlobal,
    ui::{
        app::Pool,
        availability::is_track_path_available,
        components::{
            async_resource::AsyncResource,
            context::context,
            drag_drop::{DragPreview, TrackDragData, tracks_drag_label},
            icons::{
                CHEVRON_DOWN, CHEVRON_RIGHT, FILE, FOLDER, FOLDER_OPEN, FOLDER_SEARCH, MUSIC, PLAY,
                PLAYLIST_ADD, STAR, STAR_FILLED, icon,
            },
            managed_image::{ManagedImageKey, managed_image},
            menu::{menu, menu_item, menu_separator},
        },
        library::{
            add_to_playlist::AddToPlaylist,
            context_menus::track::TrackContextMenu,
            context_menus::{
                TrackContextMenuContext, add_n_to_queue_label, add_to_playlist_state,
                navigate_to_track_album_and_reveal, play_items_next, play_items_now,
                play_n_now_label, queue_items, track_show_in_file_manager_label,
            },
            files_view::{FilesView, FlatRow, TrackRef, file_context_menu::FileContextMenu},
        },
        models::{
            HasLikedState, LIKED_SONGS_PLAYLIST_ID, Models, PlaybackInfo, subscribe_liked_updates,
            toggle_like_by_id,
        },
        theme::Theme,
        util::reveal_path_for_file_manager,
    },
};

pub const ROW_HEIGHT: f32 = 32.0;
const ICON_SIZE: f32 = 14.0;
const ART_SIZE: f32 = 20.0;
type BatchLikedResource = Entity<AsyncResource<Vec<i64>, SmallVec<[(i64, i64); 32]>>>;

pub struct FileRowItem {
    index: usize,
    flat_row: FlatRow,
    files_view: Entity<FilesView>,
    full_track: Option<Rc<Track>>,
    _track_resource: Option<Entity<AsyncResource<i64, Option<Track>>>>,
    is_liked: Option<i64>,
    is_file_available: bool,
    show_add_to: Entity<bool>,
    add_to: Option<Entity<AddToPlaylist>>,
    batch_liked: Option<BatchLikedResource>,
}

fn path_hash(path: &PathBuf) -> usize {
    let mut h = FxHasher::default();
    path.hash(&mut h);
    h.finish() as usize
}

impl FileRowItem {
    pub fn new(
        cx: &mut App,
        flat_row: FlatRow,
        index: usize,
        files_view: Entity<FilesView>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            cx.observe(&files_view, |_, _, cx| cx.notify()).detach();

            let track_resource = flat_row.track.as_ref().map(|track| {
                let track_id = track.id;
                let pool = cx.global::<Pool>().0.clone();
                AsyncResource::new(cx, track_id, async move {
                    tracks()
                        .by_id(track_id)
                        .fetch_optional(&pool)
                        .await
                        .map_err(Into::into)
                })
            });
            if let Some(resource) = &track_resource {
                cx.observe(resource, |this: &mut FileRowItem, resource, cx| {
                    if let Some(track) = resource.read(cx).ready()
                        && this.flat_row.track.as_ref().map(|track| track.id)
                            == Some(*resource.read(cx).key())
                    {
                        this.full_track = track.clone().map(Rc::new);
                        cx.notify();
                    }
                })
                .detach();
            }
            let full_track = None;

            let is_liked = flat_row.track.as_ref().and_then(|t| t.liked);
            subscribe_liked_updates(cx, |this: &FileRowItem| {
                this.flat_row.track.as_ref().map(|t| t.id)
            });

            let availability = cx.global::<Models>().availability.clone();
            let is_file_available = is_track_path_available(cx, &flat_row.path);
            cx.observe(&availability, |this: &mut FileRowItem, _, cx| {
                this.is_file_available = is_track_path_available(cx, &this.flat_row.path);
                cx.notify();
            })
            .detach();

            if flat_row.is_audio {
                let current_track = cx.global::<PlaybackInfo>().current_track.clone();
                cx.observe(&current_track, |_, _, cx| cx.notify()).detach();
            }

            Self {
                index,
                flat_row,
                files_view,
                full_track,
                _track_resource: track_resource,
                is_liked,
                is_file_available,
                show_add_to: cx.new(|_| false),
                add_to: None,
                batch_liked: None,
            }
        })
    }

    fn render_batch_menu(
        &self,
        audio_items: Vec<(PathBuf, Option<TrackRef>)>,
        track_ids: Vec<i64>,
        liked_ids: Option<SmallVec<[(i64, i64); 32]>>,
        path_for_reveal: PathBuf,
        is_available: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let any_liked = liked_ids.as_ref().is_some_and(|ids| !ids.is_empty());
        let count = audio_items.len();

        let audio_items = Rc::new(audio_items);

        menu()
            .item(menu_item(
                "files_multi_play",
                Some(PLAY),
                play_n_now_label(count),
                {
                    let audio_items = audio_items.clone();
                    move |_, _, cx| {
                        let data = batch_queue_items(cx, &audio_items);
                        play_items_now(cx, data);
                    }
                },
            ))
            .item(menu_item(
                "files_multi_play_next",
                None::<SharedString>,
                tr!("PLAY_NEXT"),
                {
                    let audio_items = audio_items.clone();
                    move |_, _, cx| {
                        let data = batch_queue_items(cx, &audio_items);
                        play_items_next(cx, data);
                    }
                },
            ))
            .item(menu_item(
                "files_multi_queue",
                None::<SharedString>,
                add_n_to_queue_label(count),
                {
                    let audio_items = audio_items.clone();
                    move |_, _, cx| {
                        let data = batch_queue_items(cx, &audio_items);
                        queue_items(cx, data);
                    }
                },
            ))
            .when(!track_ids.is_empty(), |m| {
                let entity_for_add = cx.entity();
                let show_add_to = self.show_add_to.clone();
                let track_ids = Rc::new(track_ids);
                let like_ids = track_ids.clone();
                m.item(menu_separator())
                    .item(menu_item(
                        "files_multi_add_to_playlist",
                        Some(PLAYLIST_ADD),
                        tr!("ADD_TO_PLAYLIST"),
                        {
                            let track_ids = track_ids.clone();
                            move |_, _, cx| {
                                entity_for_add.update(cx, |item, cx| {
                                    match &item.add_to {
                                        Some(add_to) => {
                                            add_to.read(cx).set_track_ids((*track_ids).clone())
                                        }
                                        None => {
                                            item.add_to = Some(AddToPlaylist::new(
                                                cx,
                                                item.show_add_to.clone(),
                                                (*track_ids).clone(),
                                            ));
                                        }
                                    }
                                    cx.notify();
                                });
                                show_add_to.write(cx, true);
                            }
                        },
                    ))
                    .when_some(liked_ids, |m, liked_ids| {
                        m.item(menu_item(
                            "files_multi_like",
                            Some(if any_liked { STAR_FILLED } else { STAR }),
                            if any_liked {
                                tr!("UNLIKE")
                            } else {
                                tr!("LIKE")
                            },
                            move |_, _, cx| {
                                if any_liked {
                                    for &(id, item_id) in &liked_ids {
                                        toggle_like_by_id(id, Some(item_id), cx);
                                    }
                                } else {
                                    for &id in like_ids.iter() {
                                        toggle_like_by_id(id, None, cx);
                                    }
                                }
                            },
                        ))
                    })
            })
            .item(menu_separator())
            .item(
                menu_item(
                    "files_multi_show_in_file_manager",
                    Some(FOLDER_SEARCH),
                    track_show_in_file_manager_label(),
                    move |_, _, cx| reveal_path_for_file_manager(path_for_reveal.as_path(), cx),
                )
                .disabled(!is_available),
            )
            .into_any_element()
    }
}

fn batch_queue_items(cx: &mut App, items: &[(PathBuf, Option<TrackRef>)]) -> Vec<QueueItemData> {
    let mut data = Vec::with_capacity(items.len());
    for (path, track) in items {
        if is_track_path_available(cx, path) {
            data.push(QueueItemData::new(
                cx,
                path.clone(),
                track.as_ref().map(|track| track.id),
                track.as_ref().and_then(|track| track.album_id),
            ));
        }
    }
    data
}

impl HasLikedState for FileRowItem {
    fn is_liked(&self) -> Option<i64> {
        self.is_liked
    }

    fn set_liked(&mut self, item_id: Option<i64>) {
        self.is_liked = item_id;
    }
}

impl Render for FileRowItem {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let path = Rc::new(self.flat_row.path.clone());
        let name = self.flat_row.name.clone();
        let depth = self.flat_row.depth;
        let is_dir = self.flat_row.is_dir;
        let is_audio = self.flat_row.is_audio;
        let expanded = self.flat_row.expanded;
        let loading = self.flat_row.loading;
        let has_children = self.flat_row.has_children;
        let track_ref = self.flat_row.track.clone();

        let files_view = self.files_view.clone();
        let is_selected = self.files_view.read(cx).selection_contains(path.as_path());

        let is_current = is_audio
            && cx
                .global::<PlaybackInfo>()
                .current_track
                .read(cx)
                .as_ref()
                .is_some_and(|current| current == path.as_ref());

        let theme = cx.global::<Theme>();
        let bg = if is_selected {
            theme.list_item_selected_for(self.index)
        } else if is_current {
            theme.list_item_current
        } else if self.index % 2 == 1 {
            theme.list_item_alternate
        } else {
            theme.list_item
        };
        let text_color = theme.text;
        let guide_color = theme.border_color;
        let icon_color = theme.text_secondary;
        let hover_bg = theme.list_item_hover;
        let active_bg = theme.list_item_active;

        let two_column = cx
            .global::<SettingsGlobal>()
            .model
            .read(cx)
            .interface
            .two_column_library;

        let hash_id = path_hash(path.as_ref());
        let context_id: SharedString = SharedString::from(format!("fctx:{hash_id}"));

        let batch_items = {
            let fv = self.files_view.read(cx);
            if is_selected && fv.is_multi() {
                Some(fv.selected_batch_items())
            } else {
                None
            }
        };
        let batch_track_ids = batch_items.as_ref().map(|(_, track_ids)| track_ids.clone());
        let batch_liked = batch_track_ids.as_ref().and_then(|track_ids| {
            self.batch_liked
                .as_ref()
                .filter(|resource| resource.read(cx).key() == track_ids)
                .and_then(|resource| resource.read(cx).ready().cloned())
        });

        let (context_element, add_to_element): (AnyElement, Option<AnyElement>) =
            if let Some((audio_items, track_ids)) =
                batch_items.filter(|(items, _)| !items.is_empty())
            {
                let menu = self.render_batch_menu(
                    audio_items,
                    track_ids,
                    batch_liked,
                    (*path).clone(),
                    self.is_file_available,
                    cx,
                );
                (menu, self.add_to.clone().map(|a| a.into_any_element()))
            } else if let Some(track) = &self.full_track {
                let (show_add_to, add_to) =
                    add_to_playlist_state("files-track-menu", track.id, window, cx);
                let is_liked = self.is_liked;
                let is_available = self.is_file_available;

                let path = path.clone();
                let files_view = files_view.clone();
                let play_from_here = Rc::new(move |cx: &mut App, _: &Track| {
                    files_view.update(cx, |view, cx| {
                        view.play_folder((*path).clone(), cx);
                    });
                });

                let menu = TrackContextMenu::new(
                    track.clone(),
                    is_available,
                    is_liked,
                    TrackContextMenuContext {
                        show_go_to_album: track.album_id.is_some(),
                        show_go_to_artist: true,
                        play_from_here: Some(play_from_here),
                    },
                    None,
                    show_add_to,
                )
                .into_any_element();

                (menu, Some(add_to.into_any_element()))
            } else {
                let menu = FileContextMenu::new(
                    (*path).clone(),
                    is_dir,
                    is_audio,
                    self.is_file_available,
                    files_view.clone(),
                )
                .into_any_element();
                (menu, None)
            };

        // Audio files can be dragged into the queue or (if they're in the library) a playlist,
        // carrying the whole selection when this row is part of a multi-selection.
        let drag = (is_audio && !is_dir).then(|| {
            let display_name: SharedString = self
                .full_track
                .as_ref()
                .map(|track| track.title.clone().into())
                .unwrap_or_else(|| name.clone());
            let mut drag_data = match &track_ref {
                Some(track) => TrackDragData::from_track(
                    track.id,
                    track.album_id,
                    (*path).clone(),
                    display_name.clone(),
                ),
                None => TrackDragData::new((*path).clone(), display_name.clone()),
            };
            let mut label = display_name;
            if let Some(track_ids) = batch_track_ids.as_ref().filter(|ids| ids.len() > 1) {
                label = tracks_drag_label(track_ids.len());
                drag_data = drag_data.with_track_ids(track_ids.clone());
            }
            (drag_data, label)
        });

        let click_path = path.clone();
        let click_files_view = files_view.clone();
        let track_ref_for_click = track_ref.clone();

        let row_content = div()
            .id(hash_id)
            .px(px(4.0))
            .flex()
            .items_center()
            .w_full()
            .h(px(ROW_HEIGHT))
            .bg(bg)
            .cursor_pointer()
            .hover(|s| s.bg(hover_bg))
            .active(|s| s.bg(active_bg))
            .children((0..depth).map(|_| {
                div()
                    .flex_shrink_0()
                    .w(px(8.0))
                    .h_full()
                    .border_l_1()
                    .border_color(guide_color)
                    .ml(px(12.0))
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .ml(px(8.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(is_dir && has_children, |d| {
                        d.child(
                            icon(if expanded {
                                CHEVRON_DOWN
                            } else {
                                CHEVRON_RIGHT
                            })
                            .size(px(11.0))
                            .text_color(icon_color)
                            .when(loading, |i| i.opacity(0.5)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(ART_SIZE))
                    .h(px(ART_SIZE))
                    .ml(px(4.0))
                    .mr(px(if track_ref.is_some() { 9.0 } else { 6.0 }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if let Some(t) = &track_ref {
                        if let Some(album_id) = t.album_id {
                            managed_image(("file-art", hash_id), ManagedImageKey::Album(album_id))
                                .w_full()
                                .h_full()
                                .thumb()
                                .rounded(px(3.0))
                                .into_any_element()
                        } else {
                            icon(MUSIC)
                                .size(px(ICON_SIZE))
                                .text_color(icon_color)
                                .into_any_element()
                        }
                    } else if is_dir {
                        icon(if expanded { FOLDER_OPEN } else { FOLDER })
                            .size(px(ICON_SIZE))
                            .text_color(icon_color)
                            .into_any_element()
                    } else if is_audio {
                        icon(MUSIC)
                            .size(px(ICON_SIZE))
                            .text_color(icon_color)
                            .into_any_element()
                    } else {
                        icon(FILE)
                            .size(px(ICON_SIZE))
                            .text_color(icon_color)
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .flex_grow(1.0)
                    .text_ellipsis()
                    .overflow_hidden()
                    .text_color(text_color)
                    .text_sm()
                    .child(name),
            )
            .pr(px(8.0))
            .when_some(drag, |row, (drag_data, label)| {
                row.on_drag(drag_data, move |_, _, _, cx| {
                    DragPreview::new(cx, label.clone())
                })
            })
            .on_click(move |ev: &ClickEvent, _win, cx| {
                let modifiers = ev.modifiers();
                let ctrl = modifiers.control || modifiers.platform;

                if ev.click_count() >= 2 && !is_dir {
                    click_files_view.update(cx, |view, cx| {
                        view.play_folder((*click_path).clone(), cx);
                    });
                } else if ctrl {
                    click_files_view.update(cx, |view, cx| {
                        view.toggle_selection((*click_path).clone(), cx)
                    });
                } else if modifiers.shift {
                    click_files_view
                        .update(cx, |view, cx| view.select_range((*click_path).clone(), cx));
                } else {
                    click_files_view.update(cx, |view, cx| {
                        if is_dir {
                            view.toggle((*click_path).clone(), cx);
                        }
                        view.select((*click_path).clone(), cx);
                    });

                    if !is_dir && two_column && track_ref_for_click.is_some() {
                        let pool = cx.global::<Pool>().0.clone();
                        let requested_path = (*click_path).clone();
                        cx.spawn(async move |cx| {
                            let query_path = requested_path.clone();
                            let request = crate::RUNTIME.spawn(async move {
                                tracks().at_path(&query_path).fetch_optional(&pool).await
                            });
                            let Ok(Ok(Some(track))) = request.await else {
                                return;
                            };
                            if track.location == requested_path {
                                cx.update(|cx| navigate_to_track_album_and_reveal(cx, &track));
                            }
                        })
                        .detach();
                    }
                }
            })
            .on_aux_click({
                let fv = files_view.clone();
                let path = path.clone();
                move |ev: &ClickEvent, _, cx| {
                    if ev.is_right_click() && !fv.read(cx).selection_contains(path.as_path()) {
                        fv.update(cx, |view, cx| view.select((*path).clone(), cx));
                    }
                }
            });

        let ctx = context(context_id)
            .w_full()
            .with(row_content)
            .when_some(batch_track_ids, |context, track_ids| {
                let entity = cx.entity();
                context.on_open(move |_, cx| {
                    entity.update(cx, |item, cx| {
                        let pool = cx.global::<Pool>().0.clone();
                        let ids_for_load = track_ids.clone();
                        let future = async move {
                            Ok(playlists()
                                .by_id(LIKED_SONGS_PLAYLIST_ID)
                                .playlist_items(ids_for_load)
                                .fetch_rows(&pool)
                                .await?
                                .into_iter()
                                .map(|item| (item.track_id, item.playlist_item_id))
                                .collect::<SmallVec<[(i64, i64); 32]>>())
                        };
                        if let Some(resource) = &item.batch_liked {
                            resource.update(cx, |resource, cx| {
                                resource.load(cx, track_ids.clone(), future);
                            });
                        } else {
                            let resource = AsyncResource::new(cx, track_ids.clone(), future);
                            cx.observe(&resource, |_, _, cx| cx.notify()).detach();
                            item.batch_liked = Some(resource);
                        }
                        cx.notify();
                    });
                })
            })
            .child(context_element);

        div().w_full().child(if let Some(add_to) = add_to_element {
            ctx.child(add_to).into_any_element()
        } else {
            ctx.into_any_element()
        })
    }
}
