use smallvec::SmallVec;
use sqlx::{FromRow, QueryBuilder, Sqlite, SqlitePool};

/// How the values of a multi-value filter combine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MatchMode {
    /// A row matches when any of the values match ("or").
    #[default]
    Any,
    /// A row matches only when every value matches ("and").
    All,
}

/// A set of values that a row must match according to `mode`. Empty sets do not filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermFilter<T> {
    pub values: SmallVec<[T; 2]>,
    pub mode: MatchMode,
}

impl<T> Default for TermFilter<T> {
    fn default() -> Self {
        Self {
            values: SmallVec::new(),
            mode: MatchMode::default(),
        }
    }
}

impl<T> TermFilter<T> {
    pub fn is_active(&self) -> bool {
        !self.values.is_empty()
    }
}

/// An inclusive numeric range. Missing bounds are unbounded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeFilter {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

impl RangeFilter {
    pub fn is_active(&self) -> bool {
        self.min.is_some() || self.max.is_some()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryFilter {
    /// Free-text terms, matched as case-insensitive substrings.
    pub text: TermFilter<String>,
    pub artists: TermFilter<i64>,
    pub albums: TermFilter<i64>,
    pub genres: TermFilter<i64>,
    /// Release year.
    pub year: RangeFilter,
    /// Track duration or album length, in seconds.
    pub duration: RangeFilter,
    /// Number of tracks on an album or by an artist.
    pub track_count: RangeFilter,
    /// Number of albums by an artist.
    pub album_count: RangeFilter,
    /// Restricts tracks to Liked Songs.
    pub liked_only: bool,
}

impl LibraryFilter {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

const LIKED_SONGS_PLAYLIST_ID: i64 = 1;

fn like_pattern(term: &str) -> String {
    let mut pattern = String::with_capacity(term.len() + 2);
    pattern.push('%');
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// Pushes `values` as a parenthesized group joined according to `mode`, building each condition
/// with `push_one`.
fn push_terms<T>(
    query: &mut QueryBuilder<Sqlite>,
    filter: &TermFilter<T>,
    mut push_one: impl FnMut(&mut QueryBuilder<Sqlite>, &T),
) {
    let joiner = match filter.mode {
        MatchMode::Any => " OR ",
        MatchMode::All => " AND ",
    };
    query.push("(");
    for (index, value) in filter.values.iter().enumerate() {
        if index > 0 {
            query.push(joiner);
        }
        query.push("(");
        push_one(query, value);
        query.push(")");
    }
    query.push(")");
}

fn push_range(query: &mut QueryBuilder<Sqlite>, expression: &str, range: RangeFilter) {
    query.push("(");
    match (range.min, range.max) {
        (Some(min), Some(max)) => {
            query
                .push(expression)
                .push(" BETWEEN ")
                .push_bind(min)
                .push(" AND ")
                .push_bind(max);
        }
        (Some(min), None) => {
            query.push(expression).push(" >= ").push_bind(min);
        }
        (None, Some(max)) => {
            query.push(expression).push(" <= ").push_bind(max);
        }
        (None, None) => {
            query.push("1");
        }
    }
    query.push(")");
}

/// Starts the next condition of a `WHERE` clause.
fn push_filter_prefix(query: &mut QueryBuilder<Sqlite>, has_filter: &mut bool) {
    query.push(if *has_filter { " AND " } else { " WHERE " });
    *has_filter = true;
}

/// A track's release year, falling back to its album's.
const TRACK_YEAR: &str = "CAST(substr(COALESCE(track.release_date, (
        SELECT filter_album.release_date FROM album AS filter_album
        WHERE filter_album.id = track.album_id
    )), 1, 4) AS INTEGER)";

/// Appends the conditions of `filter` that apply to the `track` table.
pub(super) fn push_track_filter(
    query: &mut QueryBuilder<Sqlite>,
    filter: &LibraryFilter,
    has_filter: &mut bool,
) {
    if filter.text.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.text, |query, term| {
            let pattern = like_pattern(term);
            query
                .push("track.title LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR track.artist_names LIKE ")
                .push_bind(pattern.clone())
                .push(
                    " ESCAPE '\\' OR EXISTS (
                        SELECT 1 FROM album AS filter_album
                        WHERE filter_album.id = track.album_id
                          AND filter_album.title LIKE ",
                )
                .push_bind(pattern)
                .push(" ESCAPE '\\')");
        });
    }
    if filter.artists.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.artists, |query, artist_id| {
            query
                .push(
                    "EXISTS (
                        SELECT 1 FROM track_artist
                        WHERE track_artist.track_id = track.id
                          AND track_artist.artist_id = ",
                )
                .push_bind(*artist_id)
                .push(
                    ") OR EXISTS (
                        SELECT 1 FROM album_artist
                        WHERE album_artist.album_id = track.album_id
                          AND album_artist.artist_id = ",
                )
                .push_bind(*artist_id)
                .push(")");
        });
    }
    if filter.albums.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.albums, |query, album_id| {
            query.push("track.album_id = ").push_bind(*album_id);
        });
    }
    if filter.genres.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.genres, |query, genre_id| {
            query
                .push(
                    "EXISTS (
                        SELECT 1 FROM track_genre
                        WHERE track_genre.track_id = track.id
                          AND track_genre.genre_id = ",
                )
                .push_bind(*genre_id)
                .push(")");
        });
    }
    if filter.year.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, TRACK_YEAR, filter.year);
    }
    if filter.duration.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, "track.duration", filter.duration);
    }
    if filter.liked_only {
        push_filter_prefix(query, has_filter);
        query
            .push(
                "EXISTS (
                    SELECT 1 FROM playlist_item AS filter_liked
                    WHERE filter_liked.track_id = track.id
                      AND filter_liked.playlist_id = ",
            )
            .push_bind(LIKED_SONGS_PLAYLIST_ID)
            .push(")");
    }
}

const ALBUM_TRACK_COUNT: &str = "(SELECT count(*) FROM track AS filter_track
    WHERE filter_track.album_id = album.id)";
const ALBUM_LENGTH: &str = "(SELECT COALESCE(sum(filter_track.duration), 0)
    FROM track AS filter_track
    WHERE filter_track.album_id = album.id)";

/// Appends the conditions of `filter` that apply to the `album` table.
pub(super) fn push_album_filter(
    query: &mut QueryBuilder<Sqlite>,
    filter: &LibraryFilter,
    has_filter: &mut bool,
) {
    if filter.text.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.text, |query, term| {
            let pattern = like_pattern(term);
            query
                .push("album.title LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR album.artist_display_override LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR album.label LIKE ")
                .push_bind(pattern.clone())
                .push(
                    " ESCAPE '\\' OR EXISTS (
                        SELECT 1 FROM album_artist
                        JOIN artist AS filter_artist
                          ON filter_artist.id = album_artist.artist_id
                        WHERE album_artist.album_id = album.id
                          AND filter_artist.name LIKE ",
                )
                .push_bind(pattern)
                .push(" ESCAPE '\\')");
        });
    }
    if filter.artists.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.artists, |query, artist_id| {
            query
                .push(
                    "EXISTS (
                        SELECT 1 FROM album_artist
                        WHERE album_artist.album_id = album.id
                          AND album_artist.artist_id = ",
                )
                .push_bind(*artist_id)
                .push(")");
        });
    }
    if filter.genres.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.genres, |query, genre_id| {
            query
                .push(
                    "EXISTS (
                        SELECT 1 FROM album_genre
                        WHERE album_genre.album_id = album.id
                          AND album_genre.genre_id = ",
                )
                .push_bind(*genre_id)
                .push(")");
        });
    }
    if filter.year.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(
            query,
            "CAST(substr(album.release_date, 1, 4) AS INTEGER)",
            filter.year,
        );
    }
    if filter.duration.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, ALBUM_LENGTH, filter.duration);
    }
    if filter.track_count.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, ALBUM_TRACK_COUNT, filter.track_count);
    }
}

const ARTIST_ALBUM_COUNT: &str = "(SELECT COUNT(*) FROM album_artist
    WHERE album_artist.artist_id = artist.id)";
const ARTIST_TRACK_COUNT: &str = "(SELECT COUNT(*) FROM (
        SELECT filter_track.id
        FROM album_artist
        JOIN track AS filter_track ON filter_track.album_id = album_artist.album_id
        WHERE album_artist.artist_id = artist.id
        UNION
        SELECT track_artist.track_id
        FROM track_artist
        WHERE track_artist.artist_id = artist.id
    ))";

/// Appends the conditions of `filter` that apply to the `artist` table.
pub(super) fn push_artist_filter(
    query: &mut QueryBuilder<Sqlite>,
    filter: &LibraryFilter,
    has_filter: &mut bool,
) {
    if filter.text.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.text, |query, term| {
            query
                .push("artist.name LIKE ")
                .push_bind(like_pattern(term))
                .push(" ESCAPE '\\'");
        });
    }
    if filter.genres.is_active() {
        push_filter_prefix(query, has_filter);
        push_terms(query, &filter.genres, |query, genre_id| {
            query
                .push(
                    "EXISTS (
                        SELECT 1 FROM album_artist
                        JOIN album_genre ON album_genre.album_id = album_artist.album_id
                        WHERE album_artist.artist_id = artist.id
                          AND album_genre.genre_id = ",
                )
                .push_bind(*genre_id)
                .push(
                    ") OR EXISTS (
                        SELECT 1 FROM track_artist
                        JOIN track_genre ON track_genre.track_id = track_artist.track_id
                        WHERE track_artist.artist_id = artist.id
                          AND track_genre.genre_id = ",
                )
                .push_bind(*genre_id)
                .push(")");
        });
    }
    if filter.album_count.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, ARTIST_ALBUM_COUNT, filter.album_count);
    }
    if filter.track_count.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, ARTIST_TRACK_COUNT, filter.track_count);
    }
}

/// A selectable value for one of the tag filters.
#[derive(Clone, Debug, FromRow, PartialEq, Eq)]
pub struct FilterOption {
    pub id: i64,
    pub name: String,
    /// Secondary text shown with the option, such as an album's artist.
    pub detail: Option<String>,
}

/// The bounds of each range filter across the library.
#[derive(Clone, Copy, Debug, Default, FromRow, PartialEq, Eq)]
pub struct FilterBounds {
    pub min_year: Option<i64>,
    pub max_year: Option<i64>,
    pub max_track_duration: Option<i64>,
    pub max_album_length: Option<i64>,
    pub max_album_tracks: Option<i64>,
    pub max_artist_albums: Option<i64>,
    pub max_artist_tracks: Option<i64>,
}

/// Everything the filter sidebar needs to offer choices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterOptions {
    pub artists: Vec<FilterOption>,
    pub albums: Vec<FilterOption>,
    pub genres: Vec<FilterOption>,
    pub bounds: FilterBounds,
}

pub async fn filter_options(pool: &SqlitePool) -> sqlx::Result<FilterOptions> {
    let artists = sqlx::query_as::<_, FilterOption>(
        "SELECT artist.id, artist.name, NULL AS detail
         FROM artist
         WHERE EXISTS (SELECT 1 FROM album_artist WHERE album_artist.artist_id = artist.id)
            OR EXISTS (SELECT 1 FROM track_artist WHERE track_artist.artist_id = artist.id)
         ORDER BY artist.name_sortable COLLATE HB_SORT",
    )
    .fetch_all(pool)
    .await?;

    let albums = sqlx::query_as::<_, FilterOption>(
        "SELECT album.id, album.title AS name,
             COALESCE(NULLIF(album.artist_display_override, ''), (
                 SELECT GROUP_CONCAT(artist.name, ', ')
                 FROM album_artist
                 JOIN artist ON artist.id = album_artist.artist_id
                 WHERE album_artist.album_id = album.id
             )) AS detail
         FROM album
         ORDER BY album.title_sortable COLLATE HB_SORT",
    )
    .fetch_all(pool)
    .await?;

    let genres = sqlx::query_as::<_, FilterOption>(
        "SELECT genre.id, genre.name, NULL AS detail
         FROM genre
         WHERE EXISTS (SELECT 1 FROM track_genre WHERE track_genre.genre_id = genre.id)
            OR EXISTS (SELECT 1 FROM album_genre WHERE album_genre.genre_id = genre.id)
         ORDER BY genre.normalized_name",
    )
    .fetch_all(pool)
    .await?;

    let bounds = sqlx::query_as::<_, FilterBounds>(
        "SELECT
             (SELECT MIN(year) FROM (
                 SELECT CAST(substr(release_date, 1, 4) AS INTEGER) AS year
                 FROM album WHERE release_date IS NOT NULL
                 UNION ALL
                 SELECT CAST(substr(release_date, 1, 4) AS INTEGER)
                 FROM track WHERE release_date IS NOT NULL
             ) WHERE year > 0) AS min_year,
             (SELECT MAX(year) FROM (
                 SELECT CAST(substr(release_date, 1, 4) AS INTEGER) AS year
                 FROM album WHERE release_date IS NOT NULL
                 UNION ALL
                 SELECT CAST(substr(release_date, 1, 4) AS INTEGER)
                 FROM track WHERE release_date IS NOT NULL
             )) AS max_year,
             (SELECT MAX(duration) FROM track) AS max_track_duration,
             (SELECT MAX(total) FROM (
                 SELECT SUM(duration) AS total FROM track
                 WHERE album_id IS NOT NULL GROUP BY album_id
             )) AS max_album_length,
             (SELECT MAX(total) FROM (
                 SELECT COUNT(*) AS total FROM track
                 WHERE album_id IS NOT NULL GROUP BY album_id
             )) AS max_album_tracks,
             (SELECT MAX(total) FROM (
                 SELECT COUNT(*) AS total FROM album_artist GROUP BY artist_id
             )) AS max_artist_albums,
             (SELECT MAX(total) FROM (
                 SELECT artist_id, COUNT(*) AS total FROM (
                     SELECT album_artist.artist_id, track.id AS track_id
                     FROM album_artist
                     JOIN track ON track.album_id = album_artist.album_id
                     UNION
                     SELECT track_artist.artist_id, track_artist.track_id
                     FROM track_artist
                 ) GROUP BY artist_id
             )) AS max_artist_tracks",
    )
    .fetch_one(pool)
    .await?;

    Ok(FilterOptions {
        artists,
        albums,
        genres,
        bounds,
    })
}

#[cfg(test)]
mod tests {
    use super::like_pattern;

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern("a%b_c\\d"), "%a\\%b\\_c\\\\d%");
        assert_eq!(like_pattern("plain"), "%plain%");
    }
}
