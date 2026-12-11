-- Adds playlist terms and wildcard pattern terms to collections, and turns the "liked songs
-- only" flag into a Liked Songs playlist term. `collection_term` is rebuilt because its CHECK
-- constraint lists the value columns.
CREATE TABLE collection_term_new (
    collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    text TEXT,
    artist_id INTEGER REFERENCES artist(id) ON DELETE CASCADE,
    album_id INTEGER REFERENCES album(id) ON DELETE CASCADE,
    genre_id INTEGER REFERENCES genre(id) ON DELETE CASCADE,
    playlist_id INTEGER REFERENCES playlist(id) ON DELETE CASCADE,
    -- a wildcard pattern for the filter named by `pattern_field`, which is checked in code
    pattern TEXT,
    pattern_field TEXT,
    PRIMARY KEY (collection_id, position),
    CHECK ((text IS NOT NULL) + (artist_id IS NOT NULL) + (album_id IS NOT NULL)
        + (genre_id IS NOT NULL) + (playlist_id IS NOT NULL) + (pattern IS NOT NULL) = 1),
    CHECK ((pattern IS NULL) = (pattern_field IS NULL))
);

INSERT INTO collection_term_new (collection_id, position, text, artist_id, album_id, genre_id)
SELECT collection_id, position, text, artist_id, album_id, genre_id
FROM collection_term;

INSERT INTO collection_term_new (collection_id, position, playlist_id)
SELECT collection.id,
       COALESCE((SELECT MAX(position) + 1 FROM collection_term
                 WHERE collection_term.collection_id = collection.id), 0),
       1
FROM collection
WHERE collection.liked_only AND EXISTS (SELECT 1 FROM playlist WHERE playlist.id = 1);

DROP TABLE collection_term;
ALTER TABLE collection_term_new RENAME TO collection_term;

CREATE INDEX IF NOT EXISTS collection_term_artist ON collection_term(artist_id);
CREATE INDEX IF NOT EXISTS collection_term_album ON collection_term(album_id);
CREATE INDEX IF NOT EXISTS collection_term_genre ON collection_term(genre_id);
CREATE INDEX IF NOT EXISTS collection_term_playlist ON collection_term(playlist_id);

ALTER TABLE collection DROP COLUMN liked_only;
