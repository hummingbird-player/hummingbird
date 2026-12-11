use gpui::*;

use super::{
    NavigationHistory,
    album_view::AlbumView,
    artist_view::ArtistView,
    collections::{CollectionKind, collection, collection_filter_state, collections},
    track_view::TrackView,
};

#[derive(Clone)]
enum CollectionContent {
    Albums(Entity<AlbumView>),
    Artists(Entity<ArtistView>),
    Tracks(Entity<TrackView>),
}

/// A named version of the albums, artists or tracks view, filtered by a saved collection.
pub struct CollectionView {
    id: i64,
    content: Option<CollectionContent>,
    nav_model: Entity<NavigationHistory>,
    initial_scroll_offset: Option<f32>,
}

impl CollectionView {
    pub(super) fn new(
        cx: &mut App,
        id: i64,
        nav_model: Entity<NavigationHistory>,
        initial_scroll_offset: Option<f32>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            // the collections may still be loading at startup
            let model = collections(cx);
            cx.observe(&model, |this: &mut Self, _, cx| {
                if this.content.is_none() {
                    this.build_content(cx);
                    cx.notify();
                }
            })
            .detach();

            let mut view = Self {
                id,
                content: None,
                nav_model,
                initial_scroll_offset,
            };
            view.build_content(cx);
            view
        })
    }

    fn build_content(&mut self, cx: &mut App) {
        let Some(collection) = collection(cx, self.id) else {
            return;
        };
        let filter_state = Some(collection_filter_state(cx, &collection));
        let offset = self.initial_scroll_offset;
        let nav = self.nav_model.clone();

        self.content = Some(match collection.kind {
            CollectionKind::Albums => {
                CollectionContent::Albums(AlbumView::new(cx, nav, offset, filter_state))
            }
            CollectionKind::Artists => {
                CollectionContent::Artists(ArtistView::new(cx, nav, offset, filter_state))
            }
            CollectionKind::Tracks => {
                CollectionContent::Tracks(TrackView::new(cx, offset, filter_state))
            }
        });
    }

    pub fn get_scroll_offset(&self, cx: &App) -> f32 {
        match &self.content {
            Some(CollectionContent::Albums(view)) => view.read(cx).get_scroll_offset(cx),
            Some(CollectionContent::Artists(view)) => view.read(cx).get_scroll_offset(cx),
            Some(CollectionContent::Tracks(view)) => view.read(cx).get_scroll_offset(cx),
            None => self.initial_scroll_offset.unwrap_or_default(),
        }
    }
}

impl Render for CollectionView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.content {
            Some(CollectionContent::Albums(view)) => view.clone().into_any_element(),
            Some(CollectionContent::Artists(view)) => view.clone().into_any_element(),
            Some(CollectionContent::Tracks(view)) => view.clone().into_any_element(),
            None => div().into_any_element(),
        };

        div().flex().flex_col().w_full().h_full().child(content)
    }
}
