use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};
use tracing::warn;

use super::RangeFilter;

/// One value of a multi-value filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionTerm {
    /// The artist, album, genre or playlist id; 0 for text and wildcard patterns.
    pub id: i64,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionTerms {
    pub values: Vec<CollectionTerm>,
    /// Whether every value must match rather than any.
    pub match_all: bool,
}

/// The filters saved with a collection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionFilter {
    pub text: CollectionTerms,
    pub artists: CollectionTerms,
    pub albums: CollectionTerms,
    pub genres: CollectionTerms,
    pub playlists: CollectionTerms,
    pub year: RangeFilter,
    pub duration: RangeFilter,
    pub track_count: RangeFilter,
    pub album_count: RangeFilter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionRecord {
    pub id: i64,
    pub name: String,
    /// The table key of the view the filter applies to.
    pub view: String,
    pub filter: CollectionFilter,
}

#[derive(FromRow)]
struct CollectionRow {
    id: i64,
    name: String,
    view: String,
}

#[derive(FromRow)]
struct TermRow {
    collection_id: i64,
    text: Option<String>,
    artist_id: Option<i64>,
    album_id: Option<i64>,
    genre_id: Option<i64>,
    playlist_id: Option<i64>,
    pattern_field: Option<String>,
    label: String,
}

#[derive(FromRow)]
struct MatchModeRow {
    collection_id: i64,
    field: String,
    match_all: bool,
}

#[derive(FromRow)]
struct RangeRow {
    collection_id: i64,
    field: String,
    min: Option<i64>,
    max: Option<i64>,
}

impl CollectionFilter {
    fn terms_mut(&mut self, field: &str) -> Option<&mut CollectionTerms> {
        match field {
            "text" => Some(&mut self.text),
            "artist" => Some(&mut self.artists),
            "album" => Some(&mut self.albums),
            "genre" => Some(&mut self.genres),
            "playlist" => Some(&mut self.playlists),
            _ => None,
        }
    }

    fn terms(&self) -> [(&'static str, &CollectionTerms); 5] {
        [
            ("text", &self.text),
            ("artist", &self.artists),
            ("album", &self.albums),
            ("genre", &self.genres),
            ("playlist", &self.playlists),
        ]
    }

    fn range_mut(&mut self, field: &str) -> Option<&mut RangeFilter> {
        match field {
            "year" => Some(&mut self.year),
            "duration" => Some(&mut self.duration),
            "track_count" => Some(&mut self.track_count),
            "album_count" => Some(&mut self.album_count),
            _ => None,
        }
    }

    fn ranges(&self) -> [(&'static str, &RangeFilter); 4] {
        [
            ("year", &self.year),
            ("duration", &self.duration),
            ("track_count", &self.track_count),
            ("album_count", &self.album_count),
        ]
    }
}

impl TermRow {
    /// The field the term belongs to and its value.
    fn into_term(self) -> (String, CollectionTerm) {
        let (field, id) = if let Some(field) = self.pattern_field {
            (field, 0)
        } else if let Some(id) = self.artist_id {
            ("artist".to_owned(), id)
        } else if let Some(id) = self.album_id {
            ("album".to_owned(), id)
        } else if let Some(id) = self.genre_id {
            ("genre".to_owned(), id)
        } else if let Some(id) = self.playlist_id {
            ("playlist".to_owned(), id)
        } else {
            debug_assert!(self.text.is_some());
            ("text".to_owned(), 0)
        };
        (
            field,
            CollectionTerm {
                id,
                label: self.label,
            },
        )
    }
}

pub async fn list_collections(pool: &SqlitePool) -> sqlx::Result<Vec<CollectionRecord>> {
    let rows: Vec<CollectionRow> =
        sqlx::query_as("SELECT id, name, view FROM collection ORDER BY position, id")
            .fetch_all(pool)
            .await?;
    let terms: Vec<TermRow> = sqlx::query_as(
        "SELECT term.collection_id, term.text, term.artist_id, term.album_id, term.genre_id,
                term.playlist_id, term.pattern_field,
                COALESCE(term.text, term.pattern, artist.name, album.title, genre.name,
                    playlist.name) AS label
            FROM collection_term term
            LEFT JOIN artist ON artist.id = term.artist_id
            LEFT JOIN album ON album.id = term.album_id
            LEFT JOIN genre ON genre.id = term.genre_id
            LEFT JOIN playlist ON playlist.id = term.playlist_id
            ORDER BY term.collection_id, term.position",
    )
    .fetch_all(pool)
    .await?;
    let modes: Vec<MatchModeRow> =
        sqlx::query_as("SELECT collection_id, field, match_all FROM collection_match_mode")
            .fetch_all(pool)
            .await?;
    let ranges: Vec<RangeRow> =
        sqlx::query_as("SELECT collection_id, field, min, max FROM collection_range")
            .fetch_all(pool)
            .await?;

    let mut records: Vec<CollectionRecord> = rows
        .into_iter()
        .map(|row| CollectionRecord {
            id: row.id,
            name: row.name,
            view: row.view,
            filter: CollectionFilter::default(),
        })
        .collect();

    for row in terms {
        let collection_id = row.collection_id;
        let (field, term) = row.into_term();
        match filter_of(&mut records, collection_id).and_then(|f| f.terms_mut(&field)) {
            Some(terms) => terms.values.push(term),
            None => warn!(field, "ignoring unknown collection term"),
        }
    }
    for row in modes {
        match filter_of(&mut records, row.collection_id).and_then(|f| f.terms_mut(&row.field)) {
            Some(terms) => terms.match_all = row.match_all,
            None => warn!(field = row.field, "ignoring unknown collection match mode"),
        }
    }
    for row in ranges {
        match filter_of(&mut records, row.collection_id).and_then(|f| f.range_mut(&row.field)) {
            Some(range) => {
                *range = RangeFilter {
                    min: row.min,
                    max: row.max,
                }
            }
            None => warn!(field = row.field, "ignoring unknown collection range"),
        }
    }
    Ok(records)
}

fn filter_of(records: &mut [CollectionRecord], id: i64) -> Option<&mut CollectionFilter> {
    records
        .iter_mut()
        .find(|record| record.id == id)
        .map(|record| &mut record.filter)
}

/// Replaces the filter of collection `id`.
async fn write_filter(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    filter: &CollectionFilter,
) -> sqlx::Result<()> {
    for query in [
        "DELETE FROM collection_term WHERE collection_id = $1",
        "DELETE FROM collection_match_mode WHERE collection_id = $1",
        "DELETE FROM collection_range WHERE collection_id = $1",
    ] {
        sqlx::query(query).bind(id).execute(&mut **tx).await?;
    }

    let mut position = 0i64;
    for (field, terms) in filter.terms() {
        sqlx::query(
            "INSERT INTO collection_match_mode (collection_id, field, match_all)
                VALUES ($1, $2, $3)",
        )
        .bind(id)
        .bind(field)
        .bind(terms.match_all)
        .execute(&mut **tx)
        .await?;

        for term in &terms.values {
            let is_pattern = field != "text" && term.id == 0;
            let value = |kind| (field == kind && !is_pattern).then_some(term.id);
            sqlx::query(
                "INSERT INTO collection_term
                    (collection_id, position, text, artist_id, album_id, genre_id, playlist_id,
                        pattern, pattern_field)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(id)
            .bind(position)
            .bind((field == "text").then_some(&term.label))
            .bind(value("artist"))
            .bind(value("album"))
            .bind(value("genre"))
            .bind(value("playlist"))
            .bind(is_pattern.then_some(&term.label))
            .bind(is_pattern.then_some(field))
            .execute(&mut **tx)
            .await?;
            position += 1;
        }
    }

    for (field, range) in filter.ranges() {
        if range.is_active() {
            sqlx::query(
                "INSERT INTO collection_range (collection_id, field, min, max)
                    VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(field)
            .bind(range.min)
            .bind(range.max)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

pub async fn create_collection(
    pool: &SqlitePool,
    name: &str,
    view: &str,
    filter: &CollectionFilter,
) -> sqlx::Result<i64> {
    let mut tx = pool.begin().await?;
    let id = sqlx::query(
        "INSERT INTO collection (name, view, position)
            VALUES ($1, $2, COALESCE((SELECT MAX(position) FROM collection) + 1, 1))",
    )
    .bind(name)
    .bind(view)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    write_filter(&mut tx, id, filter).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn update_collection_filter(
    pool: &SqlitePool,
    collection_id: i64,
    filter: &CollectionFilter,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    write_filter(&mut tx, collection_id, filter).await?;
    tx.commit().await
}

pub async fn rename_collection(
    pool: &SqlitePool,
    collection_id: i64,
    name: &str,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE collection SET name = $1 WHERE id = $2")
        .bind(name)
        .bind(collection_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_collection(pool: &SqlitePool, collection_id: i64) -> sqlx::Result<()> {
    // terms, match modes and ranges are removed by the cascade
    sqlx::query("DELETE FROM collection WHERE id = $1")
        .bind(collection_id)
        .execute(pool)
        .await?;
    Ok(())
}
