use std::sync::Arc;

use gpui::{App, AppContext, Context, Entity, SharedString, Task};
use tracing::warn;

use crate::{
    library::{
        db::{FilterBounds, FilterOption, filter_options},
        scan::ScanEvent,
    },
    ui::{app::Pool, models::Models},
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

#[derive(Default)]
pub struct CatalogData {
    artists: Vec<CatalogEntry>,
    albums: Vec<CatalogEntry>,
    genres: Vec<CatalogEntry>,
    pub bounds: FilterBounds,
}

impl CatalogData {
    fn entries(&self, field: FilterField) -> &[CatalogEntry] {
        match field {
            FilterField::Artists => &self.artists,
            FilterField::Albums => &self.albums,
            FilterField::Genres => &self.genres,
            _ => &[],
        }
    }

    /// Up to `limit` entries of `field` matching `query`, skipping ids in `exclude`. Entries
    /// starting with the query rank before those only containing it; otherwise the catalog's
    /// (alphabetical) order is kept.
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

/// Lazily loaded choices for the filter sidebars, refreshed after library scans.
pub struct FilterCatalog {
    data: Option<Arc<CatalogData>>,
    requested: bool,
    stale: bool,
    load_task: Option<Task<()>>,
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

            Self {
                data: None,
                requested: false,
                stale: true,
                load_task: None,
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
}
