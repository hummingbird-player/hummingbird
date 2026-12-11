use std::{collections::HashMap, path::PathBuf, sync::Arc};

use chrono::{DateTime, NaiveDate, Utc};
use cntp_i18n::{Date, I18N_MANAGER, ListFunction, StringModifier, tr};
use gpui::{App, SharedString};
use indexmap::IndexMap;
use rustc_hash::FxBuildHasher;

use super::{
    Album, ArtistWithCounts, DATE_PRECISION_FULL_DATE, DATE_PRECISION_YEAR,
    DATE_PRECISION_YEAR_MONTH, DBString, Genre, Track,
};
pub use crate::library::db::{AlbumColumn, ArtistColumn, TrackColumn};
use crate::{
    library::db::{LibraryFilter, SortDirection, albums, artists, tracks},
    media::numbering::{NumberDisplayMode, format_track_table_position},
    settings::storage::TableSettings,
    ui::{
        availability::{is_track_available, snapshot},
        components::{
            drag_drop::{AlbumDragData, TrackDragData, albums_drag_label, tracks_drag_label},
            managed_image::ManagedImageKey,
            table::table_data::{
                Column, GridContext, TableData, TableDragData, TableFuture, TableSort,
            },
        },
        library::{
            context_menus::{
                AlbumContextMenuContext, TrackContextMenuContext, album_menu_for_table,
                artist_menu_for_table, play_album_next, play_artist_next, play_track_next,
                selection::{multi_album_menu, multi_artist_menu, multi_track_menu},
                track_menu_for_table,
            },
            filter::FilterField,
        },
        models::LIKED_SONGS_PLAYLIST_ID,
        util::{DurationPadding, format_duration},
    },
};

#[derive(Clone, Default)]
pub struct AlbumTableState {
    genres: Option<SharedString>,
    track_locations: Vec<PathBuf>,
    track_count: Option<i64>,
    length: Option<i64>,
}

#[derive(Clone, Default)]
pub struct TrackTableState {
    genres: Option<SharedString>,
    album_title: Option<DBString>,
    album_artist_display_override: Option<DBString>,
    album_number_display_mode: NumberDisplayMode,
    playlist_item_id: Option<i64>,
}

#[derive(Clone, Default)]
pub struct ArtistTableState {
    track_locations: Vec<PathBuf>,
}

fn has_available_location(cx: &mut App, locations: &[PathBuf]) -> bool {
    let availability = snapshot(cx);
    locations
        .iter()
        .any(|location| availability.is_track_path_available(location))
}

fn parse_album_release_date(release_date: &DBString) -> Option<DateTime<Utc>> {
    let date = NaiveDate::parse_from_str(release_date.0.as_ref(), "%Y-%m-%d").ok()?;
    Some(DateTime::from_naive_utc_and_offset(
        date.and_hms_opt(0, 0, 0)?,
        Utc,
    ))
}

fn album_release_date_format(precision: i32) -> Option<(&'static str, &'static str)> {
    match precision {
        DATE_PRECISION_YEAR => Some(("Y", "medium")),
        DATE_PRECISION_YEAR_MONTH => Some(("YM", "medium")),
        DATE_PRECISION_FULL_DATE => Some(("YMD", "medium")),
        _ => None,
    }
}

fn format_album_release_date_with(
    release_date: Option<&DBString>,
    format: &'static str,
    length: &'static str,
) -> Option<SharedString> {
    let release_date = parse_album_release_date(release_date?)?;
    let format_var = (None, format);
    let length_var = (Some("length"), length);
    let variables = [&format_var, &length_var];
    let locale = &I18N_MANAGER.read().unwrap().locale;
    Some(Date.transform(locale, &release_date, &variables).into())
}

fn format_album_release_date(
    release_date: Option<&DBString>,
    date_precision: Option<i32>,
) -> Option<SharedString> {
    let (format, length) = album_release_date_format(date_precision?)?;
    format_album_release_date_with(release_date, format, length)
}

fn format_genres(genres: &[Genre]) -> Option<SharedString> {
    if genres.is_empty() {
        return None;
    }

    let genres: Vec<String> = genres
        .iter()
        .map(|genre| genre.name.0.to_string())
        .collect();
    let manager = I18N_MANAGER.read().unwrap();
    Some(
        manager
            .locale
            .build_list(&genres)
            .with_list_function(ListFunction::Unit)
            .build()
            .into(),
    )
}

pub fn migrate_legacy_table_settings(settings: &mut HashMap<String, TableSettings>) {
    for (key, mut entry) in std::mem::take(settings) {
        let table_key = migrate_legacy_table_entry::<Album, AlbumColumn>(&key, &mut entry)
            .or_else(|| migrate_legacy_table_entry::<Track, TrackColumn>(&key, &mut entry))
            .or_else(|| {
                migrate_legacy_table_entry::<ArtistWithCounts, ArtistColumn>(&key, &mut entry)
            });

        match table_key {
            Some(table_key) => {
                settings.insert(table_key.to_owned(), entry);
            }
            None => {
                settings.insert(key, entry);
            }
        }
    }
}

/// Migrates tables away from locale-dependent configuration keys.
fn migrate_legacy_table_entry<T, C>(key: &str, entry: &mut TableSettings) -> Option<&'static str>
where
    T: TableData<C>,
    C: Column,
{
    let table_key = T::get_table_key();
    if key != table_key && T::get_table_name() != key {
        return None;
    }

    let resolve = |name: &str| -> Option<String> {
        C::from_ident(name)
            .map(|column| column.ident().to_owned())
            .or_else(|| {
                T::available_columns()
                    .keys()
                    .copied()
                    .find(|column| column.get_column_name() == name)
                    .map(|column| column.ident().to_owned())
            })
    };

    let column_widths = entry
        .column_widths
        .iter()
        .filter_map(|(name, width)| resolve(name).map(|ident| (ident, *width)))
        .collect::<HashMap<String, f32>>();
    let column_order = entry
        .column_order
        .iter()
        .filter_map(|name| resolve(name))
        .collect::<Vec<String>>();
    let sort = entry.sort.take().and_then(|mut sort| {
        resolve(&sort.column).map(|ident| {
            sort.column = ident;
            sort
        })
    });

    *entry = TableSettings {
        column_widths,
        column_order,
        sort,
        ..std::mem::take(entry)
    };

    Some(table_key)
}

impl Column for AlbumColumn {
    fn get_column_name(&self) -> SharedString {
        match self {
            AlbumColumn::Title => tr!("COLUMN_TITLE", "Title").into(),
            AlbumColumn::Artist => tr!("COLUMN_ARTIST", "Artist").into(),
            AlbumColumn::Genres => tr!("COLUMN_GENRES", "Genres").into(),
            AlbumColumn::ReleaseDate => tr!("COLUMN_DATE", "Date").into(),
            AlbumColumn::Label => tr!("COLUMN_LABEL", "Label").into(),
            AlbumColumn::CatalogNumber => tr!("COLUMN_CATALOG_NUMBER", "Catalog Number").into(),
            AlbumColumn::TrackCount => tr!("COLUMN_TRACK_COUNT", "Track Count").into(),
            AlbumColumn::Length => tr!("COLUMN_LENGTH", "Length").into(),
        }
    }

    fn ident(&self) -> &'static str {
        match self {
            AlbumColumn::Title => "title",
            AlbumColumn::Artist => "artist",
            AlbumColumn::Genres => "genres",
            AlbumColumn::ReleaseDate => "release_date",
            AlbumColumn::Label => "label",
            AlbumColumn::CatalogNumber => "catalog_number",
            AlbumColumn::TrackCount => "track_count",
            AlbumColumn::Length => "length",
        }
    }

    fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident {
            "title" => AlbumColumn::Title,
            "artist" => AlbumColumn::Artist,
            "genres" => AlbumColumn::Genres,
            "release_date" => AlbumColumn::ReleaseDate,
            "label" => AlbumColumn::Label,
            "catalog_number" => AlbumColumn::CatalogNumber,
            "track_count" => AlbumColumn::TrackCount,
            "length" => AlbumColumn::Length,
            _ => return None,
        })
    }

    fn is_hideable(&self) -> bool {
        !matches!(self, AlbumColumn::Title)
    }

    fn is_primary(&self) -> bool {
        matches!(self, AlbumColumn::Title)
    }
}

impl TableData<AlbumColumn> for Album {
    type Identifier = u32;
    type ContextMenuContext = AlbumContextMenuContext;
    type RowState = AlbumTableState;

    fn get_table_name() -> SharedString {
        tr!("TABLE_ALBUMS", "Albums").into()
    }

    fn get_table_key() -> &'static str {
        "albums"
    }

    fn filter_fields() -> &'static [FilterField] {
        &[
            FilterField::Text,
            FilterField::Artists,
            FilterField::Genres,
            FilterField::Year,
            FilterField::AlbumLength,
            FilterField::AlbumTrackCount,
            FilterField::Playlists,
        ]
    }

    fn load_rows(
        pool: sqlx::SqlitePool,
        sort: Option<TableSort<AlbumColumn>>,
        filter: LibraryFilter,
    ) -> TableFuture<Vec<Self::Identifier>> {
        let sort = sort.unwrap_or(TableSort {
            column: AlbumColumn::Artist,
            direction: SortDirection::Ascending,
        });
        Box::pin(async move {
            Ok(albums()
                .filtered(filter)
                .sort(sort.column, sort.direction)
                .fetch_ids(&pool)
                .await?
                .into_iter()
                .map(|id| id as u32)
                .collect())
        })
    }

    fn load_row(
        pool: sqlx::SqlitePool,
        id: Self::Identifier,
        visible_columns: Vec<AlbumColumn>,
    ) -> TableFuture<Option<(Arc<Self>, Self::RowState)>> {
        Box::pin(async move {
            let query = albums()
                .by_id(id as i64)
                .with_relations()
                .with_track_locations(true)
                .with_genres(visible_columns.contains(&AlbumColumn::Genres))
                .with_track_count(visible_columns.contains(&AlbumColumn::TrackCount))
                .with_length(visible_columns.contains(&AlbumColumn::Length));

            let Some(row) = query.fetch_optional_row(&pool).await? else {
                return Ok(None);
            };

            Ok(Some((
                Arc::new(row.album),
                AlbumTableState {
                    genres: format_genres(&row.genres),
                    track_locations: row.track_locations,
                    track_count: row.track_count,
                    length: row.length,
                },
            )))
        })
    }

    fn get_column(
        &self,
        _cx: &mut App,
        column: AlbumColumn,
        row_state: &Self::RowState,
    ) -> Option<SharedString> {
        match column {
            AlbumColumn::Title => Some(self.title.0.clone()),
            AlbumColumn::Artist => self.artist_display_override.as_ref().map(|v| v.0.clone()),
            AlbumColumn::Genres => row_state.genres.clone(),
            AlbumColumn::ReleaseDate => {
                format_album_release_date(self.release_date.as_ref(), self.date_precision)
            }
            AlbumColumn::Label => self.label.as_ref().map(|v| v.0.clone()),
            AlbumColumn::CatalogNumber => self.catalog_number.as_ref().map(|v| v.0.clone()),
            AlbumColumn::TrackCount => row_state
                .track_count
                .map(|v| v.to_string())
                .map(SharedString::from),
            AlbumColumn::Length => row_state
                .length
                .map(|v| format_duration(v, DurationPadding::Hours))
                .map(SharedString::from),
        }
    }

    fn get_full_image_key(&self) -> Option<ManagedImageKey> {
        Some(ManagedImageKey::Album(self.id))
    }

    fn has_images() -> bool {
        true
    }

    fn get_table_id(&self) -> Self::Identifier {
        self.id as u32
    }

    fn available_columns() -> IndexMap<AlbumColumn, f32, FxBuildHasher> {
        let s = FxBuildHasher;
        let mut columns: IndexMap<AlbumColumn, f32, FxBuildHasher> = IndexMap::with_hasher(s);
        columns.insert(AlbumColumn::Title, 300.0);
        columns.insert(AlbumColumn::Artist, 200.0);
        columns.insert(AlbumColumn::Genres, 200.0);
        columns.insert(AlbumColumn::ReleaseDate, 125.0);
        columns.insert(AlbumColumn::Label, 150.0);
        // length is weird because the image column is 47.0
        columns.insert(AlbumColumn::CatalogNumber, 178.0);
        columns.insert(AlbumColumn::TrackCount, 100.0);
        columns.insert(AlbumColumn::Length, 100.0);
        columns
    }

    fn default_columns() -> IndexMap<AlbumColumn, f32, FxBuildHasher> {
        let mut columns = Self::available_columns();
        columns.shift_remove(&AlbumColumn::Genres);
        columns
    }

    fn get_drag_data(&self) -> Option<TableDragData> {
        Some(TableDragData::Album(AlbumDragData::new(
            self.id,
            self.title.0.clone(),
        )))
    }

    fn get_multi_drag_data(&self, ids: &[Self::Identifier]) -> Option<TableDragData> {
        Some(TableDragData::Album(
            AlbumDragData::new(self.id, albums_drag_label(ids.len()))
                .with_album_ids(ids.iter().map(|&id| id as i64).collect()),
        ))
    }

    fn get_multi_context_menu(
        ids: Vec<Self::Identifier>,
        window: &mut gpui::Window,
        cx: &mut App,
        _context: &Self::ContextMenuContext,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        let (menu, overlay) =
            multi_album_menu(ids.into_iter().map(i64::from).collect(), window, cx);
        Some((menu, Some(overlay)))
    }

    fn get_context_menu(
        &self,
        window: &mut gpui::Window,
        cx: &mut App,
        context: &Self::ContextMenuContext,
        _grid_context: GridContext,
        row_state: &Self::RowState,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        Some(album_menu_for_table(
            self,
            context,
            has_available_location(cx, &row_state.track_locations),
            window,
            cx,
        ))
    }

    fn handle_middle_mouse(
        &self,
        _window: &mut gpui::Window,
        cx: &mut App,
        _grid_context: GridContext,
    ) {
        play_album_next(cx, self);
    }

    fn supports_grid_view() -> bool {
        true
    }

    fn get_grid_content(&self, _cx: &mut App) -> Option<(SharedString, Option<SharedString>)> {
        let title = self.title.0.clone();
        let artist = self.artist_display_override.as_ref().map(|v| v.0.clone());
        Some((title, artist))
    }

    fn get_grid_content_for(
        &self,
        _cx: &mut App,
        context: GridContext,
    ) -> Option<(SharedString, Option<SharedString>)> {
        let title = self.title.0.clone();

        let artist_part: Option<String> = match context {
            GridContext::Table => self
                .artist_display_override
                .as_ref()
                .map(|v| v.0.to_string()),
            GridContext::Standalone => None,
        };

        let secondary = match artist_part {
            Some(artist) => {
                format_album_release_date_with(self.release_date.as_ref(), "Y", "medium")
                    .map(|year| format!("{artist} • {year}").into())
                    .or(Some(SharedString::from(artist)))
            }
            None => format_album_release_date(self.release_date.as_ref(), self.date_precision),
        };

        Some((title, secondary))
    }

    fn is_available(&self, cx: &mut App, row_state: &Self::RowState) -> bool {
        has_available_location(cx, &row_state.track_locations)
    }

    fn default_sort() -> Option<TableSort<AlbumColumn>> {
        Some(TableSort {
            column: AlbumColumn::Artist,
            direction: SortDirection::Ascending,
        })
    }
}

impl Column for TrackColumn {
    fn get_column_name(&self) -> SharedString {
        match self {
            TrackColumn::TrackNumber => tr!("TRACK_NUMBER", "#").into(),
            TrackColumn::Title => tr!("COLUMN_TITLE").into(),
            TrackColumn::Album => tr!("COLUMN_ALBUM", "Album").into(),
            TrackColumn::Artist => tr!("COLUMN_ARTIST").into(),
            TrackColumn::Genres => tr!("COLUMN_GENRES").into(),
            TrackColumn::Length => tr!("COLUMN_LENGTH").into(),
        }
    }

    fn ident(&self) -> &'static str {
        match self {
            TrackColumn::TrackNumber => "track_number",
            TrackColumn::Title => "title",
            TrackColumn::Album => "album",
            TrackColumn::Artist => "artist",
            TrackColumn::Genres => "genres",
            TrackColumn::Length => "length",
        }
    }

    fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident {
            "track_number" => TrackColumn::TrackNumber,
            "title" => TrackColumn::Title,
            "album" => TrackColumn::Album,
            "artist" => TrackColumn::Artist,
            "genres" => TrackColumn::Genres,
            "length" => TrackColumn::Length,
            _ => return None,
        })
    }

    fn is_hideable(&self) -> bool {
        !matches!(self, TrackColumn::Title)
    }

    fn is_primary(&self) -> bool {
        matches!(self, TrackColumn::Title)
    }
}

impl TableData<TrackColumn> for Track {
    type Identifier = i64;
    type ContextMenuContext = TrackContextMenuContext;
    type RowState = TrackTableState;

    fn get_table_name() -> SharedString {
        tr!("TABLE_TRACKS", "Tracks").into()
    }

    fn get_table_key() -> &'static str {
        "tracks"
    }

    fn filter_fields() -> &'static [FilterField] {
        &[
            FilterField::Text,
            FilterField::Artists,
            FilterField::Albums,
            FilterField::Genres,
            FilterField::Year,
            FilterField::TrackLength,
            FilterField::Playlists,
        ]
    }

    fn load_rows(
        pool: sqlx::SqlitePool,
        sort: Option<TableSort<TrackColumn>>,
        filter: LibraryFilter,
    ) -> TableFuture<Vec<Self::Identifier>> {
        let sort = sort.unwrap_or(TableSort {
            column: TrackColumn::Artist,
            direction: SortDirection::Ascending,
        });
        Box::pin(async move {
            Ok(tracks()
                .filtered(filter)
                .sort(sort.column, sort.direction)
                .fetch_ids(&pool)
                .await?)
        })
    }

    fn load_row(
        pool: sqlx::SqlitePool,
        id: Self::Identifier,
        visible_columns: Vec<TrackColumn>,
    ) -> TableFuture<Option<(Arc<Self>, Self::RowState)>> {
        let include_genres = visible_columns.contains(&TrackColumn::Genres);
        Box::pin(async move {
            let query = tracks()
                .by_id(id)
                .for_display()
                .with_playlist_item(LIKED_SONGS_PLAYLIST_ID);
            let query = if include_genres {
                query.with_genres()
            } else {
                query
            };
            let Some(row) = query.fetch_optional_row(&pool).await? else {
                return Ok(None);
            };

            Ok(Some((
                Arc::new(row.track),
                TrackTableState {
                    genres: format_genres(&row.genres),
                    album_title: row.album_title,
                    album_artist_display_override: row.album_artist_display_override,
                    album_number_display_mode: row.album_number_display_mode.unwrap_or_default(),
                    playlist_item_id: row.playlist_item_id,
                },
            )))
        })
    }

    fn get_column(
        &self,
        _cx: &mut App,
        column: TrackColumn,
        row_state: &Self::RowState,
    ) -> Option<SharedString> {
        match column {
            TrackColumn::TrackNumber => format_track_table_position(
                row_state.album_number_display_mode,
                self.disc_number,
                self.track_number,
                self.track_section,
            )
            .map(SharedString::from),
            TrackColumn::Title => Some(self.title.0.clone()),
            TrackColumn::Album => row_state.album_title.as_ref().map(|title| title.0.clone()),
            TrackColumn::Artist => {
                if let Some(artist) = &self.artist_names {
                    Some(artist.0.clone())
                } else {
                    row_state
                        .album_artist_display_override
                        .as_ref()
                        .map(|artist| artist.0.clone())
                }
            }
            TrackColumn::Genres => row_state.genres.clone(),
            TrackColumn::Length => {
                Some(format_duration(self.duration, DurationPadding::Minutes).into())
            }
        }
    }

    fn get_full_image_key(&self) -> Option<ManagedImageKey> {
        Some(ManagedImageKey::Track(self.id))
    }

    fn has_images() -> bool {
        true
    }

    fn get_table_id(&self) -> Self::Identifier {
        self.id
    }

    fn available_columns() -> IndexMap<TrackColumn, f32, FxBuildHasher> {
        let s = FxBuildHasher;
        let mut columns: IndexMap<TrackColumn, f32, FxBuildHasher> = IndexMap::with_hasher(s);
        columns.insert(TrackColumn::TrackNumber, 75.0);
        columns.insert(TrackColumn::Title, 350.0);
        columns.insert(TrackColumn::Album, 250.0);
        columns.insert(TrackColumn::Artist, 225.0);
        columns.insert(TrackColumn::Genres, 225.0);
        columns.insert(TrackColumn::Length, 100.0);
        columns
    }

    fn default_columns() -> IndexMap<TrackColumn, f32, FxBuildHasher> {
        let mut columns = Self::available_columns();
        columns.shift_remove(&TrackColumn::Genres);
        columns
    }

    fn get_drag_data(&self) -> Option<TableDragData> {
        Some(TableDragData::Track(TrackDragData::from_track(
            self.id,
            self.album_id,
            self.location.clone(),
            self.title.0.clone(),
        )))
    }

    fn get_multi_drag_data(&self, ids: &[Self::Identifier]) -> Option<TableDragData> {
        Some(TableDragData::Track(
            TrackDragData::from_track(
                self.id,
                self.album_id,
                self.location.clone(),
                tracks_drag_label(ids.len()),
            )
            .with_track_ids(ids.to_vec()),
        ))
    }

    fn get_multi_context_menu(
        ids: Vec<Self::Identifier>,
        window: &mut gpui::Window,
        cx: &mut App,
        _context: &Self::ContextMenuContext,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        let (menu, overlay) = multi_track_menu(ids, None, window, cx);
        Some((menu, Some(overlay)))
    }

    fn is_available(&self, cx: &mut App, _row_state: &Self::RowState) -> bool {
        is_track_available(cx, self)
    }

    fn get_context_menu(
        &self,
        window: &mut gpui::Window,
        cx: &mut App,
        context: &Self::ContextMenuContext,
        _grid_context: GridContext,
        row_state: &Self::RowState,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        Some(track_menu_for_table(
            self,
            is_track_available(cx, self),
            row_state.playlist_item_id,
            context,
            window,
            cx,
        ))
    }

    fn handle_middle_mouse(
        &self,
        _window: &mut gpui::Window,
        cx: &mut App,
        _grid_context: GridContext,
    ) {
        play_track_next(cx, self);
    }

    fn default_sort() -> Option<TableSort<TrackColumn>> {
        Some(TableSort {
            column: TrackColumn::Artist,
            direction: SortDirection::Ascending,
        })
    }
}

impl Column for ArtistColumn {
    fn get_column_name(&self) -> SharedString {
        match self {
            ArtistColumn::Name => tr!("COLUMN_NAME", "Name").into(),
            ArtistColumn::Albums => tr!("COLUMN_ALBUMS", "# of Albums").into(),
            ArtistColumn::Tracks => tr!("COLUMN_TRACKS", "# of Tracks").into(),
        }
    }

    fn ident(&self) -> &'static str {
        match self {
            ArtistColumn::Name => "name",
            ArtistColumn::Albums => "albums",
            ArtistColumn::Tracks => "tracks",
        }
    }

    fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident {
            "name" => ArtistColumn::Name,
            "albums" => ArtistColumn::Albums,
            "tracks" => ArtistColumn::Tracks,
            _ => return None,
        })
    }

    fn is_hideable(&self) -> bool {
        !matches!(self, ArtistColumn::Name)
    }

    fn is_primary(&self) -> bool {
        matches!(self, ArtistColumn::Name)
    }
}

impl TableData<ArtistColumn> for ArtistWithCounts {
    type Identifier = i64;
    type ContextMenuContext = ();
    type RowState = ArtistTableState;

    fn get_table_name() -> SharedString {
        tr!("TABLE_ARTISTS", "Artists").into()
    }

    fn get_table_key() -> &'static str {
        "artists"
    }

    fn filter_fields() -> &'static [FilterField] {
        &[
            FilterField::Text,
            FilterField::Genres,
            FilterField::ArtistAlbumCount,
            FilterField::ArtistTrackCount,
        ]
    }

    fn load_rows(
        pool: sqlx::SqlitePool,
        sort: Option<TableSort<ArtistColumn>>,
        filter: LibraryFilter,
    ) -> TableFuture<Vec<Self::Identifier>> {
        let sort = sort.unwrap_or(TableSort {
            column: ArtistColumn::Name,
            direction: SortDirection::Ascending,
        });
        Box::pin(async move {
            Ok(artists()
                .visible()
                .filtered(filter)
                .sort(sort.column, sort.direction)
                .fetch_ids(&pool)
                .await?)
        })
    }

    fn load_row(
        pool: sqlx::SqlitePool,
        id: Self::Identifier,
        _visible_columns: Vec<ArtistColumn>,
    ) -> TableFuture<Option<(Arc<Self>, Self::RowState)>> {
        Box::pin(async move {
            let Some(row) = artists()
                .by_id(id)
                .with_track_locations()
                .fetch_optional_row(&pool)
                .await?
            else {
                return Ok(None);
            };

            Ok(Some((
                Arc::new(row.artist),
                ArtistTableState {
                    track_locations: row.track_locations,
                },
            )))
        })
    }

    fn get_column(
        &self,
        _cx: &mut App,
        column: ArtistColumn,
        _row_state: &Self::RowState,
    ) -> Option<SharedString> {
        match column {
            ArtistColumn::Name => Some(self.name.0.clone()),
            ArtistColumn::Albums => Some(self.album_count.to_string().into()),
            ArtistColumn::Tracks => Some(self.track_count.to_string().into()),
        }
    }

    fn get_full_image_key(&self) -> Option<ManagedImageKey> {
        None
    }

    fn has_images() -> bool {
        false
    }

    fn get_table_id(&self) -> Self::Identifier {
        self.id
    }

    fn is_available(&self, cx: &mut App, row_state: &Self::RowState) -> bool {
        has_available_location(cx, &row_state.track_locations)
    }

    fn get_context_menu(
        &self,
        window: &mut gpui::Window,
        cx: &mut App,
        _context: &Self::ContextMenuContext,
        _grid_context: GridContext,
        row_state: &Self::RowState,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        Some(artist_menu_for_table(
            self.id,
            self.name.0.clone(),
            has_available_location(cx, &row_state.track_locations),
            window,
            cx,
        ))
    }

    fn get_multi_context_menu(
        ids: Vec<Self::Identifier>,
        window: &mut gpui::Window,
        cx: &mut App,
        _context: &Self::ContextMenuContext,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyView>)> {
        let (menu, overlay) = multi_artist_menu(ids, window, cx);
        Some((menu, Some(overlay)))
    }

    fn handle_middle_mouse(
        &self,
        _window: &mut gpui::Window,
        cx: &mut App,
        _grid_context: GridContext,
    ) {
        play_artist_next(cx, self.id);
    }

    fn available_columns() -> IndexMap<ArtistColumn, f32, FxBuildHasher> {
        let s = FxBuildHasher;
        let mut columns: IndexMap<ArtistColumn, f32, FxBuildHasher> = IndexMap::with_hasher(s);
        columns.insert(ArtistColumn::Name, 400.0);
        columns.insert(ArtistColumn::Albums, 150.0);
        columns.insert(ArtistColumn::Tracks, 150.0);
        columns
    }

    fn default_sort() -> Option<TableSort<ArtistColumn>> {
        Some(TableSort {
            column: ArtistColumn::Name,
            direction: SortDirection::Ascending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::types::{
        DATE_PRECISION_FULL_DATE, DATE_PRECISION_YEAR, DATE_PRECISION_YEAR_MONTH, DBString,
    };
    use chrono::{TimeZone, Utc};

    #[test]
    fn selects_release_date_formats_for_each_precision() {
        assert_eq!(
            album_release_date_format(DATE_PRECISION_YEAR),
            Some(("Y", "medium"))
        );
        assert_eq!(
            album_release_date_format(DATE_PRECISION_YEAR_MONTH),
            Some(("YM", "medium"))
        );
        assert_eq!(
            album_release_date_format(DATE_PRECISION_FULL_DATE),
            Some(("YMD", "medium"))
        );
    }

    #[test]
    fn parses_stored_release_dates_at_utc_midnight() {
        assert_eq!(
            parse_album_release_date(&DBString::from("1995-06-01")),
            Some(Utc.with_ymd_and_hms(1995, 6, 1, 0, 0, 0).single().unwrap())
        );
    }
}
