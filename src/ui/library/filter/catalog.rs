use std::sync::Arc;

use cntp_i18n::tr;
use gpui::{App, AppContext, Context, Entity, SharedString, Task};
use tracing::warn;

use crate::{
    library::{
        db::{FilterBounds, FilterOption, filter_options, filter_playlist_options, has_wildcard},
        scan::ScanEvent,
    },
    ui::{
        app::Pool,
        models::{LIKED_SONGS_PLAYLIST_ID, Models, PlaylistEvent},
    },
};

use super::FilterField;

/// An artist, album or genre that can be picked in a tag input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: i64,
    pub name: SharedString,
    pub detail: Option<SharedString>,
    /// Lowercased name used for matching.
    key: String,
}

impl From<FilterOption> for CatalogEntry {
    fn from(option: FilterOption) -> Self {
        Self {
            id: option.id,
            key: option.name.to_lowercase(),
            name: option.name.into(),
            detail: option.detail.map(SharedString::from),
        }
    }
}

#[derive(Clone, Default)]
pub struct CatalogData {
    artists: Vec<CatalogEntry>,
    albums: Vec<CatalogEntry>,
    genres: Vec<CatalogEntry>,
    playlists: Vec<CatalogEntry>,
    pub bounds: FilterBounds,
}

impl CatalogData {
    fn entries(&self, field: FilterField) -> &[CatalogEntry] {
        match field {
            FilterField::Artists => &self.artists,
            FilterField::Albums => &self.albums,
            FilterField::Genres => &self.genres,
            FilterField::Playlists => &self.playlists,
            _ => &[],
        }
    }

    pub fn count_matching(&self, field: FilterField, pattern: &str) -> usize {
        let pattern = pattern.trim().to_lowercase();
        self.entries(field)
            .iter()
            .filter(|entry| glob_matches(&pattern, &entry.key))
            .count()
    }

    /// Up to `limit` entries of `field` matching `query`, skipping ids in `exclude`. Entries
    /// starting with the query rank before those only containing it; otherwise the catalog's
    /// (alphabetical) order is kept. A query with wildcards must match whole names.
    pub fn search(
        &self,
        field: FilterField,
        query: &str,
        exclude: &[i64],
        limit: usize,
    ) -> Vec<CatalogEntry> {
        let query = query.trim().to_lowercase();
        let candidates = self
            .entries(field)
            .iter()
            .filter(|entry| !exclude.contains(&entry.id));

        if query.is_empty() {
            return candidates.take(limit).cloned().collect();
        }
        if has_wildcard(&query) {
            return candidates
                .filter(|entry| glob_matches(&query, &entry.key))
                .take(limit)
                .cloned()
                .collect();
        }

        let mut prefix = Vec::new();
        let mut contains = Vec::new();
        for entry in candidates {
            if entry.key.starts_with(&query) {
                prefix.push(entry);
                if prefix.len() == limit {
                    break;
                }
            } else if contains.len() < limit && entry.key.contains(&query) {
                contains.push(entry);
            }
        }

        prefix
            .into_iter()
            .chain(contains)
            .take(limit)
            .cloned()
            .collect()
    }
}

/// Both are expected to be lowercase.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(index) => rest = &rest[index + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

fn playlist_entry(option: FilterOption) -> CatalogEntry {
    if option.id == LIKED_SONGS_PLAYLIST_ID {
        CatalogEntry::from(FilterOption {
            name: tr!("LIKED_SONGS").to_string(),
            ..option
        })
    } else {
        option.into()
    }
}

/// Lazily loaded choices for the filter sidebars, refreshed after library scans.
pub struct FilterCatalog {
    data: Option<Arc<CatalogData>>,
    requested: bool,
    stale: bool,
    load_task: Option<Task<()>>,
    playlists_task: Option<Task<()>>,
}

impl FilterCatalog {
    pub(super) fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let scan_state = cx.global::<Models>().scan_state.clone();
            cx.observe(&scan_state, |this: &mut Self, state, cx| {
                if matches!(
                    state.read(cx),
                    ScanEvent::ScanCompleteIdle
                        | ScanEvent::ScanCompleteWatching
                        | ScanEvent::TargetedRescanComplete
                ) {
                    this.stale = true;
                    if this.requested {
                        this.load(cx);
                    }
                }
            })
            .detach();

            let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();
            cx.subscribe(
                &playlist_tracker,
                |this: &mut Self, _, _: &PlaylistEvent, cx| {
                    this.reload_playlists(cx);
                },
            )
            .detach();

            Self {
                data: None,
                requested: false,
                stale: true,
                load_task: None,
                playlists_task: None,
            }
        })
    }

    pub fn data(&self) -> Option<&Arc<CatalogData>> {
        self.data.as_ref()
    }

    /// Starts loading the catalog if it has not been loaded, or is out of date.
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        self.requested = true;
        if self.stale && self.load_task.is_none() {
            self.load(cx);
        }
    }

    /// Playlists change far more often than the rest of the catalog.
    fn reload_playlists(&mut self, cx: &mut Context<Self>) {
        if self.data.is_none() {
            return;
        }
        let pool = cx.global::<Pool>().0.clone();
        let task = crate::RUNTIME.spawn(async move { filter_playlist_options(&pool).await });

        self.playlists_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.playlists_task = None;
                match result {
                    Ok(Ok(playlists)) => {
                        let playlists: Vec<CatalogEntry> =
                            playlists.into_iter().map(playlist_entry).collect();
                        if let Some(data) = &mut this.data
                            && data.playlists != playlists
                        {
                            Arc::make_mut(data).playlists = playlists;
                            cx.notify();
                        }
                    }
                    Ok(Err(error)) => warn!("Failed to load filter playlists: {error:?}"),
                    Err(error) => warn!("Filter playlists task failed: {error:?}"),
                }
            })
            .ok();
        }));
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        let pool = cx.global::<Pool>().0.clone();
        let task = crate::RUNTIME.spawn(async move { filter_options(&pool).await });

        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.load_task = None;
                match result {
                    Ok(Ok(options)) => {
                        this.data = Some(Arc::new(CatalogData {
                            artists: options.artists.into_iter().map(Into::into).collect(),
                            albums: options.albums.into_iter().map(Into::into).collect(),
                            genres: options.genres.into_iter().map(Into::into).collect(),
                            playlists: options.playlists.into_iter().map(playlist_entry).collect(),
                            bounds: options.bounds,
                        }));
                        cx.notify();
                    }
                    Ok(Err(error)) => warn!("Failed to load filter options: {error:?}"),
                    Err(error) => warn!("Filter options task failed: {error:?}"),
                }
            })
            .ok();
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, name: &str) -> FilterOption {
        FilterOption {
            id,
            name: name.to_owned(),
            detail: None,
        }
    }

    #[test]
    fn search_ranks_prefix_matches_first() {
        let data = CatalogData {
            genres: vec![
                entry(1, "Alternative Rock"),
                entry(2, "Rock"),
                entry(3, "Rockabilly"),
                entry(4, "Jazz"),
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
            ..Default::default()
        };

        let ids = |results: Vec<CatalogEntry>| results.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(data.search(FilterField::Genres, "rock", &[], 10)),
            vec![2, 3, 1]
        );
        assert_eq!(
            ids(data.search(FilterField::Genres, "ROCK", &[2], 10)),
            vec![3, 1]
        );
        assert_eq!(
            ids(data.search(FilterField::Genres, "", &[1], 2)),
            vec![2, 3]
        );
        assert!(
            data.search(FilterField::Artists, "rock", &[], 10)
                .is_empty()
        );
    }

    #[test]
    fn search_with_wildcards_matches_whole_names() {
        let data = CatalogData {
            genres: vec![
                entry(1, "Alt Rock"),
                entry(2, "Alternative Rock"),
                entry(3, "Rock"),
                entry(4, "Rock & Roll"),
                entry(5, "Jazz"),
                entry(6, "Rockabilly"),
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
            ..Default::default()
        };

        let ids = |results: Vec<CatalogEntry>| results.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(data.search(FilterField::Genres, "*Rock*", &[], 10)),
            vec![1, 2, 3, 4, 6]
        );
        assert_eq!(
            ids(data.search(FilterField::Genres, "*rock", &[], 10)),
            vec![1, 2, 3]
        );
        assert_eq!(
            ids(data.search(FilterField::Genres, "Alt*Rock", &[], 10)),
            vec![1, 2]
        );
        assert_eq!(data.count_matching(FilterField::Genres, "Rock*"), 3);
    }

    #[test]
    fn glob_matching() {
        assert!(glob_matches("*", ""));
        assert!(glob_matches("rock", "rock"));
        assert!(!glob_matches("rock", "rocks"));
        assert!(glob_matches("r*k", "rock"));
        assert!(glob_matches("a*a", "aa"));
        assert!(!glob_matches("a*a", "a"));
        assert!(glob_matches("*b*b*", "abcbd"));
        assert!(!glob_matches("*b*b*", "abcd"));
    }
}
