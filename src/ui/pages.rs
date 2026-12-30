//! The pages a tab can show: lists of audios, the live streams, the
//! notifications, an audio's page with its comments, and a stream's room.

use super::*;
use crate::acc;
use crate::api::{Chat, Comment, Notification, Profile, Result};
use quiet_list::{QuietList, Select};

pub enum Kind {
    Feed(Source),
    Live,
    Notifications,
    Audio(String),
    Room(String),
}

#[derive(Clone)]
pub enum Item {
    Audio(Audio),
    Stream(Stream),
    /// A comment and how deeply it is nested in its thread.
    Comment(Comment, usize),
    Chat(Chat),
    Notification(Notification),
}

/// Whether the network in use has likes, which can't be taken back, rather
/// than favorites.
fn liking() -> bool {
    super::app().is_some_and(|app| !app.api().has(Feature::TakeBackFavorite))
}

/// How an audio's plays and favorites are counted on the network in use:
/// "12 plays, 3 favorites", or "12 views, 3 likes".
fn counts(audio: &Audio) -> String {
    let (plays, favorites) = if liking() {
        ("views", "likes")
    } else {
        ("plays", "favorites")
    };
    format!(
        "{} {plays}, {} {favorites}",
        audio.plays, audio.favorite_count
    )
}

fn name_of(user: &Option<User>) -> &str {
    user.as_ref()
        .map_or("someone", |user| user.display_name.as_str())
}

impl Item {
    fn id(&self) -> &str {
        match self {
            Item::Audio(audio) => &audio.id,
            Item::Stream(stream) => &stream.id,
            Item::Comment(comment, _) => &comment.id,
            Item::Chat(chat) => &chat.id,
            Item::Notification(notification) => &notification.id,
        }
    }

    fn author_id(&self) -> Option<&str> {
        match self {
            Item::Audio(audio) => audio.user.as_ref().map(|user| user.id.as_str()),
            Item::Stream(stream) => stream.user.as_ref().map(|user| user.id.as_str()),
            Item::Comment(comment, _) => Some(&comment.user.id),
            Item::Chat(chat) => Some(&chat.user.id),
            Item::Notification(notification) => {
                notification.actor.as_ref().map(|user| user.id.as_str())
            }
        }
    }

    /// The row's text, ending " (playing)" or " (paused)" for whatever is
    /// in the player.
    fn label(&self) -> String {
        let marker = PLAYING.with(|playing| match &*playing.borrow() {
            Some((id, paused)) if id == self.id() => {
                if *paused {
                    " (paused)"
                } else {
                    " (playing)"
                }
            }
            _ => "",
        });
        self.plain_label() + marker
    }

    fn plain_label(&self) -> String {
        match self {
            Item::Audio(audio) => format!(
                "{}, by {}, {}, {}{}",
                audio.title,
                name_of(&audio.user),
                ago(audio.created_at),
                counts(audio),
                match (audio.is_favorited == Some(true), liking()) {
                    (false, _) => "",
                    (true, false) => ", in your favorites",
                    (true, true) => ", liked by you",
                }
            ),
            Item::Stream(stream) => format!(
                "Live: {}, by {}, {} listening",
                stream.title,
                name_of(&stream.user),
                stream.active_listeners
            ),
            Item::Comment(comment, depth) => format!(
                "{}{}: {}, {}",
                if *depth > 0 { "Reply, " } else { "" },
                comment.user.display_name,
                comment.content,
                ago(comment.created_at)
            ),
            Item::Chat(chat) => format!("{}: {}", chat.user.display_name, chat.content),
            Item::Notification(notification) => notification_label(notification),
        }
    }
}

thread_local! {
    /// The id of the audio or stream in the player, and whether it is paused.
    static PLAYING: RefCell<Option<(String, bool)>> = const { RefCell::new(None) };
}

/// Records what the player is doing and brings the rows that show it, or
/// showed what was playing before, up to date.
pub fn set_playing(app: &App, state: Option<(String, bool)>) {
    let previous = PLAYING.with(|playing| playing.borrow().clone());
    if previous == state {
        return;
    }
    PLAYING.with(|playing| *playing.borrow_mut() = state.clone());
    let changed = [previous, state].map(|state| state.map(|(id, _)| id));
    for stack in &app.tabs {
        for page in stack.borrow().iter() {
            let shown = page
                .st
                .borrow()
                .items
                .iter()
                .any(|item| changed.iter().flatten().any(|id| id == item.id()));
            if shown {
                page.show_rows(Select::Keep);
            }
        }
    }
}

fn notification_label(n: &Notification) -> String {
    let actor = name_of(&n.actor);
    let title = n.target["title"].as_str().unwrap_or("something");
    let text = match (n.kind.as_str(), n.target_type.as_str()) {
        ("comment", _) => format!(
            "{actor} commented on {}: {}",
            n.target["audio"]["title"].as_str().unwrap_or("an audio"),
            n.target["content"].as_str().unwrap_or_default()
        ),
        ("favorite", _) => format!("{actor} favorited {title}"),
        ("upload", "stream") => format!("{actor} went live: {title}"),
        ("upload", _) => format!("{actor} uploaded {title}"),
        _ => format!(
            "{}: {}",
            n.metadata["title"].as_str().unwrap_or("System"),
            n.metadata["content"].as_str().unwrap_or_default()
        ),
    };
    format!(
        "{text}, {}{}",
        ago(n.created_at),
        if n.read_at.is_none() { ", new" } else { "" }
    )
}

#[derive(Default)]
pub struct State {
    pub items: Vec<Item>,
    pub loaded: bool,
    loading: bool,
    error: Option<String>,
    next_page: u32,
    has_more: bool,
    /// The audio an audio page is about.
    audio: Option<Audio>,
    /// The person a profile page is about.
    profile: Option<Profile>,
    /// Whether the signed-in user subscribes to the uploader or profile.
    subscribed: bool,
    /// Whether the signed-in user is told about new comments on the audio.
    following: bool,
    /// The comment being replied to: its id and its author's name.
    reply_to: Option<(String, String)>,
    /// Whether the signed-in user may edit or delete the page's audio, and
    /// how many edits they have left (`None` for no limit).
    can_edit: bool,
    remaining_edits: Option<i64>,
    /// Set once the user has been told this feed has new posts, so they
    /// are told once rather than at every check.
    told_new: bool,
}

pub struct Page {
    pub id: u64,
    pub tab: usize,
    pub kind: Kind,
    pub panel: Panel,
    /// Rows are keyed by their item's id; an empty list shows one placeholder
    /// row, keyed by an empty string.
    pub list: QuietList<String>,
    details: Option<TextCtrl>,
    pub input: Option<TextCtrl>,
    favorite: Option<Button>,
    subscribe: Option<Button>,
    more: Option<Button>,
    pub st: RefCell<State>,
}

impl Page {
    fn selected(&self) -> Option<usize> {
        let id = self.list.selected()?;
        self.st.borrow().items.iter().position(|item| item.id() == id)
    }

    fn selected_item(&self) -> Option<Item> {
        self.selected()
            .and_then(|index| self.st.borrow().items.get(index).cloned())
    }

    /// The row a screen reader finds in an empty list, which it would
    /// otherwise announce as "unknown".
    fn placeholder(&self) -> String {
        let st = self.st.borrow();
        if st.loading {
            return "Loading".to_string();
        }
        if let Some(error) = &st.error {
            return error.clone();
        }
        match self.kind {
            Kind::Feed(_) => "Nothing here yet",
            Kind::Live => "Nobody is live right now",
            Kind::Notifications => "No notifications",
            Kind::Audio(_) => "No comments yet",
            Kind::Room(_) => "No messages yet",
        }
        .to_string()
    }

    /// Shows a new set of rows, selecting the item with id `keep`, or the
    /// first row.
    fn refill(&self, keep: Option<String>) {
        self.show_rows(keep.map_or(Select::Start, Select::Key));
    }

    /// Gives the list the items as they are now. With `Select::Keep` the user
    /// stays on their row and hears nothing, however the rows changed.
    pub fn show_rows(&self, select: Select<String>) {
        let rows: Vec<(String, String)> = {
            let st = self.st.borrow();
            st.items
                .iter()
                .map(|item| (item.id().to_string(), item.label()))
                .collect()
        };
        let rows = if rows.is_empty() {
            vec![(String::new(), self.placeholder())]
        } else {
            rows
        };
        self.list.update_labelled(rows, select);
    }

    /// Changes an audio wherever this page shows it.
    fn patch_audio(&self, audio_id: &str, change: impl Fn(&mut Audio)) {
        let mut shown = false;
        {
            let mut st = self.st.borrow_mut();
            if let Some(audio) = st.audio.as_mut().filter(|audio| audio.id == audio_id) {
                change(audio);
            }
            for item in &mut st.items {
                if let Item::Audio(audio) = item
                    && audio.id == audio_id
                {
                    change(audio);
                    shown = true;
                }
            }
        }
        if shown {
            self.show_rows(Select::Keep);
        }
        self.update_buttons();
    }

    fn update_buttons(&self) {
        let st = self.st.borrow();
        if let (Some(button), Some(audio)) = (&self.favorite, &st.audio) {
            button.set_label(match (audio.is_favorited == Some(true), liking()) {
                (true, false) => "Remove favorite",
                (false, false) => "Favorite",
                (true, true) => "Liked",
                (false, true) => "Like",
            });
        }
        if let Some(button) = &self.subscribe {
            button.set_label(if st.subscribed {
                "Unsubscribe"
            } else {
                "Subscribe"
            });
        }
    }
}

fn with_page(id: u64, action: impl FnOnce(&Rc<App>, &Rc<Page>)) {
    if let Some(app) = super::app()
        && let Some(page) = app.find_page(id)
    {
        action(&app, &page);
    }
}

/// Builds a page and shows it on top of `tab`.
pub fn open(app: &Rc<App>, tab: usize, kind: Kind) -> Rc<Page> {
    let id = app.new_page_id();
    let panel = Panel::builder(&app.w.tab_panels[tab]).build();
    // Hidden until it's built: a quiet list can't be made in a window that's
    // already showing.
    panel.hide();
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    let label = |text: &str| {
        let label = StaticText::builder(&panel).with_label(text).build();
        sizer.add(
            &label,
            0,
            SizerFlag::Left | SizerFlag::Right | SizerFlag::Top,
            6,
        );
    };
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    let button = |text: &str, command: Id| {
        let button = Button::builder(&panel).with_label(text).build();
        button.on_click(move |_| {
            if let Some(app) = super::app() {
                dispatch(&app, command);
            }
        });
        row.add(&button, 0, SizerFlag::All, 4);
        button
    };

    let has_details = matches!(
        kind,
        Kind::Audio(_) | Kind::Room(_) | Kind::Feed(Source::User(_))
    );
    let details = has_details.then(|| {
        label("Details");
        let details = TextCtrl::builder(&panel)
            .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly)
            .build();
        acc::name(&details, "Details");
        sizer.add(&details, 1, SizerFlag::Expand | SizerFlag::All, 6);
        details
    });

    let (mut favorite, mut subscribe, mut more) = (None, None, None);
    let list_name = match &kind {
        Kind::Audio(_) => {
            button("Play or pause", ID_PAGE_PLAY);
            favorite = Some(button(
                if liking() { "Like" } else { "Favorite" },
                ID_PAGE_FAVORITE,
            ));
            more = Some(button("More", ID_PAGE_MORE));
            "Comments".to_string()
        }
        Kind::Room(_) => {
            button("Play or stop the stream's audio", ID_PAGE_PLAY);
            button("Leave stream", ID_LEAVE);
            "Chat".to_string()
        }
        Kind::Feed(Source::User(_)) => {
            if app.api().has(Feature::Subscriptions) {
                subscribe = Some(button("Subscribe", ID_PAGE_SUBSCRIBE));
            }
            "Uploads".to_string()
        }
        Kind::Feed(Source::Home) => "Audios".to_string(),
        Kind::Feed(Source::Subscriptions) => "From your subscriptions".to_string(),
        Kind::Feed(Source::Favorites) => "Your favorites".to_string(),
        Kind::Feed(Source::Search(text)) => format!("Results for {text}"),
        Kind::Live => "Live streams".to_string(),
        Kind::Notifications => "Notifications".to_string(),
    };
    sizer.add_sizer(&row, 0, SizerFlag::Left | SizerFlag::Right, 2);

    if matches!(kind, Kind::Feed(Source::Home)) {
        label("Sort by");
        let sorts = app.api().sorts();
        let last = sorts.len() as u32 - 1;
        let sort = Choice::builder(&panel)
            .with_choices(sorts.iter().map(|name| name.to_string()).collect())
            .with_selection(Some(app.cfg.borrow().sort.min(last)))
            .build();
        acc::name(&sort, "Sort by");
        sizer.add(&sort, 0, SizerFlag::All, 6);
        sort.on_selection_changed(move |event| {
            let chosen = event.get_selection().unwrap_or(0).max(0) as u32;
            with_page(id, |app, page| {
                app.cfg.borrow_mut().sort = chosen;
                load(app, page, false);
            });
        });
    }

    // The label is created immediately before the list, where screen readers
    // look for it.
    label(&list_name);
    let list = QuietList::new(&panel, &list_name);
    sizer.add(&list, 2, SizerFlag::Expand | SizerFlag::All, 6);
    list.on_activate(move || with_page(id, activate));
    list.on_selection_changed(move || with_page(id, load_more_at_end));
    list.on_context_menu(move || with_page(id, show_item_menu));

    let input = match &kind {
        Kind::Audio(_) => Some(("Write a comment", TextCtrlStyle::MultiLine)),
        Kind::Room(_) => Some(("Write a message", TextCtrlStyle::Default)),
        _ => None,
    }
    .map(|(name, style)| {
        label(name);
        let input = TextCtrl::builder(&panel).with_style(style).build();
        acc::name(&input, name);
        sizer.add(&input, 0, SizerFlag::Expand | SizerFlag::All, 6);
        input
    });
    panel.set_sizer(sizer, true);

    let focus_details = matches!(kind, Kind::Audio(_));
    let page = Rc::new(Page {
        id,
        tab,
        kind,
        panel,
        list,
        details,
        input,
        favorite,
        subscribe,
        more,
        st: RefCell::new(State::default()),
    });
    page.refill(None);
    let visible = tab == app.current_tab();
    page.panel.show(true);
    app.push(page.clone());
    if visible {
        ensure_loaded(app, &page);
        match &page.details {
            Some(details) if focus_details => details.set_focus(),
            _ => page.list.set_focus(),
        }
    }
    page
}

pub fn ensure_loaded(app: &Rc<App>, page: &Rc<Page>) {
    if !page.st.borrow().loaded {
        load(app, page, false);
    }
}

/// Marks every list of audios out of date, as after posting one. A list
/// that is showing reloads now; the rest reload when next shown.
pub fn refresh_feeds(app: &Rc<App>) {
    for stack in &app.tabs {
        for page in stack.borrow().iter() {
            if matches!(page.kind, Kind::Feed(_)) {
                page.st.borrow_mut().loaded = false;
            }
        }
    }
    if let Some(page) = app.current() {
        ensure_loaded(app, &page);
    }
}

/// Looks at the feed on screen for anything new, as Ramblio does every few
/// minutes. Rows already in the list get their current counts and ages. New
/// posts are not put in, which would move the list under the user: they are
/// told once, and F5 shows them.
pub fn check_feed(app: &Rc<App>) {
    let Some(page) = app.current() else { return };
    let Kind::Feed(source) = &page.kind else {
        return;
    };
    let sort = app.cfg.borrow().sort as usize;
    let random = matches!(source, Source::Home) && app.api().sort_is_random(sort);
    let busy = {
        let st = page.st.borrow();
        !st.loaded || st.loading || st.error.is_some()
    };
    // A search is not a feed, and a random list is different every time.
    if busy || random || matches!(source, Source::Search(_)) {
        return;
    }
    let newest_first = !matches!(source, Source::Home) || sort == 0;
    let (id, source) = (page.id, source.clone());
    background(
        app,
        move |api| api.listing(&source, sort, 1),
        move |app, result| {
            let (Ok(listing), Some(page)) = (result, app.find_page(id)) else {
                return;
            };
            let fresh: Vec<Item> = listing
                .streams
                .into_iter()
                .map(Item::Stream)
                .chain(listing.audios.into_iter().map(Item::Audio))
                .collect();
            let (updated, new_audio, new_stream, tell) = {
                let mut st = page.st.borrow_mut();
                if st.loading {
                    return;
                }
                let (mut new_audio, mut new_stream, mut updated) = (false, false, false);
                for item in fresh {
                    match st.items.iter().position(|old| old.id() == item.id()) {
                        Some(index) => {
                            st.items[index] = item;
                            updated = true;
                        }
                        None if matches!(item, Item::Stream(_)) => new_stream = true,
                        None => new_audio = true,
                    }
                }
                let tell = (new_audio || new_stream) && !st.told_new;
                st.told_new |= tell;
                (updated, new_audio, new_stream, tell)
            };
            // The quiet list doesn't read the selected row out again.
            if updated {
                page.show_rows(Select::Keep);
            }
            if tell && app.current().is_some_and(|current| current.id == id) {
                app.sound(if new_audio { "app/new-audio" } else { "app/live-alert" });
                app.notify(match (new_audio, new_stream, newest_first) {
                    (true, _, true) => "New audios. Press F5 to show them.",
                    (true, _, false) => "This list has changed. Press F5 to update it.",
                    (false, _, _) => "A stream has gone live. Press F5 to show it.",
                });
            }
        },
    );
}

/// Adds the items that aren't there yet. New posts push older ones onto the
/// next page, so the site can send one again when more are loaded.
fn add_new(items: &mut Vec<Item>, more: impl Iterator<Item = Item>) {
    for item in more {
        if !items.iter().any(|old| old.id() == item.id()) {
            items.push(item);
        }
    }
}

fn flatten(comments: Vec<Comment>, depth: usize, into: &mut Vec<Item>) {
    for mut comment in comments {
        let replies = comment.replies.take().unwrap_or_default();
        into.push(Item::Comment(comment, depth));
        flatten(replies, depth + 1, into);
    }
}

/// Finishes a load: records the outcome on the page if it is still open.
fn finish<T>(app: &Rc<App>, id: u64, result: Result<T>, apply: impl FnOnce(&Rc<Page>, T)) {
    let Some(page) = app.find_page(id) else {
        return;
    };
    {
        let mut st = page.st.borrow_mut();
        st.loading = false;
        st.loaded = true;
        st.error = result.as_ref().err().cloned();
    }
    match result {
        Ok(value) => apply(&page, value),
        Err(error) => {
            page.refill(None);
            if app.current().is_some_and(|current| current.id == id) {
                app.notify(&error);
            }
        }
    }
}

/// Why a page can't be shown on the network in use, if it can't.
fn unavailable(app: &App, kind: &Kind) -> Option<&'static str> {
    let api = app.api();
    match kind {
        Kind::Feed(Source::Subscriptions) if !api.has(Feature::Subscriptions) => {
            Some("AnyAudio doesn't have subscriptions")
        }
        Kind::Notifications if !api.has(Feature::Notifications) => {
            Some("AnyAudio doesn't have notifications")
        }
        Kind::Live if api.network() == Network::AnyAudio => {
            Some("Pubseed can't show AnyAudio's live streams yet")
        }
        _ => None,
    }
}

/// Loads a page from the site: from the start, or the next page of a feed.
pub fn load(app: &Rc<App>, page: &Rc<Page>, more: bool) {
    if matches!(page.kind, Kind::Room(_)) || page.st.borrow().loading {
        return;
    }
    // Said in the list straight away, rather than asking the site.
    if let Some(reason) = unavailable(app, &page.kind) {
        {
            let mut st = page.st.borrow_mut();
            st.loaded = true;
            st.error = Some(reason.to_string());
        }
        page.refill(None);
        return;
    }
    page.st.borrow_mut().loading = true;
    let id = page.id;
    let keep = page.selected_item().map(|item| item.id().to_string());
    if page.st.borrow().items.is_empty() {
        page.refill(None);
    }
    match &page.kind {
        Kind::Feed(source) => {
            let source = source.clone();
            let sort = app.cfg.borrow().sort as usize;
            let number = if more { page.st.borrow().next_page } else { 1 };
            background(
                app,
                move |api| api.listing(&source, sort, number),
                move |app, result| {
                    finish(app, id, result, |page, listing| {
                        app.set_user(listing.user);
                        let added = {
                            let mut st = page.st.borrow_mut();
                            if !more {
                                st.items.clear();
                                st.told_new = false;
                            }
                            let before = st.items.len();
                            add_new(
                                &mut st.items,
                                (listing.streams.into_iter().map(Item::Stream))
                                    .chain(listing.audios.into_iter().map(Item::Audio)),
                            );
                            st.has_more = listing.has_more;
                            st.next_page = number + 1;
                            if let Some(profile) = listing.profile {
                                st.subscribed = profile.is_subscribed;
                                st.profile = Some(profile);
                            }
                            st.items.len() - before
                        };
                        if more {
                            page.show_rows(Select::Keep);
                            app.notify(&format!("{added} more"));
                        } else {
                            page.refill(keep);
                            show_profile(page);
                        }
                    });
                },
            );
        }
        Kind::Live => background(
            app,
            |api| api.live(),
            move |app, result| {
                finish(app, id, result, |page, listing| {
                    app.set_user(listing.user);
                    page.st.borrow_mut().items =
                        listing.streams.into_iter().map(Item::Stream).collect();
                    page.refill(keep);
                });
            },
        ),
        Kind::Notifications => background(
            app,
            |api| api.notifications(),
            move |app, result| {
                finish(app, id, result, |page, notifications| {
                    page.st.borrow_mut().items =
                        notifications.into_iter().map(Item::Notification).collect();
                    page.refill(keep);
                    // Loading them marks them all read on the site.
                    set_tab_count(app, TAB_NOTIFICATIONS, 0);
                });
            },
        ),
        Kind::Audio(audio_id) => {
            let audio_id = audio_id.clone();
            background(
                app,
                move |api| api.audio(&audio_id),
                move |app, result| {
                    finish(app, id, result, |page, loaded| {
                        let audio = loaded.audio;
                        let text = format!(
                            "{}\r\nBy {}\r\nUploaded {}. {}.\r\n\r\n{}",
                            audio.title,
                            name_of(&audio.user),
                            ago(audio.created_at),
                            counts(&audio),
                            audio.description
                        );
                        let heading = format!("{}, by {}", audio.title, name_of(&audio.user));
                        {
                            let mut st = page.st.borrow_mut();
                            st.items.clear();
                            flatten(loaded.comments, 0, &mut st.items);
                            st.audio = Some(audio);
                            st.subscribed = loaded.is_subscribed;
                            st.following = loaded.is_following;
                            st.can_edit = loaded.can_edit;
                            st.remaining_edits = loaded.remaining_edits;
                        }
                        if let Some(details) = &page.details {
                            details.set_value(&text);
                        }
                        page.update_buttons();
                        page.refill(keep);
                        if app.current().is_some_and(|current| current.id == id) {
                            app.notify(&heading);
                        }
                    });
                },
            );
        }
        Kind::Room(_) => {}
    }
}

fn show_profile(page: &Page) {
    let text = {
        let st = page.st.borrow();
        let Some(profile) = &st.profile else { return };
        let live = match &profile.stream {
            Some(stream) => format!("Live now: {}\r\n", stream.title),
            None => String::new(),
        };
        // AnyAudio has no subscribers; people like each other instead.
        let followers = match (profile.subscribers, liking()) {
            (count, _) if count < 0 => String::new(),
            (count, true) => format!("{count} likes\r\n"),
            (count, false) => format!("{count} subscribers\r\n"),
        };
        format!(
            "{}\r\n@{}\r\n{followers}{live}\r\n{}",
            profile.user.display_name, profile.user.name, profile.user.bio
        )
    };
    if let Some(details) = &page.details {
        details.set_value(&text);
    }
    page.update_buttons();
}

fn load_more_at_end(app: &Rc<App>, page: &Rc<Page>) {
    let (at_end, has_more) = {
        let st = page.st.borrow();
        let last = !st.items.is_empty() && page.selected() == Some(st.items.len() - 1);
        (last && !st.loading, st.has_more)
    };
    if !at_end || !matches!(page.kind, Kind::Feed(_)) {
        return;
    }
    if has_more {
        app.notify("Loading more");
        load(app, page, true);
    } else {
        // Said after the row rather than over it, as Ramblio's comes once
        // it has asked for more and found none.
        app.w.status.set_status_text("No more audios", 0);
        app.announce("No more audios", false);
    }
}

/// Fills a stream's room with what was fetched when joining it.
pub fn show_room(page: &Page, stream: &Stream, chats: Vec<Chat>) {
    if let Some(details) = &page.details {
        details.set_value(&format!(
            "{}\r\nLive stream by {}\r\n\r\n{}",
            stream.title,
            name_of(&stream.user),
            stream.description
        ));
    }
    {
        let mut st = page.st.borrow_mut();
        st.loaded = true;
        st.items = chats.into_iter().map(Item::Chat).collect();
    }
    page.refill(None);
}

pub fn append_chat(page: &Page, chat: Chat) {
    page.st.borrow_mut().items.push(Item::Chat(chat));
    page.show_rows(Select::Keep);
}

pub fn remove_item(page: &Page, item_id: &str) {
    let index = page
        .st
        .borrow()
        .items
        .iter()
        .position(|item| item.id() == item_id);
    if let Some(index) = index {
        page.st.borrow_mut().items.remove(index);
        // The selection moves to the row that took its place.
        page.show_rows(Select::Keep);
    }
}

/// Enter on a row: the main thing to do with it.
pub fn activate(app: &Rc<App>, page: &Rc<Page>) {
    match page.selected_item() {
        Some(Item::Audio(audio)) => {
            open(app, page.tab, Kind::Audio(audio.id));
        }
        Some(Item::Stream(stream)) => live::join(app, &stream.id),
        Some(Item::Comment(comment, _)) => {
            if !app.api().has(Feature::Replies) {
                if let Some(input) = &page.input {
                    app.notify("AnyAudio's comments have no replies. Write a comment here.");
                    input.set_focus();
                }
            } else if let Some(input) = &page.input {
                app.notify(&format!(
                    "Replying to {}. Escape cancels.",
                    comment.user.display_name
                ));
                page.st.borrow_mut().reply_to = Some((comment.id, comment.user.display_name));
                input.set_focus();
            }
        }
        Some(Item::Notification(n)) => {
            let comment_audio = n.target["audio"]["id"]
                .as_str()
                .or(n.metadata["audioId"].as_str());
            match (
                n.target_type.as_str(),
                comment_audio,
                n.target["id"].as_str(),
            ) {
                ("comment", Some(audio_id), _) => {
                    open(app, page.tab, Kind::Audio(audio_id.to_string()));
                }
                ("audio", _, Some(audio_id)) => {
                    open(app, page.tab, Kind::Audio(audio_id.to_string()));
                }
                ("stream", _, Some(stream_id)) => live::join(app, stream_id),
                _ => app.notify("There is nothing to open for this notification"),
            }
        }
        Some(Item::Chat(_)) | None => {}
    }
}

/// Space on a row.
pub fn play_selected(app: &Rc<App>, page: &Rc<Page>) {
    match page.selected_item() {
        Some(Item::Audio(audio)) => playback::play_or_toggle(app, audio),
        Some(Item::Stream(stream)) => live::join(app, &stream.id),
        _ => playback::toggle(app),
    }
}

/// Escape while replying: stops replying. Returns whether there was a reply.
pub fn cancel_reply(app: &App, page: &Page) -> bool {
    let was_replying = page.st.borrow_mut().reply_to.take().is_some();
    if was_replying {
        app.notify("Reply cancelled");
        page.list.set_focus();
    }
    was_replying
}

/// Enter in the text field: posts the comment or sends the chat message.
pub fn submit(app: &Rc<App>, page: &Rc<Page>) {
    let Some(input) = &page.input else { return };
    let text = input.get_value().trim().to_string();
    if text.is_empty() {
        return;
    }
    let id = page.id;
    match &page.kind {
        Kind::Audio(audio_id) => {
            let audio_id = audio_id.clone();
            let parent = page
                .st
                .borrow()
                .reply_to
                .as_ref()
                .map(|(comment_id, _)| comment_id.clone());
            background(
                app,
                move |api| api.add_comment(&audio_id, &text, parent.as_deref()),
                move |app, result| match result {
                    Err(error) => app.notify(&error),
                    Ok(()) => with_page(id, |app, page| {
                        if let Some(input) = &page.input {
                            input.set_value("");
                        }
                        page.st.borrow_mut().reply_to = None;
                        app.notify("Comment posted");
                        load(app, page, false);
                    }),
                },
            );
        }
        Kind::Room(stream_id) => {
            let stream_id = stream_id.clone();
            input.set_value("");
            background(
                app,
                move |api| api.send_chat(&stream_id, &text),
                |app, result| match result {
                    Err(error) => app.notify(&error),
                    Ok(_) => app.sound("live/chat-sent"),
                },
            );
        }
        _ => {}
    }
}

/// The Applications key or Shift+F10: everything the selected row can do.
fn show_item_menu(app: &Rc<App>, page: &Rc<Page>) {
    let Some(item) = page.selected_item().filter(|_| page.list.has_focus()) else {
        return;
    };
    let menu = Menu::builder();
    let mut menu = match &item {
        Item::Audio(audio) => menu
            .append_item(ID_ITEM_PLAY, "&Play or pause\tSpace", "")
            .append_item(ID_ITEM_PLAY_ALL, "Play all &from here", "")
            .append_item(ID_ITEM_OPEN, "&Open\tEnter", "")
            .append_item(
                ID_ITEM_FAVORITE,
                match (audio.is_favorited == Some(true), liking()) {
                    (true, false) => "Remove fa&vorite",
                    (false, false) => "Fa&vorite",
                    (true, true) => "Liked",
                    (false, true) => "&Like",
                },
                "",
            )
            .append_item(ID_ITEM_COPY_LINK, "Copy &link", "")
            .append_item(ID_ITEM_SAVE, "S&ave audio...", "")
            .append_item(ID_ITEM_PROFILE, "View p&rofile", ""),
        Item::Stream(_) => menu
            .append_item(ID_ITEM_OPEN, "&Join\tEnter", "")
            .append_item(ID_ITEM_COPY_LINK, "Copy &link", "")
            .append_item(ID_ITEM_PROFILE, "View p&rofile", ""),
        Item::Comment(comment, depth) => {
            let mut menu = if app.api().has(Feature::Replies) {
                menu.append_item(ID_ITEM_OPEN, "&Reply\tEnter", "")
            } else {
                menu
            };
            if *depth > 0 {
                menu =
                    menu.append_item(ID_ITEM_GO_TO_PARENT, "&Go to the comment it replies to", "");
            }
            let menu = menu
                .append_item(ID_ITEM_COPY_TEXT, "&Copy text", "")
                .append_item(ID_ITEM_PROFILE, "View p&rofile", "");
            let mine = app
                .user
                .borrow()
                .as_ref()
                .is_some_and(|user| user.id == comment.user.id);
            if mine {
                menu.append_item(ID_ITEM_DELETE, "&Delete\tDelete", "")
            } else {
                menu
            }
        }
        Item::Chat(_) => menu
            .append_item(ID_ITEM_COPY_TEXT, "&Copy text", "")
            .append_item(ID_ITEM_PROFILE, "View p&rofile", ""),
        Item::Notification(_) => menu
            .append_item(ID_ITEM_OPEN, "&Open\tEnter", "")
            .append_item(ID_ITEM_DELETE, "&Delete\tDelete", "")
            .append_item(ID_ITEM_CLEAR_ALL, "C&lear all...", ""),
    };
    let links = row_links(&item);
    for (index, url) in links.iter().enumerate() {
        let label = if links.len() == 1 {
            "Open lin&k".to_string()
        } else {
            format!("Open link {}: {url}", index + 1)
        };
        menu = menu.append_item(ID_ITEM_LINK_FIRST + index as Id, &label, "");
    }
    if let Item::Audio(audio) = &item
        && is_own(app, audio)
    {
        menu = menu.append_item(ID_ITEM_EDIT, "&Edit...", "").append_item(
            ID_ITEM_DELETE,
            "&Delete\tDelete",
            "",
        );
    }
    let mut menu = menu.build();
    page.list.popup_menu(&mut menu);
}

fn show_more_menu(app: &App, page: &Page) {
    let (Some(button), Some(uploader)) = (
        &page.more,
        page.st
            .borrow()
            .audio
            .as_ref()
            .map(|a| name_of(&a.user).to_string()),
    ) else {
        return;
    };
    let subscribe = if page.st.borrow().subscribed {
        format!("Un&subscribe from {uploader}")
    } else {
        format!("&Subscribe to {uploader}")
    };
    let mut menu = Menu::builder();
    if app.api().has(Feature::Subscriptions) {
        menu = menu.append_item(ID_PAGE_SUBSCRIBE, &subscribe, "");
    }
    if app.api().has(Feature::CommentNotifications) {
        menu = menu.append_item(
            ID_PAGE_COMMENT_NOTIFICATIONS,
            &format!(
                "Comment &notifications: {}",
                on_off(page.st.borrow().following)
            ),
            "",
        );
    }
    let mut menu = menu
        .append_item(ID_PAGE_PROFILE, "View p&rofile", "")
        .append_item(ID_PAGE_COPY_LINK, "Copy &link", "")
        .append_item(ID_PAGE_SAVE, "S&ave audio...", "")
        .append_item(ID_PAGE_BROWSER, "Open in your &browser", "");
    if page.st.borrow().can_edit {
        menu = menu.append_item(ID_PAGE_EDIT, "&Edit...", "").append_item(
            ID_PAGE_DELETE,
            "&Delete...",
            "",
        );
    }
    let mut menu = menu.build();
    button.popup_menu(&mut menu, None);
}

fn toggle_favorite(app: &Rc<App>, page: &Page, audio: Audio) {
    let favorite = audio.is_favorited != Some(true);
    let liking = liking();
    if liking && !favorite {
        app.notify("You've liked this already. AnyAudio doesn't let you take a like back.");
        return;
    }
    let id = page.id;
    background(
        app,
        {
            let audio_id = audio.id.clone();
            move |api| api.set_favorite(&audio_id, favorite)
        },
        move |app, result| match result {
            Err(error) => app.notify(&error),
            Ok(()) => {
                app.notify(match (favorite, liking) {
                    (_, true) => "Liked",
                    (true, false) => "Added to your favorites",
                    (false, false) => "Removed from your favorites",
                });
                with_page(id, |_, page| {
                    page.patch_audio(&audio.id, |audio| {
                        audio.is_favorited = Some(favorite);
                        audio.favorite_count += if favorite { 1 } else { -1 };
                    });
                });
            }
        },
    );
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// Turns notifications about new comments on the page's audio on or off.
fn toggle_following(app: &Rc<App>, page: &Page) {
    let Kind::Audio(audio_id) = &page.kind else {
        return;
    };
    let audio_id = audio_id.clone();
    let follow = !page.st.borrow().following;
    let id = page.id;
    background(
        app,
        move |api| api.set_following(&audio_id, follow),
        move |app, result| match result {
            Err(error) => app.notify(&format!("Couldn't change comment notifications: {error}")),
            Ok(()) => {
                app.notify(&format!("Comment notifications {}", on_off(follow)));
                with_page(id, |_, page| page.st.borrow_mut().following = follow);
            }
        },
    );
}

fn toggle_subscribe(app: &Rc<App>, page: &Page) {
    let (path, name) = match (&page.kind, &*page.st.borrow()) {
        (
            Kind::Audio(audio_id),
            State {
                audio: Some(audio), ..
            },
        ) => (
            format!("/listen/{audio_id}"),
            name_of(&audio.user).to_string(),
        ),
        (
            Kind::Feed(Source::User(user_id)),
            State {
                profile: Some(profile),
                ..
            },
        ) => (
            format!("/user/{user_id}"),
            profile.user.display_name.clone(),
        ),
        _ => return,
    };
    let subscribe = !page.st.borrow().subscribed;
    let id = page.id;
    background(
        app,
        move |api| api.set_subscribed(&path, subscribe),
        move |app, result| match result {
            Err(error) => app.notify(&error),
            Ok(()) => {
                let verb = if subscribe {
                    "Subscribed to"
                } else {
                    "Unsubscribed from"
                };
                app.notify(&format!("{verb} {name}"));
                with_page(id, |_, page| {
                    page.st.borrow_mut().subscribed = subscribe;
                    page.update_buttons();
                });
            }
        },
    );
}

fn is_own(app: &App, audio: &Audio) -> bool {
    let me = app.user.borrow();
    matches!((&*me, &audio.user), (Some(me), Some(uploader)) if me.id == uploader.id)
}

/// Edit on one of your own audios: asks for the new title and description.
fn edit_audio(app: &Rc<App>, page: &Rc<Page>, audio: Audio) {
    // The site only says how many edits are left on the audio's own page.
    let remaining = match &page.kind {
        Kind::Audio(_) => page.st.borrow().remaining_edits,
        _ => None,
    };
    let Some((title, description)) = dialogs::edit_audio(app, &audio, remaining) else {
        return;
    };
    if title == audio.title && description == audio.description.trim() {
        return;
    }
    if description.is_empty() && !app.api().has(Feature::NoDescription) {
        app.notify("Nothing was saved. AnyAudio needs a description.");
        return;
    }
    let id = page.id;
    background(
        app,
        {
            let (audio_id, title, description) =
                (audio.id.clone(), title.clone(), description.clone());
            move |api| api.edit_audio(&audio_id, &title, &description)
        },
        move |app, result| match result {
            Err(error) => dialogs::message(app, "Edit audio", &format!("Couldn't save: {error}")),
            Ok(()) => {
                app.notify("Saved");
                // Every page showing it gets the new title straight away.
                for stack in &app.tabs {
                    for page in stack.borrow().iter() {
                        page.patch_audio(&audio.id, |audio| {
                            audio.title = title.clone();
                            audio.description = description.clone();
                        });
                    }
                }
                // The audio's own page also shows the description and how
                // many edits are left.
                with_page(id, |app, page| {
                    if matches!(page.kind, Kind::Audio(_)) {
                        load(app, page, false);
                    }
                });
            }
        },
    );
}

/// Delete on one of your own audios, after asking.
fn delete_audio(app: &Rc<App>, audio: Audio) {
    let question = format!("Delete \"{}\"? This can't be undone.", audio.title);
    if !dialogs::confirm(app, "Delete audio", &question) {
        return;
    }
    background(
        app,
        {
            let audio_id = audio.id.clone();
            move |api| api.delete_audio(&audio_id)
        },
        move |app, result| match result {
            Err(error) => {
                dialogs::message(app, "Delete audio", &format!("Couldn't delete: {error}"))
            }
            Ok(()) => {
                let playing =
                    matches!(&*app.now.borrow(), Some(Now::Audio(now)) if now.id == audio.id);
                if playing {
                    playback::stop(app);
                }
                // Its own pages close, and it leaves every list it was in.
                let pages: Vec<Rc<Page>> = app
                    .tabs
                    .iter()
                    .flat_map(|stack| stack.borrow().clone())
                    .collect();
                for page in pages {
                    if matches!(&page.kind, Kind::Audio(shown) if *shown == audio.id) {
                        app.remove_page(page.id);
                    } else {
                        remove_item(&page, &audio.id);
                    }
                }
                if let Some(revealed) = app.current() {
                    ensure_loaded(app, &revealed);
                }
                app.notify("Audio deleted");
            }
        },
    );
}

fn delete_selected(app: &Rc<App>, page: &Rc<Page>) {
    let id = page.id;
    match (page.selected_item(), &page.kind) {
        (Some(Item::Audio(audio)), _) => {
            if is_own(app, &audio) {
                delete_audio(app, audio);
            }
        }
        (Some(Item::Comment(comment, _)), Kind::Audio(audio_id)) => {
            if app
                .user
                .borrow()
                .as_ref()
                .is_none_or(|user| user.id != comment.user.id)
            {
                app.notify("You can only delete your own comments");
            } else if dialogs::confirm(app, "Delete comment", "Delete this comment?") {
                let audio_id = audio_id.clone();
                background(
                    app,
                    move |api| api.delete_comment(&audio_id, &comment.id),
                    move |app, result| match result {
                        Err(error) => app.notify(&error),
                        Ok(()) => with_page(id, |app, page| {
                            app.notify("Comment deleted");
                            load(app, page, false);
                        }),
                    },
                );
            }
        }
        (Some(Item::Notification(notification)), _) => {
            let notification_id = notification.id.clone();
            background(
                app,
                move |api| api.delete_notification(&notification_id),
                move |app, result| match result {
                    Err(error) => app.notify(&error),
                    Ok(()) => with_page(id, |app, page| {
                        remove_item(page, &notification.id);
                        app.notify("Notification deleted");
                    }),
                },
            );
        }
        _ => {}
    }
}

/// Asks where to keep a copy of an audio, then downloads it there. The
/// folder is remembered for next time, as Ramblio does.
fn save_audio(app: &Rc<App>, audio: &Audio) {
    let extension = audio.extension.trim_start_matches('.').to_lowercase();
    let mut name = file_name_for(&audio.title);
    let wildcard = if extension.is_empty() {
        "All files (*.*)|*.*".to_string()
    } else {
        name = format!("{name}.{extension}");
        format!("Audio (*.{extension})|*.{extension}|All files (*.*)|*.*")
    };
    let folder = app.cfg.borrow().save_folder.clone();
    let dialog = FileDialog::builder(&app.w.frame)
        .with_message("Save audio")
        .with_default_dir(&folder)
        .with_default_file(&name)
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
        .build();
    if app.modal(|| dialog.show_modal()) != ID_OK {
        return;
    }
    let Some(path) = dialog.get_path().map(std::path::PathBuf::from) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let mut cfg = app.cfg.borrow_mut();
        cfg.save_folder = parent.to_string_lossy().into_owned();
        cfg.save();
    }
    app.notify("Saving");
    let audio = audio.clone();
    background(
        app,
        move |api| api.save_audio(&audio, &path).map(|()| path),
        |app, result| match result {
            Ok(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                app.notify(&format!("Saved {name}"));
            }
            Err(error) => app.notify(&format!("Couldn't save the audio: {error}")),
        },
    );
}

/// A title made safe to use as a Windows file name.
fn file_name_for(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows drops dots and spaces from the end of a name.
    match name.trim().trim_end_matches(['.', ' ']) {
        "" => "AudioPub audio".to_string(),
        name => name.to_string(),
    }
}

/// The web links in a comment or chat message, up to as many as the menu has
/// room for.
fn row_links(item: &Item) -> Vec<String> {
    match item {
        Item::Comment(comment, _) => links_in(&comment.content),
        Item::Chat(chat) => links_in(&chat.content),
        _ => Vec::new(),
    }
}

fn links_in(text: &str) -> Vec<String> {
    let mut links: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let Some(start) = word.find("https://").or_else(|| word.find("http://")) else {
            continue;
        };
        // Punctuation after a link belongs to the sentence, not the link.
        let url =
            word[start..].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'']);
        let count = ID_ITEM_LINK_LAST - ID_ITEM_LINK_FIRST + 1;
        if url.len() > "https://".len()
            && !links.iter().any(|seen| seen == url)
            && links.len() < count as usize
        {
            links.push(url.to_string());
        }
    }
    links
}

/// Selects the comment the selected reply answers. Replies follow the
/// comment they answer, so it is the nearest one above, a level out.
fn go_to_parent(page: &Page) {
    let Some(index) = page.selected() else {
        return;
    };
    let parent = {
        let st = page.st.borrow();
        parent_of(&st.items, index).map(|parent| st.items[parent].id().to_string())
    };
    if let Some(parent) = parent {
        page.list.select(Some(&parent));
    }
}

fn parent_of(items: &[Item], index: usize) -> Option<usize> {
    let &Item::Comment(_, depth) = items.get(index)? else {
        return None;
    };
    items[..index]
        .iter()
        .rposition(|item| matches!(item, Item::Comment(_, outer) if outer + 1 == depth))
}

/// Deletes every notification, after asking.
fn clear_notifications(app: &Rc<App>, page: &Rc<Page>) {
    if !dialogs::confirm(
        app,
        "Clear all",
        "Clear all your notifications? This can't be undone.",
    ) {
        return;
    }
    let id = page.id;
    background(
        app,
        |api| api.clear_notifications(),
        move |app, result| match result {
            Err(error) => app.notify(&error),
            Ok(()) => with_page(id, |app, page| {
                app.notify("Notifications cleared");
                load(app, page, false);
            }),
        },
    );
}

/// A command on the selected row, or on the page's own buttons.
pub fn command(app: &Rc<App>, page: &Rc<Page>, id: Id) {
    let item = page.selected_item();
    let page_audio = page.st.borrow().audio.clone();
    let api = app.api();
    let profile = |user_id: Option<&str>| {
        if let Some(user_id) = user_id {
            open(app, page.tab, Kind::Feed(Source::User(user_id.to_string())));
        }
    };
    match id {
        ID_ITEM_PLAY => play_selected(app, page),
        ID_ITEM_PLAY_ALL => {
            let from = page.selected().unwrap_or(0);
            let audios = page.st.borrow().items[from..]
                .iter()
                .filter_map(|item| match item {
                    Item::Audio(audio) => Some(audio.clone()),
                    _ => None,
                })
                .collect();
            playback::play_queue(app, audios);
        }
        ID_ITEM_OPEN => activate(app, page),
        ID_ITEM_FAVORITE => {
            if let Some(Item::Audio(audio)) = item {
                toggle_favorite(app, page, audio);
            }
        }
        ID_ITEM_COPY_LINK => match &item {
            Some(Item::Audio(audio)) => copy_to_clipboard(app, &api.audio_link(&audio.id), "Link"),
            Some(Item::Stream(stream)) => {
                copy_to_clipboard(app, &api.stream_link(&stream.id), "Link")
            }
            _ => {}
        },
        ID_ITEM_PROFILE => profile(item.as_ref().and_then(Item::author_id)),
        ID_ITEM_COPY_TEXT => match &item {
            Some(Item::Comment(comment, _)) => copy_to_clipboard(app, &comment.content, "Comment"),
            Some(Item::Chat(chat)) => copy_to_clipboard(app, &chat.content, "Message"),
            _ => {}
        },
        ID_ITEM_DELETE => delete_selected(app, page),
        ID_ITEM_CLEAR_ALL => clear_notifications(app, page),
        ID_ITEM_GO_TO_PARENT => go_to_parent(page),
        ID_ITEM_SAVE => {
            if let Some(Item::Audio(audio)) = &item {
                save_audio(app, audio);
            }
        }
        ID_PAGE_SAVE => {
            if let Some(audio) = &page_audio {
                save_audio(app, audio);
            }
        }
        ID_ITEM_LINK_FIRST..=ID_ITEM_LINK_LAST => {
            let links = item.as_ref().map(row_links).unwrap_or_default();
            if let Some(url) = links.get((id - ID_ITEM_LINK_FIRST) as usize) {
                dialogs::open_link(app, url);
            }
        }
        ID_ITEM_EDIT => {
            if let Some(Item::Audio(audio)) = item {
                edit_audio(app, page, audio);
            }
        }
        ID_PAGE_EDIT => {
            if let Some(audio) = page_audio {
                edit_audio(app, page, audio);
            }
        }
        ID_PAGE_DELETE => {
            if let Some(audio) = page_audio {
                delete_audio(app, audio);
            }
        }
        ID_PAGE_PLAY => match (&page.kind, page_audio) {
            (Kind::Audio(_), Some(audio)) => playback::play_or_toggle(app, audio),
            (Kind::Room(_), _) => live::toggle_audio(app),
            _ => {}
        },
        ID_PAGE_FAVORITE => {
            if let Some(audio) = page_audio {
                toggle_favorite(app, page, audio);
            }
        }
        ID_PAGE_MORE => show_more_menu(app, page),
        ID_PAGE_SUBSCRIBE => toggle_subscribe(app, page),
        ID_PAGE_COMMENT_NOTIFICATIONS => toggle_following(app, page),
        ID_PAGE_PROFILE => profile(
            page_audio
                .as_ref()
                .and_then(|audio| audio.user.as_ref())
                .map(|user| user.id.as_str()),
        ),
        ID_PAGE_COPY_LINK => {
            if let Some(audio) = page_audio {
                copy_to_clipboard(app, &api.audio_link(&audio.id), "Link");
            }
        }
        ID_PAGE_BROWSER => {
            if let Some(audio) = page_audio {
                open_in_browser(&api.audio_link(&audio.id));
            }
        }
        _ => {}
    }
}

thread_local! {
    /// The unread notification count last seen, to tell when one arrives.
    static LAST_UNREAD: Cell<Option<i64>> = const { Cell::new(None) };
}

/// Forgets the unread count, as when moving to another network, so the
/// first count there makes no sound.
pub fn forget_unread() {
    LAST_UNREAD.with(|last| last.set(None));
}

/// Shows how many notifications are unread on the Notifications tab.
pub fn poll_unread(app: &Rc<App>) {
    let api = app.api();
    if api.has(Feature::Notifications) && api.token().is_some() {
        background(
            app,
            |api| api.unread_notifications(),
            |app, result| {
                if let Ok(count) = result {
                    // The first count after starting is only remembered, so
                    // notifications that were already there make no sound.
                    let before = LAST_UNREAD.with(|last| last.replace(Some(count)));
                    let new = count - before.unwrap_or(count);
                    if new > 0 {
                        app.sound("app/new-notification");
                    }
                    // What they say can't be read out: the site marks them
                    // all read when they're fetched.
                    if new > 0 && app.cfg.borrow().announce_notifications {
                        app.notify(&match new {
                            1 => "New notification".to_string(),
                            _ => format!("{new} new notifications"),
                        });
                    }
                    set_tab_count(app, TAB_NOTIFICATIONS, count);
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_goes_to_the_comment_it_answers() {
        let comment = |depth| Item::Comment(Comment::default(), depth);
        // A thread, a reply to it with its own reply, then a second reply.
        let items = [comment(0), comment(1), comment(2), comment(1), comment(0)];
        assert_eq!(parent_of(&items, 0), None);
        assert_eq!(parent_of(&items, 1), Some(0));
        assert_eq!(parent_of(&items, 2), Some(1));
        assert_eq!(parent_of(&items, 3), Some(0));
        assert_eq!(parent_of(&items, 4), None);
    }

    #[test]
    fn a_post_sent_twice_is_listed_once() {
        let audio = |id: &str| {
            Item::Audio(Audio {
                id: id.to_string(),
                ..Audio::default()
            })
        };
        let mut items = vec![audio("a"), audio("b")];
        add_new(&mut items, [audio("b"), audio("c")].into_iter());
        assert_eq!(items.iter().map(Item::id).collect::<Vec<_>>(), ["a", "b", "c"]);
    }

    #[test]
    fn titles_become_file_names_windows_accepts() {
        assert_eq!(file_name_for("What? A/B: test..."), "What_ A_B_ test");
        assert_eq!(file_name_for(" ... "), "AudioPub audio");
    }

    #[test]
    fn links_are_found_without_the_punctuation_around_them() {
        assert_eq!(
            links_in(
                "See (https://example.com/a?b=1), or http://x.org. Again: https://example.com/a?b=1"
            ),
            ["https://example.com/a?b=1", "http://x.org"]
        );
        assert!(links_in("No links here, just https:// on its own").is_empty());
    }
}
