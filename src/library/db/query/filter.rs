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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntityTerm {
    Id(i64),
    /// Matches whole names, case-insensitively. `*` matches any run of characters.
    Pattern(String),
}

impl From<i64> for EntityTerm {
    fn from(id: i64) -> Self {
        Self::Id(id)
    }
}

pub fn has_wildcard(term: &str) -> bool {
    term.contains('*')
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
    /// Free-text terms, matched as case-insensitive substrings, or as whole values when they
    /// contain wildcards.
    pub text: TermFilter<String>,
    pub artists: TermFilter<EntityTerm>,
    pub albums: TermFilter<EntityTerm>,
    pub genres: TermFilter<EntityTerm>,
    /// For albums, matches when any of the album's tracks is in the playlist.
    pub playlists: TermFilter<EntityTerm>,
    /// Release year.
    pub year: RangeFilter,
    /// Track duration or album length, in seconds.
    pub duration: RangeFilter,
    /// Number of tracks on an album or by an artist.
    pub track_count: RangeFilter,
    /// Number of albums by an artist.
    pub album_count: RangeFilter,
}

impl LibraryFilter {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

fn glob_pattern(term: &str) -> String {
    let mut pattern = String::with_capacity(term.len() + 2);
    for c in term.chars() {
        match c {
            '*' => pattern.push('%'),
            '%' | '_' | '\\' => {
                pattern.push('\\');
                pattern.push(c);
            }
            c => pattern.push(c),
        }
    }
    pattern
}

fn like_pattern(term: &str) -> String {
    if has_wildcard(term) {
        glob_pattern(term)
    } else {
        format!("%{}%", glob_pattern(term))
    }
}

/// How to reach the artists, albums, genres or playlists related to a row. `from` must name
/// the entity table `filter_entity`.
struct EntityMatch {
    from: &'static str,
    correlate: &'static str,
    id: &'static str,
    name: &'static str,
}

fn push_entity_match(query: &mut QueryBuilder<Sqlite>, term: &EntityTerm, entity: &EntityMatch) {
    query
        .push("EXISTS (SELECT 1 FROM ")
        .push(entity.from)
        .push(" WHERE ")
        .push(entity.correlate)
        .push(" AND ");
    match term {
        EntityTerm::Id(id) => {
            query.push(entity.id).push(" = ").push_bind(*id);
        }
        EntityTerm::Pattern(pattern) => {
            query
                .push(entity.name)
                .push(" LIKE ")
                .push_bind(glob_pattern(pattern))
                .push(" ESCAPE '\\'");
        }
    }
    query.push(")");
}

/// A term matches when it matches through any of `entities`.
fn push_entity_terms(
    query: &mut QueryBuilder<Sqlite>,
    filter: &TermFilter<EntityTerm>,
    entities: &[EntityMatch],
) {
    push_terms(query, filter, |query, term| {
        for (index, entity) in entities.iter().enumerate() {
            if index > 0 {
                query.push(" OR ");
            }
            push_entity_match(query, term, entity);
        }
    });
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
        push_entity_terms(
            query,
            &filter.artists,
            &[
                EntityMatch {
                    from: "track_artist
                        JOIN artist AS filter_entity ON filter_entity.id = track_artist.artist_id",
                    correlate: "track_artist.track_id = track.id",
                    id: "track_artist.artist_id",
                    name: "filter_entity.name",
                },
                EntityMatch {
                    from: "album_artist
                        JOIN artist AS filter_entity ON filter_entity.id = album_artist.artist_id",
                    correlate: "album_artist.album_id = track.album_id",
                    id: "album_artist.artist_id",
                    name: "filter_entity.name",
                },
            ],
        );
    }
    if filter.albums.is_active() {
        push_filter_prefix(query, has_filter);
        push_entity_terms(
            query,
            &filter.albums,
            &[EntityMatch {
                from: "album AS filter_entity",
                correlate: "filter_entity.id = track.album_id",
                id: "filter_entity.id",
                name: "filter_entity.title",
            }],
        );
    }
    if filter.genres.is_active() {
        push_filter_prefix(query, has_filter);
        push_entity_terms(
            query,
            &filter.genres,
            &[EntityMatch {
                from: "track_genre
                    JOIN genre AS filter_entity ON filter_entity.id = track_genre.genre_id",
                correlate: "track_genre.track_id = track.id",
                id: "track_genre.genre_id",
                name: "filter_entity.name",
            }],
        );
    }
    if filter.playlists.is_active() {
        push_filter_prefix(query, has_filter);
        push_entity_terms(
            query,
            &filter.playlists,
            &[EntityMatch {
                from: "playlist_item AS filter_item
                    JOIN playlist AS filter_entity ON filter_entity.id = filter_item.playlist_id",
                correlate: "filter_item.track_id = track.id",
                id: "filter_item.playlist_id",
                name: "filter_entity.name",
            }],
        );
    }
    if filter.year.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, TRACK_YEAR, filter.year);
    }
    if filter.duration.is_active() {
        push_filter_prefix(query, has_filter);
        push_range(query, "track.duration", filter.duration);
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
        push_entity_terms(
            query,
            &filter.artists,
            &[EntityMatch {
                from: "album_artist
                    JOIN artist AS filter_entity ON filter_entity.id = album_artist.artist_id",
                correlate: "album_artist.album_id = album.id",
                id: "album_artist.artist_id",
                name: "filter_entity.name",
            }],
        );
    }
    if filter.genres.is_active() {
        push_filter_prefix(query, has_filter);
        push_entity_terms(
            query,
            &filter.genres,
            &[EntityMatch {
                from: "album_genre
                    JOIN genre AS filter_entity ON filter_entity.id = album_genre.genre_id",
                correlate: "album_genre.album_id = album.id",
                id: "album_genre.genre_id",
                name: "filter_entity.name",
            }],
        );
    }
    if filter.playlists.is_active() {
        push_filter_prefix(query, has_filter);
        push_entity_terms(
            query,
            &filter.playlists,
            &[EntityMatch {
                from: "track AS filter_track
                    JOIN playlist_item AS filter_item ON filter_item.track_id = filter_track.id
                    JOIN playlist AS filter_entity ON filter_entity.id = filter_item.playlist_id",
                correlate: "filter_track.album_id = album.id",
                id: "filter_item.playlist_id",
                name: "filter_entity.name",
            }],
        );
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
        push_entity_terms(
            query,
            &filter.genres,
            &[
                EntityMatch {
                    from: "album_artist
                        JOIN album_genre ON album_genre.album_id = album_artist.album_id
                        JOIN genre AS filter_entity ON filter_entity.id = album_genre.genre_id",
                    correlate: "album_artist.artist_id = artist.id",
                    id: "album_genre.genre_id",
                    name: "filter_entity.name",
                },
                EntityMatch {
                    from: "track_artist
                        JOIN track_genre ON track_genre.track_id = track_artist.track_id
                        JOIN genre AS filter_entity ON filter_entity.id = track_genre.genre_id",
                    correlate: "track_artist.artist_id = artist.id",
                    id: "track_genre.genre_id",
                    name: "filter_entity.name",
                },
            ],
        );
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
    pub playlists: Vec<FilterOption>,
    pub bounds: FilterBounds,
}

pub async fn filter_playlist_options(pool: &SqlitePool) -> sqlx::Result<Vec<FilterOption>> {
    sqlx::query_as::<_, FilterOption>(
        "SELECT playlist.id, playlist.name, NULL AS detail
         FROM playlist
         ORDER BY playlist.position, playlist.id",
    )
    .fetch_all(pool)
    .await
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

    let playlists = filter_playlist_options(pool).await?;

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
        playlists,
        bounds,
    })
}

#[cfg(test)]
mod tests {
    use super::{glob_pattern, like_pattern};

    #[test]
    fn like_pattern_escapes_sql_wildcards() {
        assert_eq!(like_pattern("a%b_c\\d"), "%a\\%b\\_c\\\\d%");
        assert_eq!(like_pattern("plain"), "%plain%");
    }

    #[test]
    fn wildcard_terms_match_whole_values() {
        assert_eq!(like_pattern("*Rock*"), "%Rock%");
        assert_eq!(like_pattern("Rock*"), "Rock%");
        assert_eq!(like_pattern("*50%*"), "%50\\%%");
        assert_eq!(glob_pattern("Rock"), "Rock");
        assert_eq!(glob_pattern("*_*"), "%\\_%");
    }
}
