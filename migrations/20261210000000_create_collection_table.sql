-- AUTOINCREMENT so a deleted collection's id is never reused by a new one
CREATE TABLE IF NOT EXISTS collection (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    -- the library view the filter applies to
    view TEXT NOT NULL CHECK(view IN ('albums', 'artists', 'tracks')),
    position INTEGER NOT NULL,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    liked_only INTEGER NOT NULL DEFAULT 0
);

-- The values of a collection's multi-value filters. Exactly one value column is set, and it
-- decides which filter the term belongs to. Artists, albums and genres are referenced by id:
-- when one leaves the library its term goes with it, and names are read from the library so
-- they stay current.
CREATE TABLE IF NOT EXISTS collection_term (
    collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    text TEXT,
    artist_id INTEGER REFERENCES artist(id) ON DELETE CASCADE,
    album_id INTEGER REFERENCES album(id) ON DELETE CASCADE,
    genre_id INTEGER REFERENCES genre(id) ON DELETE CASCADE,
    PRIMARY KEY (collection_id, position),
    CHECK ((text IS NOT NULL) + (artist_id IS NOT NULL) + (album_id IS NOT NULL)
        + (genre_id IS NOT NULL) = 1)
);
CREATE INDEX IF NOT EXISTS collection_term_artist ON collection_term(artist_id);
CREATE INDEX IF NOT EXISTS collection_term_album ON collection_term(album_id);
CREATE INDEX IF NOT EXISTS collection_term_genre ON collection_term(genre_id);

-- How each multi-value filter combines its terms. `field` is checked in code rather than
-- here, so adding a filter needs no table rebuild.
CREATE TABLE IF NOT EXISTS collection_match_mode (
    collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
    field TEXT NOT NULL,
    match_all INTEGER NOT NULL,
    PRIMARY KEY (collection_id, field)
);

-- Inclusive range filters, only stored when bounded. NULL bounds are unbounded. `field` is
-- checked in code, as for match modes.
CREATE TABLE IF NOT EXISTS collection_range (
    collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
    field TEXT NOT NULL,
    min INTEGER,
    max INTEGER,
    PRIMARY KEY (collection_id, field),
    CHECK (min IS NOT NULL OR max IS NOT NULL)
);
