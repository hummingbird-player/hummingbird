mod catalog;
mod save;
mod sidebar;
mod tag_input;

use gpui::{App, AppContext, Entity, Global, SharedString};
use rustc_hash::FxHashMap;

use crate::library::db::{
    CollectionFilter, CollectionTerm, CollectionTerms, LibraryFilter, MatchMode, RangeFilter,
    TermFilter,
};

pub use catalog::FilterCatalog;
pub use sidebar::{FILTER_SIDEBAR_MARGIN, FILTER_SIDEBAR_WIDTH, FilterSidebar};

/// A filter that a table can offer in its sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilterField {
    /// Free-text terms.
    Text,
    Artists,
    Albums,
    Genres,
    /// Release year range.
    Year,
    /// Length of a track.
    TrackLength,
    /// Total length of an album.
    AlbumLength,
    /// Number of tracks on an album.
    AlbumTrackCount,
    /// Number of tracks by an artist.
    ArtistTrackCount,
    /// Number of albums by an artist.
    ArtistAlbumCount,
    /// Liked Songs only.
    Liked,
}

impl FilterField {
    /// Whether this field's values can be combined with "all" as well as "any". Tracks belong
    /// to exactly one album, so requiring several albums would never match.
    pub fn supports_match_all(self) -> bool {
        matches!(
            self,
            FilterField::Text | FilterField::Artists | FilterField::Genres
        )
    }
}

/// A value in one of the tag filters. Text chips use `id` 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterChip {
    pub id: i64,
    pub label: SharedString,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChipGroup {
    pub chips: Vec<FilterChip>,
    pub mode: MatchMode,
}

impl ChipGroup {
    fn ids(&self) -> TermFilter<i64> {
        TermFilter {
            values: self.chips.iter().map(|chip| chip.id).collect(),
            mode: self.mode,
        }
    }

    fn terms(&self) -> TermFilter<String> {
        TermFilter {
            values: self
                .chips
                .iter()
                .map(|chip| chip.label.to_string())
                .collect(),
            mode: self.mode,
        }
    }

    /// Adds `chip` unless an equal value is already present.
    pub fn add(&mut self, chip: FilterChip) -> bool {
        let exists = self.chips.iter().any(|existing| {
            if chip.id == 0 {
                existing.label.to_lowercase() == chip.label.to_lowercase()
            } else {
                existing.id == chip.id
            }
        });
        if !exists {
            self.chips.push(chip);
        }
        !exists
    }
}

pub struct FilterState {
    /// Whether the sidebar is shown. Filters stay applied while it is hidden.
    pub open: bool,
    /// The key of the table the filters apply to.
    pub table_key: &'static str,
    /// The collection these filters belong to, if they are not a base view's filters.
    pub collection: Option<i64>,
    pub fields: &'static [FilterField],
    pub text: ChipGroup,
    pub artists: ChipGroup,
    pub albums: ChipGroup,
    pub genres: ChipGroup,
    pub year: RangeFilter,
    pub duration: RangeFilter,
    pub track_count: RangeFilter,
    pub album_count: RangeFilter,
    pub liked_only: bool,
}

impl FilterState {
    fn new(table_key: &'static str, fields: &'static [FilterField]) -> Self {
        Self {
            open: false,
            table_key,
            collection: None,
            fields,
            text: ChipGroup::default(),
            artists: ChipGroup::default(),
            albums: ChipGroup::default(),
            genres: ChipGroup::default(),
            year: RangeFilter::default(),
            duration: RangeFilter::default(),
            track_count: RangeFilter::default(),
            album_count: RangeFilter::default(),
            liked_only: false,
        }
    }

    pub fn group(&self, field: FilterField) -> Option<&ChipGroup> {
        match field {
            FilterField::Text => Some(&self.text),
            FilterField::Artists => Some(&self.artists),
            FilterField::Albums => Some(&self.albums),
            FilterField::Genres => Some(&self.genres),
            _ => None,
        }
    }

    pub fn group_mut(&mut self, field: FilterField) -> Option<&mut ChipGroup> {
        match field {
            FilterField::Text => Some(&mut self.text),
            FilterField::Artists => Some(&mut self.artists),
            FilterField::Albums => Some(&mut self.albums),
            FilterField::Genres => Some(&mut self.genres),
            _ => None,
        }
    }

    pub fn range(&self, field: FilterField) -> Option<RangeFilter> {
        match field {
            FilterField::Year => Some(self.year),
            FilterField::TrackLength | FilterField::AlbumLength => Some(self.duration),
            FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => Some(self.track_count),
            FilterField::ArtistAlbumCount => Some(self.album_count),
            _ => None,
        }
    }

    pub fn range_mut(&mut self, field: FilterField) -> Option<&mut RangeFilter> {
        match field {
            FilterField::Year => Some(&mut self.year),
            FilterField::TrackLength | FilterField::AlbumLength => Some(&mut self.duration),
            FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
                Some(&mut self.track_count)
            }
            FilterField::ArtistAlbumCount => Some(&mut self.album_count),
            _ => None,
        }
    }

    fn is_field_active(&self, field: FilterField) -> bool {
        match field {
            FilterField::Liked => self.liked_only,
            field => {
                self.group(field)
                    .is_some_and(|group| !group.chips.is_empty())
                    || self.range(field).is_some_and(|range| range.is_active())
            }
        }
    }

    /// The number of fields currently restricting the table.
    pub fn active_count(&self) -> usize {
        self.fields
            .iter()
            .filter(|field| self.is_field_active(**field))
            .count()
    }

    pub fn clear(&mut self) {
        *self = Self {
            open: self.open,
            collection: self.collection,
            ..Self::new(self.table_key, self.fields)
        };
    }

    /// Filter state for a collection, starting from its saved filter.
    pub fn for_collection(
        table_key: &'static str,
        fields: &'static [FilterField],
        collection: i64,
        saved: &CollectionFilter,
    ) -> Self {
        let mut state = Self::new(table_key, fields);
        state.collection = Some(collection);
        state.restore(saved);
        state
    }

    /// The saved form of the filters on this table's fields.
    pub fn snapshot(&self) -> CollectionFilter {
        let mut saved = CollectionFilter::default();
        for field in self.fields {
            match field {
                FilterField::Text => saved.text = CollectionTerms::from(&self.text),
                FilterField::Artists => saved.artists = CollectionTerms::from(&self.artists),
                FilterField::Albums => saved.albums = CollectionTerms::from(&self.albums),
                FilterField::Genres => saved.genres = CollectionTerms::from(&self.genres),
                FilterField::Year => saved.year = self.year,
                FilterField::TrackLength | FilterField::AlbumLength => {
                    saved.duration = self.duration
                }
                FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
                    saved.track_count = self.track_count
                }
                FilterField::ArtistAlbumCount => saved.album_count = self.album_count,
                FilterField::Liked => saved.liked_only = self.liked_only,
            }
        }
        saved
    }

    /// Replaces the filters with `saved`, keeping whether the sidebar is open.
    pub fn restore(&mut self, saved: &CollectionFilter) {
        self.text = ChipGroup::from(&saved.text);
        self.artists = ChipGroup::from(&saved.artists);
        self.albums = ChipGroup::from(&saved.albums);
        self.genres = ChipGroup::from(&saved.genres);
        self.year = saved.year;
        self.duration = saved.duration;
        self.track_count = saved.track_count;
        self.album_count = saved.album_count;
        self.liked_only = saved.liked_only;
    }

    /// The database filter for this state, limited to the table's fields.
    pub fn query(&self) -> LibraryFilter {
        let mut filter = LibraryFilter::default();
        for field in self.fields {
            match field {
                FilterField::Text => filter.text = self.text.terms(),
                FilterField::Artists => filter.artists = self.artists.ids(),
                FilterField::Albums => filter.albums = self.albums.ids(),
                FilterField::Genres => filter.genres = self.genres.ids(),
                FilterField::Year => filter.year = self.year,
                FilterField::TrackLength | FilterField::AlbumLength => {
                    filter.duration = self.duration
                }
                FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
                    filter.track_count = self.track_count
                }
                FilterField::ArtistAlbumCount => filter.album_count = self.album_count,
                FilterField::Liked => filter.liked_only = self.liked_only,
            }
        }
        filter
    }
}

impl From<&ChipGroup> for CollectionTerms {
    fn from(group: &ChipGroup) -> Self {
        Self {
            values: group
                .chips
                .iter()
                .map(|chip| CollectionTerm {
                    id: chip.id,
                    label: chip.label.to_string(),
                })
                .collect(),
            match_all: group.mode == MatchMode::All,
        }
    }
}

impl From<&CollectionTerms> for ChipGroup {
    fn from(terms: &CollectionTerms) -> Self {
        Self {
            chips: terms
                .values
                .iter()
                .map(|term| FilterChip {
                    id: term.id,
                    label: term.label.clone().into(),
                })
                .collect(),
            mode: if terms.match_all {
                MatchMode::All
            } else {
                MatchMode::Any
            },
        }
    }
}

/// Filter state for every table, keyed by table key.
#[derive(Default)]
pub struct TableFilters {
    states: FxHashMap<&'static str, Entity<FilterState>>,
    catalog: Option<Entity<FilterCatalog>>,
}

impl Global for TableFilters {}

/// Retrieves the filter state of the table with `table_key`, creating it on first use.
pub fn filter_state_for(
    cx: &mut App,
    table_key: &'static str,
    fields: &'static [FilterField],
) -> Entity<FilterState> {
    if let Some(state) = cx.default_global::<TableFilters>().states.get(table_key) {
        return state.clone();
    }

    let state = cx.new(|_| FilterState::new(table_key, fields));
    cx.global_mut::<TableFilters>()
        .states
        .insert(table_key, state.clone());
    state
}

/// The shared catalog of artists, albums, genres and range bounds offered by the sidebars.
pub fn filter_catalog(cx: &mut App) -> Entity<FilterCatalog> {
    if let Some(catalog) = &cx.default_global::<TableFilters>().catalog {
        return catalog.clone();
    }

    let catalog = FilterCatalog::new(cx);
    cx.global_mut::<TableFilters>().catalog = Some(catalog.clone());
    catalog
}

/// Formats a duration in seconds for the length sliders.
fn format_length(seconds: f32) -> SharedString {
    crate::ui::util::format_duration(
        seconds.round() as i64,
        crate::ui::util::DurationPadding::Minutes,
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: &[FilterField] = &[FilterField::Text, FilterField::Genres, FilterField::Year];

    #[test]
    fn query_only_includes_table_fields() {
        let mut state = FilterState::new("test", FIELDS);
        state.artists.add(FilterChip {
            id: 4,
            label: "Artist".into(),
        });
        state.genres.add(FilterChip {
            id: 2,
            label: "Rock".into(),
        });
        state.year.min = Some(1990);

        let query = state.query();
        assert!(query.artists.values.is_empty());
        assert_eq!(query.genres.values.as_slice(), &[2]);
        assert_eq!(query.year.min, Some(1990));
        assert_eq!(state.active_count(), 2);
    }

    #[test]
    fn chips_are_deduplicated() {
        let mut group = ChipGroup::default();
        assert!(group.add(FilterChip {
            id: 0,
            label: "Live".into(),
        }));
        assert!(!group.add(FilterChip {
            id: 0,
            label: "live".into(),
        }));
        assert!(group.add(FilterChip {
            id: 3,
            label: "Live".into(),
        }));
        assert!(!group.add(FilterChip {
            id: 3,
            label: "Other".into(),
        }));
    }

    #[test]
    fn snapshot_round_trips() {
        let mut state = FilterState::new("test", FIELDS);
        state.text.add(FilterChip {
            id: 0,
            label: "live".into(),
        });
        state.genres.add(FilterChip {
            id: 2,
            label: "Rock".into(),
        });
        state.genres.mode = MatchMode::All;
        state.year.max = Some(1999);

        let saved = state.snapshot();
        let restored = FilterState::for_collection("test", FIELDS, 7, &saved);

        assert_eq!(restored.collection, Some(7));
        assert_eq!(restored.query(), state.query());
        assert_eq!(restored.snapshot(), state.snapshot());
    }

    #[test]
    fn snapshot_ignores_fields_outside_the_table() {
        let mut state = FilterState::new("test", FIELDS);
        state.liked_only = true;
        assert_eq!(state.snapshot(), CollectionFilter::default());
    }

    #[test]
    fn clear_keeps_sidebar_open() {
        let mut state = FilterState::new("test", FIELDS);
        state.open = true;
        state.liked_only = true;
        state.clear();
        assert!(state.open);
        assert!(!state.liked_only);
    }
}
