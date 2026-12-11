//! The filterable list: what every view that lists *named things* (accounts,
//! vaults, queues, blobs, …) is built on.
//!
//! A [`ListNav`] knows where the user is in one such list and takes the keys
//! all of them share — movement, the `/` filter, `f` to star the row under
//! the cursor and `F` to show only the starred ones. A view opts in by
//!
//! 1. implementing [`Starrable`] for its rows (below, next to the others);
//! 2. listing what [`ListNav::narrow`] lets through;
//! 3. drawing with [`ListNav::rows`], and offering each key to
//!    [`ListNav::handle`] before looking at it itself.
//!
//! Tables of *events* (logs, runs, sessions) don't belong here: their rows
//! come and go, so there is nothing lasting to star. They use
//! [`crate::ui::rows`] directly.

use std::borrow::Cow;
use std::cell::Cell;

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::Frame;
use tui_input::Input;

use crate::azure;
use crate::config::Config;
use crate::ui::events::Action;
use crate::ui::rows::Rows;
use crate::ui::state::BlobRow;
use crate::ui::theme::Theme;

/// The `parent` of rows whose own id is already unique across Azure.
pub const OWN_ID: &str = "";

/// A row the user can mark as a favorite.
pub trait Starrable {
    /// The id this row's star is saved under in [`Config::favorites`]: its
    /// own id when it has one, otherwise its name qualified by `parent` — the
    /// cache key its list is stored under (a container's account, a tag's
    /// repository, …), so equal names in different places stay apart.
    fn star_id(&self, parent: &str) -> Cow<'_, str>;
}

impl<T: Starrable + ?Sized> Starrable for &T {
    fn star_id(&self, parent: &str) -> Cow<'_, str> {
        (**self).star_id(parent)
    }
}

/// Rows that carry an id of their own.
macro_rules! starred_by {
    ($($row:ty => $id:ident),+ $(,)?) => {$(
        impl Starrable for $row {
            fn star_id(&self, _parent: &str) -> Cow<'_, str> {
                Cow::Borrowed(&self.$id)
            }
        }
    )+};
}

/// Rows that only have a name, and the format that places it under its parent.
macro_rules! starred_under_parent {
    ($($row:ty => $format:literal),+ $(,)?) => {$(
        impl Starrable for $row {
            fn star_id(&self, parent: &str) -> Cow<'_, str> {
                Cow::Owned(format!($format, parent = parent, name = self.name))
            }
        }
    )+};
}

starred_by! {
    azure::subscriptions::Subscription => id,
    azure::resources::Resource => id,
    azure::apim::Api => id,
    azure::apim::Operation => id,
    azure::storage::StorageAccount => id,
    azure::registries::Registry => id,
    azure::cosmos::CosmosAccount => id,
    azure::cosmos::CosmosDatabase => id,
    azure::cosmos::CosmosContainer => id,
    azure::key_vault::KeyVault => id,
    azure::service_bus::ServiceBusNamespace => id,
    azure::service_bus::ServiceBusQueue => id,
    azure::service_bus::ServiceBusTopic => id,
    azure::service_bus::ServiceBusSubscription => id,
    azure::sql::SqlResource => id,
    azure::logic_apps::LogicApp => id,
    azure::app_registrations::AppRegistration => app_id,
}

starred_under_parent! {
    azure::storage::BlobContainer => "{parent}/blobServices/default/containers/{name}",
    azure::storage::StorageQueue => "{parent}/queueServices/default/queues/{name}",
    azure::registries::Repository => "{parent}/repositories/{name}",
    azure::registries::Tag => "{parent}:{name}",
    azure::key_vault::KeyVaultItem => "{parent}/{name}",
}

impl Starrable for BlobRow<'_> {
    fn star_id(&self, parent: &str) -> Cow<'_, str> {
        Cow::Owned(format!("{parent}/{}", self.full_name()))
    }
}

/// Does `text` contain `needle` (already lowercase), ignoring case? How most
/// lists match their `/` filter.
pub fn contains(text: &str, needle: &str) -> bool {
    text.to_lowercase().contains(needle)
}

/// What a key press on a list acts on. Owned, so the rows it was read from
/// are released before the handler mutates anything.
pub struct ListAt {
    /// How many rows are listed.
    pub len: usize,
    /// [`Starrable::star_id`] of the row under the cursor, if it has one.
    pub star_id: Option<String>,
}

/// Where the user is in one list: the cursor row, the table's scroll offset,
/// and what narrows the rows — the `/` filter and the `F` toggle.
#[derive(Clone, Default)]
pub struct ListNav {
    /// Index into the *narrowed* rows.
    pub cursor: usize,
    /// Persisted table scroll offset, so the window only scrolls when the
    /// cursor pushes against an edge (ratatui reconciles it during render).
    pub view_top: Cell<usize>,
    /// Case-insensitive filter text; empty shows every row.
    pub filter: Input,
    /// The filter box has focus — raw keystrokes flow into `filter`.
    pub filter_active: bool,
    /// List starred rows only.
    pub favorites_only: bool,
}

impl ListNav {
    /// Start over — top row, nothing narrowed — because the list is about to
    /// show something else.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `/`: open an empty filter box over the full list.
    fn start_filter(&mut self) {
        self.filter.reset();
        self.cursor = 0;
        self.filter_active = true;
    }

    /// The keys every list shares. `Some(consumed)` settles the key; `None`
    /// leaves it to the view.
    pub fn handle(&mut self, action: Action, at: ListAt, config: &mut Config) -> Option<bool> {
        let filter_box = crate::ui::views::filter_keys(
            action,
            &mut self.filter,
            &mut self.filter_active,
            &mut self.cursor,
        );
        if filter_box.is_some() {
            return filter_box;
        }
        match action {
            _ if crate::ui::views::move_cursor(action, &mut self.cursor, at.len) => {}
            Action::StartSearch => self.start_filter(),
            Action::ToggleFavorite => {
                let starred = at.star_id.map(|id| config.toggle_favorite(&id));
                if self.favorites_only && starred == Some(false) {
                    // The row just left the list; don't strand the cursor
                    // past the new end.
                    self.cursor = self.cursor.min(at.len.saturating_sub(2));
                }
            }
            Action::ToggleFavoritesOnly => {
                self.favorites_only = !self.favorites_only;
                self.cursor = 0;
            }
            _ => return None,
        }
        Some(true)
    }

    /// The test a row must pass to be listed. `matches` compares it with the
    /// `/` filter, handed over in lowercase; it isn't asked when that's empty.
    pub fn passes<'a, R: Starrable>(
        &self,
        parent: &'a str,
        config: &'a Config,
        matches: impl Fn(&R, &str) -> bool + 'a,
    ) -> impl Fn(&R) -> bool + 'a {
        let needle = self.filter.value().to_lowercase();
        let favorites_only = self.favorites_only;
        move |row| {
            (!favorites_only || config.is_favorite(&row.star_id(parent)))
                && (needle.is_empty() || matches(row, &needle))
        }
    }

    /// The `rows` this list shows — see [`Self::passes`].
    pub fn narrow<R: Starrable>(
        &self,
        rows: impl IntoIterator<Item = R>,
        parent: &str,
        config: &Config,
        matches: impl Fn(&R, &str) -> bool,
    ) -> Vec<R> {
        let passes = self.passes(parent, config, matches);
        rows.into_iter().filter(|row| passes(row)).collect()
    }

    /// What a key press acts on, given the narrowed `rows`.
    pub fn at<R: Starrable>(&self, rows: &[R], parent: &str) -> ListAt {
        ListAt {
            len: rows.len(),
            star_id: rows
                .get(self.cursor.min(rows.len().saturating_sub(1)))
                .map(|row| row.star_id(parent).into_owned()),
        }
    }

    /// The narrowed `rows`, as [`crate::ui::rows::render_list`] wants them.
    pub fn rows<'a, R: Starrable>(
        &'a self,
        rows: &'a [R],
        parent: &'a str,
        config: &'a Config,
    ) -> Rows<'a> {
        Rows {
            cursor: self.cursor.min(rows.len().saturating_sub(1)),
            len: rows.len(),
            view_top: &self.view_top,
            starred: Some(Box::new(move |i| {
                rows.get(i)
                    .is_some_and(|row| config.is_favorite(&row.star_id(parent)))
            })),
        }
    }

    /// Is something hiding rows right now?
    pub fn is_narrowed(&self) -> bool {
        self.favorites_only || !self.filter.value().is_empty()
    }

    /// Row count for the list's title: `· 3 of 12 ` while narrowed, `· 12 `
    /// otherwise, nothing before the first load.
    pub fn count_label(&self, total: Option<usize>, shown: usize) -> String {
        match total {
            Some(total) if self.is_narrowed() => format!("· {shown} of {total} "),
            Some(total) => format!("· {total} "),
            None => String::new(),
        }
    }

    /// Say in the title what is narrowing the list: `★ favorites /filter `.
    pub fn push_chips(&self, title: &mut Vec<Span<'_>>, theme: &Theme) {
        if self.favorites_only {
            title.push(Span::styled(
                "★ favorites ",
                Style::default().fg(theme.favorite),
            ));
        }
        crate::ui::views::push_filter_chip(title, self.filter_active, self.filter.value(), theme);
    }

    /// While the filter box has focus, draw it on the first row of `inner`.
    /// Returns what is left for the list body.
    pub fn filter_box(&self, frame: &mut Frame, inner: Rect, theme: &Theme) -> Rect {
        use ratatui::layout::{Constraint, Layout};
        if !self.filter_active {
            return inner;
        }
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
        crate::ui::views::filter_input_line(frame, parts[0], self.filter.value(), theme);
        parts[1]
    }

    /// Why a list with rows shows none of them. `what` names them, plural.
    pub fn empty_note(&self, what: &str) -> String {
        if !self.favorites_only {
            format!("no {what} match the current filter.")
        } else if self.filter.value().is_empty() {
            format!("no favorite {what}. press F to show all, then f on a row to add one.")
        } else {
            format!("no favorite {what} match the current filter.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Named {
        name: &'static str,
    }
    starred_under_parent! { Named => "{parent}/{name}" }

    static ROWS: [Named; 3] = [
        Named { name: "alpha" },
        Named { name: "beta" },
        Named { name: "gamma" },
    ];

    /// One list on screen: press keys on it, read back the rows it shows.
    #[derive(Default)]
    struct List {
        nav: ListNav,
        config: Config,
    }

    impl List {
        fn shown(&self) -> Vec<&'static Named> {
            self.nav.narrow(&ROWS, "p", &self.config, |row, needle| {
                contains(row.name, needle)
            })
        }
        fn names(&self) -> Vec<&'static str> {
            self.shown().iter().map(|row| row.name).collect()
        }
        fn press(&mut self, action: Action) -> Option<bool> {
            let at = self.nav.at(&self.shown(), "p");
            self.nav.handle(action, at, &mut self.config)
        }
    }

    #[test]
    fn f_stars_the_cursor_row_and_shift_f_narrows_to_starred_rows() {
        let mut list = List::default();
        list.press(Action::MoveDown);
        assert_eq!(list.press(Action::ToggleFavorite), Some(true));
        assert_eq!(list.config.favorites, ["p/beta"]);
        assert_eq!(list.names(), ["alpha", "beta", "gamma"]);

        assert_eq!(list.press(Action::ToggleFavoritesOnly), Some(true));
        assert_eq!(list.names(), ["beta"]);
        assert_eq!(list.nav.cursor, 0);
        assert_eq!(list.nav.count_label(Some(3), 1), "· 1 of 3 ");

        list.press(Action::ToggleFavoritesOnly);
        assert_eq!(list.names(), ["alpha", "beta", "gamma"]);
        list.press(Action::MoveDown);
        list.press(Action::ToggleFavorite);
        assert!(list.config.favorites.is_empty(), "f again unstars");
    }

    #[test]
    fn unstarring_the_last_favorite_shown_keeps_the_cursor_on_a_row() {
        let mut list = List::default();
        for action in [
            Action::ToggleFavorite,
            Action::GotoBottom,
            Action::ToggleFavorite,
            Action::ToggleFavoritesOnly,
            Action::GotoBottom,
        ] {
            list.press(action);
        }
        assert_eq!((list.names(), list.nav.cursor), (vec!["alpha", "gamma"], 1));
        list.press(Action::ToggleFavorite);
        assert_eq!((list.names(), list.nav.cursor), (vec!["alpha"], 0));

        // Down to nothing: f has no row to act on, and says nothing was lost.
        list.press(Action::ToggleFavorite);
        assert!(list.names().is_empty());
        assert_eq!(list.press(Action::ToggleFavorite), Some(true));
        assert!(list.config.favorites.is_empty());
        assert!(list.nav.empty_note("rows").starts_with("no favorite rows."));
    }

    #[test]
    fn favorites_and_the_filter_narrow_together() {
        let mut list = List::default();
        list.press(Action::ToggleFavorite); // alpha
        list.press(Action::MoveDown);
        list.press(Action::ToggleFavorite); // beta
        list.press(Action::ToggleFavoritesOnly);
        list.nav.filter = Input::new("BET".into());
        assert_eq!(list.names(), ["beta"]);
        list.nav.filter = Input::new("gam".into());
        assert!(list.names().is_empty(), "gamma matches but isn't starred");

        // Esc drops the filter; the favorites toggle stays.
        assert_eq!(list.press(Action::Back), Some(true));
        assert_eq!(list.names(), ["alpha", "beta"]);
    }

    #[test]
    fn keys_the_list_does_not_own_are_left_to_the_view() {
        let mut list = List::default();
        for action in [Action::OpenSelected, Action::Back, Action::Yank] {
            assert_eq!(list.press(action), None);
        }
    }
}
