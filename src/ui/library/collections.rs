use std::sync::Arc;

use gpui::{App, AppContext, Entity, Global, SharedString};
use rustc_hash::FxHashMap;
use tracing::error;

use crate::{
    library::{
        db::{self, CollectionFilter},
        types::{
            Album, ArtistWithCounts, Track,
            table::{AlbumColumn, ArtistColumn, TrackColumn},
        },
    },
    ui::{
        app::Pool,
        components::table::table_data::TableData,
        library::{
            ViewSwitchMessage,
            filter::{FilterField, FilterState},
        },
        models::Models,
    },
};

/// The library view a collection filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CollectionKind {
    Albums,
    Artists,
    Tracks,
}

impl CollectionKind {
    /// The key of the table this kind of collection shows, as stored in the database.
    pub fn table_key(self) -> &'static str {
        match self {
            CollectionKind::Albums => <Album as TableData<AlbumColumn>>::get_table_key(),
            CollectionKind::Artists => {
                <ArtistWithCounts as TableData<ArtistColumn>>::get_table_key()
            }
            CollectionKind::Tracks => <Track as TableData<TrackColumn>>::get_table_key(),
        }
    }

    pub fn from_table_key(key: &str) -> Option<Self> {
        [
            CollectionKind::Albums,
            CollectionKind::Artists,
            CollectionKind::Tracks,
        ]
        .into_iter()
        .find(|kind| kind.table_key() == key)
    }

    pub fn filter_fields(self) -> &'static [FilterField] {
        match self {
            CollectionKind::Albums => <Album as TableData<AlbumColumn>>::filter_fields(),
            CollectionKind::Artists => {
                <ArtistWithCounts as TableData<ArtistColumn>>::filter_fields()
            }
            CollectionKind::Tracks => <Track as TableData<TrackColumn>>::filter_fields(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Collection {
    pub id: i64,
    pub name: SharedString,
    pub kind: CollectionKind,
    pub filter: CollectionFilter,
}

impl Collection {
    fn from_record(record: db::CollectionRecord) -> Option<Self> {
        let Some(kind) = CollectionKind::from_table_key(&record.view) else {
            error!(
                id = record.id,
                view = record.view,
                "collection has an unknown view"
            );
            return None;
        };
        Some(Self {
            id: record.id,
            name: record.name.into(),
            kind,
            filter: record.filter,
        })
    }
}

/// Every saved collection, loaded from the database.
#[derive(Default)]
pub struct Collections {
    items: Arc<Vec<Collection>>,
}

impl Collections {
    pub fn list(&self) -> &[Collection] {
        &self.items
    }

    pub fn get(&self, id: i64) -> Option<&Collection> {
        self.list().iter().find(|collection| collection.id == id)
    }
}

struct CollectionsGlobal {
    model: Entity<Collections>,
    /// Filter state of each opened collection, so unsaved edits survive navigation.
    states: FxHashMap<i64, Entity<FilterState>>,
}

impl Global for CollectionsGlobal {}

/// The shared collections model, loading it on first use.
pub fn collections(cx: &mut App) -> Entity<Collections> {
    if let Some(global) = cx.try_global::<CollectionsGlobal>() {
        return global.model.clone();
    }

    let model = cx.new(|_| Collections::default());
    cx.set_global(CollectionsGlobal {
        model: model.clone(),
        states: FxHashMap::default(),
    });
    reload_collections(cx);
    model
}

/// The collection with `id`, if the collections are loaded and it exists. Does not load them.
pub fn collection(cx: &App, id: i64) -> Option<Collection> {
    let global = cx.try_global::<CollectionsGlobal>()?;
    global.model.read(cx).get(id).cloned()
}

/// Reloads the collections from the database.
pub fn reload_collections(cx: &mut App) {
    let model = collections(cx);
    let pool = cx.global::<Pool>().0.clone();
    cx.spawn(async move |cx| {
        let task = crate::RUNTIME.spawn(async move { db::list_collections(&pool).await });
        let rows = match task.await {
            Ok(Ok(rows)) => rows,
            Ok(Err(err)) => {
                error!("could not load collections: {err}");
                Vec::new()
            }
            Err(err) => {
                error!("load collections task panicked: {err}");
                Vec::new()
            }
        };
        let items = rows
            .into_iter()
            .filter_map(Collection::from_record)
            .collect();
        model.update(cx, |model, cx| {
            model.items = Arc::new(items);
            cx.notify();
        });
    })
    .detach();
}

/// The filter state of `collection`, creating it from the saved filter on first use.
pub fn collection_filter_state(cx: &mut App, collection: &Collection) -> Entity<FilterState> {
    collections(cx);
    if let Some(state) = cx.global::<CollectionsGlobal>().states.get(&collection.id) {
        return state.clone();
    }

    let kind = collection.kind;
    let state = cx.new(|_| {
        FilterState::for_collection(
            kind.table_key(),
            kind.filter_fields(),
            collection.id,
            &collection.filter,
        )
    });
    cx.global_mut::<CollectionsGlobal>()
        .states
        .insert(collection.id, state.clone());
    state
}

/// Runs a database write, then `on_done` on success.
fn spawn_db<T, F>(
    cx: &mut App,
    what: &'static str,
    run: impl FnOnce(sqlx::SqlitePool) -> F,
    on_done: impl FnOnce(T, &mut App) + 'static,
) where
    T: Send + 'static,
    F: Future<Output = sqlx::Result<T>> + Send + 'static,
{
    let pool = cx.global::<Pool>().0.clone();
    let future = run(pool);
    cx.spawn(async move |cx| {
        let task = crate::RUNTIME.spawn(future);
        match task.await {
            Ok(Ok(value)) => cx.update(|cx| on_done(value, cx)),
            Ok(Err(err)) => error!("could not {what}: {err}"),
            Err(err) => error!("{what} task panicked: {err}"),
        }
    })
    .detach();
}

/// Saves a new collection, then runs `on_created` and opens it.
pub fn create_collection(
    cx: &mut App,
    name: String,
    kind: CollectionKind,
    filter: CollectionFilter,
    on_created: impl FnOnce(&mut App) + 'static,
) {
    spawn_db(
        cx,
        "create collection",
        move |pool| async move { db::create_collection(&pool, &name, kind.table_key(), &filter).await },
        |id, cx| {
            reload_collections(cx);
            on_created(cx);
            let switcher = cx.global::<Models>().switcher_model.clone();
            switcher.update(cx, |_, cx| cx.emit(ViewSwitchMessage::Collection(id)));
        },
    );
}

/// Replaces the saved filter of collection `id`.
pub fn save_collection_filter(cx: &mut App, id: i64, filter: CollectionFilter) {
    spawn_db(
        cx,
        "save collection",
        move |pool| async move { db::update_collection_filter(&pool, id, &filter).await },
        |_, cx| reload_collections(cx),
    );
}

pub fn rename_collection(cx: &mut App, id: i64, name: String) {
    spawn_db(
        cx,
        "rename collection",
        move |pool| async move { db::rename_collection(&pool, id, &name).await },
        |_, cx| reload_collections(cx),
    );
}

pub fn delete_collection(cx: &mut App, id: i64) {
    spawn_db(
        cx,
        "delete collection",
        move |pool| async move { db::delete_collection(&pool, id).await },
        move |_, cx| {
            cx.global_mut::<CollectionsGlobal>().states.remove(&id);
            reload_collections(cx);
            let switcher = cx.global::<Models>().switcher_model.clone();
            switcher.update(cx, |history, cx| {
                history.retain(|view| *view != ViewSwitchMessage::Collection(id));
                cx.emit(ViewSwitchMessage::Refresh);
                cx.notify();
            });
        },
    );
}
