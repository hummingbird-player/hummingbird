mod catalog;
mod save;
mod sidebar;
mod tag_input;

use std::sync::{Arc, Mutex};

use cntp_i18n::I18N_MANAGER;
use fixed_decimal::Decimal;
use gpui::{App, AppContext, Entity, Global, SharedString};
use icu_experimental::{
    dimension::units::{
        categorized_formatter::CategorizedFormatter,
        options::{UnitsFormatterOptions, Width},
    },
    measure::category::Duration,
};
use icu_locale_core::Locale as IcuLocale;
use rustc_hash::FxHashMap;

use crate::library::db::{
    CollectionFilter, CollectionTerm, CollectionTerms, EntityTerm, LibraryFilter, MatchMode,
    RangeFilter, TermFilter,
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
    Playlists,
}

impl FilterField {
    /// Whether this field's values can be combined with "all" as well as "any". Tracks belong
    /// to exactly one album, so requiring several albums would never match.
    pub fn supports_match_all(self) -> bool {
        matches!(
            self,
            FilterField::Text | FilterField::Artists | FilterField::Genres | FilterField::Playlists
        )
    }
}

/// A value in one of the tag filters. Text and wildcard patterns use `id` 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterChip {
    pub id: i64,
    pub label: SharedString,
}

impl FilterChip {
    pub fn pattern(pattern: impl Into<SharedString>) -> Self {
        Self {
            id: 0,
            label: pattern.into(),
        }
    }

    /// Always true for text.
    pub fn is_pattern(&self) -> bool {
        self.id == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChipGroup {
    pub chips: Vec<FilterChip>,
    pub mode: MatchMode,
}

impl ChipGroup {
    fn entity_terms(&self) -> TermFilter<EntityTerm> {
        TermFilter {
            values: self
                .chips
                .iter()
                .map(|chip| {
                    if chip.is_pattern() {
                        EntityTerm::Pattern(chip.label.to_string())
                    } else {
                        EntityTerm::Id(chip.id)
                    }
                })
                .collect(),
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
            if chip.is_pattern() {
                existing.is_pattern() && existing.label.to_lowercase() == chip.label.to_lowercase()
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
    pub playlists: ChipGroup,
    pub year: RangeFilter,
    pub duration: RangeFilter,
    pub track_count: RangeFilter,
    pub album_count: RangeFilter,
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
            playlists: ChipGroup::default(),
            year: RangeFilter::default(),
            duration: RangeFilter::default(),
            track_count: RangeFilter::default(),
            album_count: RangeFilter::default(),
        }
    }

    pub fn group(&self, field: FilterField) -> Option<&ChipGroup> {
        match field {
            FilterField::Text => Some(&self.text),
            FilterField::Artists => Some(&self.artists),
            FilterField::Albums => Some(&self.albums),
            FilterField::Genres => Some(&self.genres),
            FilterField::Playlists => Some(&self.playlists),
            _ => None,
        }
    }

    pub fn group_mut(&mut self, field: FilterField) -> Option<&mut ChipGroup> {
        match field {
            FilterField::Text => Some(&mut self.text),
            FilterField::Artists => Some(&mut self.artists),
            FilterField::Albums => Some(&mut self.albums),
            FilterField::Genres => Some(&mut self.genres),
            FilterField::Playlists => Some(&mut self.playlists),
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
        self.group(field)
            .is_some_and(|group| !group.chips.is_empty())
            || self.range(field).is_some_and(|range| range.is_active())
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
                FilterField::Playlists => saved.playlists = CollectionTerms::from(&self.playlists),
                FilterField::Year => saved.year = self.year,
                FilterField::TrackLength | FilterField::AlbumLength => {
                    saved.duration = self.duration
                }
                FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
                    saved.track_count = self.track_count
                }
                FilterField::ArtistAlbumCount => saved.album_count = self.album_count,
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
        self.playlists = ChipGroup::from(&saved.playlists);
        self.year = saved.year;
        self.duration = saved.duration;
        self.track_count = saved.track_count;
        self.album_count = saved.album_count;
    }

    /// The database filter for this state, limited to the table's fields.
    pub fn query(&self) -> LibraryFilter {
        let mut filter = LibraryFilter::default();
        for field in self.fields {
            match field {
                FilterField::Text => filter.text = self.text.terms(),
                FilterField::Artists => filter.artists = self.artists.entity_terms(),
                FilterField::Albums => filter.albums = self.albums.entity_terms(),
                FilterField::Genres => filter.genres = self.genres.entity_terms(),
                FilterField::Playlists => filter.playlists = self.playlists.entity_terms(),
                FilterField::Year => filter.year = self.year,
                FilterField::TrackLength | FilterField::AlbumLength => {
                    filter.duration = self.duration
                }
                FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
                    filter.track_count = self.track_count
                }
                FilterField::ArtistAlbumCount => filter.album_count = self.album_count,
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

/// Reads `h:mm:ss`, `m:ss`, lengths with units such as `1h 55m`, or a number of minutes.
fn parse_length(text: &str) -> Option<f32> {
    let locale = I18N_MANAGER.read().unwrap().locale.icu_messages().clone();
    parse_length_with(text, &length_units_for(&locale))
}

/// Unit words with their lengths in seconds.
type LengthUnits = Arc<[(u32, String)]>;

/// The words for hours, minutes and seconds in `locale`, with their lengths in seconds. Taken
/// from CLDR's unit names, by formatting a few values and keeping the words.
fn length_units_for(locale: &IcuLocale) -> LengthUnits {
    static CACHE: Mutex<Option<(IcuLocale, LengthUnits)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    if let Some((cached, units)) = &*cache
        && cached == locale
    {
        return units.clone();
    }

    let mut units = Vec::new();
    for seconds in [3600, 60, 1] {
        let unit = match seconds {
            3600 => Duration::hour,
            60 => Duration::minute,
            _ => Duration::second,
        };
        for width in [Width::Long, Width::Short, Width::Narrow] {
            let Ok(formatter) = CategorizedFormatter::<Duration>::try_new_core(
                locale.into(),
                unit(),
                UnitsFormatterOptions::from(width),
            ) else {
                continue;
            };
            // enough values to reach each plural form
            for value in ["1", "2", "5", "1.5"] {
                let Ok(value) = value.parse::<Decimal>() else {
                    continue;
                };
                let formatted = formatter.format_fixed_decimal(&value).to_string();
                for word in formatted.split(|c: char| !c.is_alphabetic()) {
                    let word = word.to_lowercase();
                    if !word.is_empty() && !units.contains(&(seconds, word.clone())) {
                        units.push((seconds, word));
                    }
                }
            }
        }
    }

    let units: LengthUnits = units.into();
    *cache = Some((locale.clone(), units.clone()));
    units
}

/// Accepted whatever the language, including some English abbreviations CLDR leaves out.
const ENGLISH_LENGTH_UNITS: [(u32, &str); 15] = [
    (3600, "h"),
    (3600, "hr"),
    (3600, "hrs"),
    (3600, "hour"),
    (3600, "hours"),
    (60, "m"),
    (60, "min"),
    (60, "mins"),
    (60, "minute"),
    (60, "minutes"),
    (1, "s"),
    (1, "sec"),
    (1, "secs"),
    (1, "second"),
    (1, "seconds"),
];

/// Seconds per `word`, looked up in `units` before the English ones.
fn length_unit(word: &str, units: &[(u32, String)]) -> Option<u32> {
    units
        .iter()
        .map(|(seconds, unit)| (*seconds, unit.as_str()))
        .chain(ENGLISH_LENGTH_UNITS)
        .find(|(_, unit)| *unit == word)
        .map(|(seconds, _)| seconds)
}

fn parse_length_with(text: &str, units: &[(u32, String)]) -> Option<f32> {
    let text = text.trim().to_lowercase();
    if text.contains(':') {
        return text.split(':').try_fold(0.0, |total, part| {
            let part = part.trim();
            let value: f32 = if part.is_empty() {
                Some(0.0)
            } else {
                part.parse().ok()
            }?;
            (value >= 0.0).then_some(total * 60.0 + value)
        });
    }
    if text.contains(char::is_alphabetic) {
        return parse_length_with_units(&text, units);
    }
    crate::ui::components::labeled_slider::parse_leading_number(&text).map(|minutes| minutes * 60.0)
}

/// Reads lengths like `1h 55m` or `2m30s`. A number without a unit after one with a unit takes
/// the next smaller unit, so `1h 5` is an hour and five minutes.
fn parse_length_with_units(text: &str, units: &[(u32, String)]) -> Option<f32> {
    let mut total = 0.0;
    let mut previous_unit = None;
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let number_end = rest
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | ',')))
            .unwrap_or(rest.len());
        let value: f32 = rest[..number_end].replace(',', ".").parse().ok()?;
        rest = rest[number_end..].trim_start();

        let unit_end = rest
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(rest.len());
        let unit = match &rest[..unit_end] {
            "" => match previous_unit {
                None | Some(3600) => 60,
                Some(60) => 1,
                _ => return None,
            },
            word => length_unit(word, units)?,
        };
        // abbreviations such as "Std." end in a dot
        rest = rest[unit_end..].trim_start_matches('.').trim_start();

        total += value * unit as f32;
        previous_unit = Some(unit);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn english(text: &str) -> Option<f32> {
        parse_length_with(text, &[])
    }

    #[test]
    fn lengths_parse() {
        assert_eq!(english("3:05"), Some(185.0));
        assert_eq!(english("1:00:00"), Some(3600.0));
        assert_eq!(english("4"), Some(240.0));
        assert_eq!(english("1.5 min"), Some(90.0));
        assert_eq!(english("3:"), Some(180.0));
        assert_eq!(english("a:b"), None);
        assert_eq!(english("1h 55m"), Some(6900.0));
        assert_eq!(english("1H55M"), Some(6900.0));
        assert_eq!(english("2m 30s"), Some(150.0));
        assert_eq!(english("1h 5"), Some(3900.0));
        assert_eq!(english("90s"), Some(90.0));
        assert_eq!(english("3 minutes"), Some(180.0));
        assert_eq!(english("1.5 hours"), Some(5400.0));
        assert_eq!(english("5x"), None);
        assert_eq!(english("h"), None);
        assert_eq!(english("30s 5"), None);
    }

    fn units_for(locale: &str) -> LengthUnits {
        length_units_for(&IcuLocale::try_from_str(locale).unwrap())
    }

    #[test]
    fn lengths_parse_localized_units() {
        let japanese = units_for("ja");
        assert_eq!(parse_length_with("1時間55分", &japanese), Some(6900.0));
        assert_eq!(parse_length_with("2分 30秒", &japanese), Some(150.0));
        // English units are always accepted
        assert_eq!(parse_length_with("1h 55m", &japanese), Some(6900.0));

        let german = units_for("de");
        assert_eq!(
            parse_length_with("1 Stunde 5 Minuten", &german),
            Some(3900.0)
        );
        assert_eq!(parse_length_with("2 Std. 5 Min.", &german), Some(7500.0));
        assert_eq!(parse_length_with("1 Tag", &german), None);

        let russian = units_for("ru");
        assert_eq!(parse_length_with("5 часов 3 мин", &russian), Some(18180.0));
        assert_eq!(parse_length_with("2 минуты 10 с", &russian), Some(130.0));
    }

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
        assert_eq!(query.genres.values.as_slice(), &[EntityTerm::Id(2)]);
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
        assert!(group.add(FilterChip::pattern("*Live*")));
        assert!(!group.add(FilterChip::pattern("*LIVE*")));
    }

    #[test]
    fn pattern_chips_query_by_name() {
        let mut state = FilterState::new("test", FIELDS);
        state.genres.add(FilterChip {
            id: 2,
            label: "Rock".into(),
        });
        state.genres.add(FilterChip::pattern("*Rock*"));

        assert_eq!(
            state.query().genres.values.as_slice(),
            &[EntityTerm::Id(2), EntityTerm::Pattern("*Rock*".into())]
        );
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
        state.playlists.add(FilterChip {
            id: 1,
            label: "Liked Songs".into(),
        });
        assert_eq!(state.snapshot(), CollectionFilter::default());
    }

    #[test]
    fn clear_keeps_sidebar_open() {
        let mut state = FilterState::new("test", FIELDS);
        state.open = true;
        state.playlists.add(FilterChip {
            id: 1,
            label: "Liked Songs".into(),
        });
        state.clear();
        assert!(state.open);
        assert!(state.playlists.chips.is_empty());
    }
}
