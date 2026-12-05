mod image_cache;
mod masonry;
mod tweet;
mod video;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::StyledExt as _;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::component::sidebar::{
    Sidebar, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::jobs::{Job, JobStatus, Jobs};
use crate::profiles::{Profile, Profiles};
use crate::store::SortKey;
use crate::store::{MediaView, Stats, Store, SyncLogEntry, TagCount, TweetQuery, TweetView};
use image_cache::LruImageCache;
use std::collections::HashSet;
use tweet::{MediaAction, NowPlaying, RowActions, format_count, short_date};
use video::{INLINE_SIDE, LIGHTBOX_SIDE, VideoPlayer};

actions!(app, [Quit]);

pub fn run(root: PathBuf) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.on_window_closed(|cx, _| cx.quit()).detach();

            // `TLM_WINDOW=WxH` sets the window size (for screenshots).
            let (w, h) = std::env::var("TLM_WINDOW")
                .ok()
                .and_then(|v| {
                    let (w, h) = v.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                })
                .unwrap_or((1180., 880.));
            let bounds = Bounds::centered(None, size(px(w), px(h)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Twitter Likes Manager".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppView::new(root.clone(), window, cx))
            });
            if let Err(error) = opened {
                eprintln!("failed to open window: {error:#}");
                cx.quit();
            }
            cx.activate(true);
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Likes,
    Sync,
    Settings,
}

pub struct AppView {
    profiles: Profiles,
    profile: Profile,
    account: Option<String>,
    store: Store,
    jobs: Jobs,
    page: Page,
    query: TweetQuery,
    ids: Vec<String>,
    cache: HashMap<String, Rc<TweetView>>,
    list: ListState,
    search: Entity<InputState>,
    /// Optional `auth_token` cookie pasted on the Sync page.
    login_token: Entity<InputState>,
    images: Entity<LruImageCache>,
    stats: Stats,
    tags: Vec<TagCount>,
    sync_log: Vec<SyncLogEntry>,
    status: JobStatus,
    load_error: Option<String>,
    _search_debounce: Option<Task<()>>,
    _poll: Task<()>,
    _frames: Task<()>,
    ffmpeg: Option<PathBuf>,
    player: Option<VideoPlayer>,
    /// Videos auto-scroll already waited for (so it moves on past them).
    played: HashSet<PathBuf>,
    autoscroll: bool,
    /// Autoplayed videos play their sound.
    sound: bool,
    frame_count: u64,
    /// Masonry grid instead of the list.
    grid: bool,
    covers: Option<Rc<HashMap<String, crate::store::CoverMedia>>>,
    /// Tweet texts for sizing grid tiles; loaded with `covers`.
    grid_texts: Option<Rc<HashMap<String, String>>>,
    grid_layout: Option<masonry::Layout>,
    grid_scroll: ScrollHandle,
    /// Video tile under the mouse in the grid; it plays while hovered.
    hovered_video: Option<(PathBuf, Option<f32>)>,
    lightbox: Option<MediaView>,
    lightbox_player: Option<VideoPlayer>,
    _subscriptions: Vec<Subscription>,
}

impl AppView {
    fn new(root: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = Profiles::load(&root);
        let profile = profiles.active();
        let store = Store::open(&profile.dir).expect("open archive database");
        let _ = store.close_stale_sync_logs();
        let jobs = Jobs::new(profile.dir.clone());

        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search text or author…"));
        let login_token = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("auth_token cookie (optional)")
        });
        let subscription =
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this._search_debounce = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(180))
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            this.query.search = this.search.read(cx).value().to_string();
                            this.reload_ids(cx);
                        });
                    }));
                }
            });

        let frames = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| this.frame_tick(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| this.tick(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut view = Self {
            profiles,
            profile,
            account: None,
            store,
            jobs,
            // `TLM_PAGE=sync|settings` opens another page first (handy for screenshots).
            page: match std::env::var("TLM_PAGE").as_deref() {
                Ok("sync") => Page::Sync,
                Ok("settings") => Page::Settings,
                _ => Page::Likes,
            },
            // `TLM_SEARCH=text` starts with that search (also for screenshots).
            query: TweetQuery {
                search: std::env::var("TLM_SEARCH").unwrap_or_default(),
                ..TweetQuery::default()
            },
            ids: Vec::new(),
            cache: HashMap::new(),
            list: ListState::new(0, ListAlignment::Top, px(800.)),
            search,
            login_token,
            images: LruImageCache::new(96, cx),
            stats: Stats::default(),
            tags: Vec::new(),
            sync_log: Vec::new(),
            status: JobStatus::default(),
            load_error: None,
            _search_debounce: None,
            _poll: poll,
            _frames: frames,
            ffmpeg: video::ffmpeg_path(),
            player: None,
            played: HashSet::new(),
            autoscroll: false,
            sound: true,
            frame_count: 0,
            // `TLM_VIEW=grid` starts in the grid (for screenshots).
            grid: std::env::var("TLM_VIEW").as_deref() == Ok("grid"),
            covers: None,
            grid_texts: None,
            grid_layout: None,
            grid_scroll: ScrollHandle::new(),
            hovered_video: None,
            lightbox: None,
            lightbox_player: None,
            _subscriptions: vec![subscription],
        };
        view.reload_all(cx);
        // `TLM_LIGHTBOX=1` opens the first result's first media (for screenshots).
        if std::env::var_os("TLM_LIGHTBOX").is_some()
            && let Some(media) = view
                .tweet_at(0)
                .and_then(|tweet| tweet.media.first().cloned())
        {
            view.open_lightbox(&media, window, cx);
        }

        if view.store.needs_rebuild().unwrap_or(false) {
            // Databases from the Electron app need their like order recovered once.
            view.jobs.start(Job::Rebuild);
        }
        view
    }

    // ---- data -------------------------------------------------------------

    fn reload_all(&mut self, cx: &mut Context<Self>) {
        self.account = self.store.account().ok().flatten();
        self.stats = self.store.stats().unwrap_or_default();
        self.tags = self.store.tags().unwrap_or_default();
        self.sync_log = self.store.sync_log(12).unwrap_or_default();
        if let Some(tag) = &self.query.tag
            && !self.tags.iter().any(|t| &t.name == tag)
        {
            self.query.tag = None;
        }
        self.cache.clear();
        self.covers = None;
        self.grid_texts = None;
        self.grid_layout = None;
        self.reload_ids(cx);
    }

    fn reload_ids(&mut self, cx: &mut Context<Self>) {
        match self.store.query_ids(&self.query) {
            Ok(ids) => {
                self.load_error = None;
                if ids != self.ids {
                    self.ids = ids;
                    self.list.reset(self.ids.len());
                    self.grid_layout = None;
                    self.grid_scroll.set_offset(point(px(0.), px(0.)));
                } else {
                    self.list.remeasure();
                }
            }
            Err(error) => self.load_error = Some(format!("{error:#}")),
        }
        cx.notify();
    }

    fn set_query(&mut self, change: impl FnOnce(&mut TweetQuery), cx: &mut Context<Self>) {
        change(&mut self.query);
        self.page = Page::Likes;
        self.reload_ids(cx);
    }

    fn tweet_at(&mut self, ix: usize) -> Option<Rc<TweetView>> {
        let id = self.ids.get(ix)?;
        if let Some(tweet) = self.cache.get(id) {
            return Some(tweet.clone());
        }
        let tweet = Rc::new(self.store.load_tweet(id).ok()??);
        self.cache.insert(id.clone(), tweet.clone());
        Some(tweet)
    }

    // ---- video & auto-scroll ----------------------------------------------

    /// ~30 fps: advances auto-scroll, picks the main visible video, shows new frames.
    fn frame_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.frame_count += 1;
        let mut changed = false;

        if self.lightbox.is_some() {
            if let Some(player) = self.player.take() {
                player.stop(window, cx);
            }
            if let Some(player) = &mut self.lightbox_player
                && player.pump(window, cx)
            {
                cx.notify();
            }
            return;
        }

        if self.page != Page::Likes || self.ids.is_empty() {
            self.autoscroll = false;
            if let Some(player) = self.player.take() {
                player.stop(window, cx);
            }
            return;
        }

        if self.grid {
            if self.autoscroll {
                let offset = self.grid_scroll.offset();
                let max = self.grid_scroll.max_offset().y;
                let next = (offset.y - px(2.5)).max(-max);
                self.grid_scroll.set_offset(point(offset.x, next));
                if next <= -max {
                    self.autoscroll = false;
                }
                changed = true;
            }
            // Re-layout when the grid's width changes.
            let width = self.grid_scroll.bounds().size.width.as_f32();
            if self
                .grid_layout
                .as_ref()
                .is_some_and(|layout| width > 0. && (layout.width - width).abs() > 1.)
            {
                changed = true;
            }
            let wanted = self.hovered_video.clone();
            if self.player.as_ref().map(|player| &player.path) != wanted.as_ref().map(|(p, _)| p) {
                if let Some(player) = self.player.take() {
                    player.stop(window, cx);
                }
                if let (Some((path, aspect)), Some(ffmpeg)) = (wanted, self.ffmpeg.clone()) {
                    self.player =
                        VideoPlayer::start(&ffmpeg, &path, aspect, INLINE_SIDE, true, self.sound);
                }
                changed = true;
            }
            if let Some(player) = &mut self.player {
                changed |= player.pump(window, cx);
            }
            if changed {
                cx.notify();
            }
            return;
        }

        let waiting_for_video = self
            .player
            .as_ref()
            .is_some_and(|player| !player.finished());
        if self.autoscroll && !waiting_for_video {
            self.list.scroll_by(px(2.5));
            changed = true;
            if self.list.is_scrolled_to_end() == Some(true) {
                self.autoscroll = false;
            }
        }

        if self.frame_count.is_multiple_of(3) {
            changed |= self.update_main_video(window, cx);
        }

        if let Some(player) = &mut self.player {
            changed |= player.pump(window, cx);
            if player.finished() {
                if let Some(player) = self.player.take() {
                    self.played.insert(player.path.clone());
                    player.stop(window, cx);
                }
                changed = true;
            }
        }

        if changed {
            cx.notify();
        }
    }

    /// The video in the most central, mostly visible row; starts or stops playback.
    fn update_main_video(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            return false;
        };
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return false;
        }
        let center = viewport.center().y;
        let first = self.list.logical_scroll_top().item_ix;
        let mut best: Option<(Pixels, PathBuf, Option<f32>)> = None;

        for ix in first..(first + 12).min(self.ids.len()) {
            let Some(bounds) = self.list.bounds_for_item(ix) else {
                break;
            };
            if bounds.top() > viewport.bottom() {
                break;
            }
            let visible = bounds.bottom().min(viewport.bottom()) - bounds.top().max(viewport.top());
            let needed = bounds.size.height.min(viewport.size.height) * 0.6;
            if visible < needed {
                continue;
            }
            // While auto-scrolling, wait until the row has moved into the upper part.
            if self.autoscroll && bounds.top() > viewport.top() + viewport.size.height * 0.35 {
                continue;
            }
            let Some(tweet) = self.tweet_at(ix) else {
                continue;
            };
            let video = tweet
                .media
                .iter()
                .chain(tweet.quoted.iter().flat_map(|quoted| quoted.media.iter()))
                .find(|media| media.kind != crate::parse::MediaKind::Photo)
                .and_then(|media| Some((media.local.clone()?, media.aspect)));
            let Some((path, aspect)) = video else {
                continue;
            };
            if self.autoscroll && self.played.contains(&path) {
                continue;
            }
            let distance = (bounds.center().y - center).abs();
            if best.as_ref().is_none_or(|(d, _, _)| distance < *d) {
                best = Some((distance, path, aspect));
            }
        }

        let wanted = best.map(|(_, path, aspect)| (path, aspect));
        if self.player.as_ref().map(|player| &player.path) == wanted.as_ref().map(|(path, _)| path)
        {
            return false;
        }
        if let Some(player) = self.player.take() {
            player.stop(window, cx);
        }
        if let Some((path, aspect)) = wanted {
            self.player = VideoPlayer::start(
                &ffmpeg,
                &path,
                aspect,
                INLINE_SIDE,
                !self.autoscroll,
                self.sound,
            );
        }
        true
    }

    fn open_lightbox(&mut self, media: &MediaView, window: &mut Window, cx: &mut Context<Self>) {
        let Some(local) = media.local.clone() else {
            // Not downloaded: show it on X instead.
            cx.open_url(&media.remote_url);
            return;
        };
        self.autoscroll = false;
        if let Some(player) = self.player.take() {
            player.stop(window, cx);
        }
        let mut media = media.clone();
        if media.kind != crate::parse::MediaKind::Photo {
            match &self.ffmpeg {
                Some(ffmpeg) => {
                    if media.aspect.is_none() {
                        media.aspect = video::probe_aspect(ffmpeg, &local);
                    }
                    self.lightbox_player = VideoPlayer::start(
                        ffmpeg,
                        &local,
                        media.aspect,
                        LIGHTBOX_SIDE,
                        true,
                        self.sound,
                    );
                }
                None => {
                    cx.open_with_system(&local);
                    return;
                }
            }
        }
        self.lightbox = Some(media);
        cx.notify();
    }

    fn close_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lightbox = None;
        if let Some(player) = self.lightbox_player.take() {
            player.stop(window, cx);
        }
        cx.notify();
    }

    fn media_action(&self, cx: &mut Context<Self>) -> MediaAction {
        let view = cx.entity().downgrade();
        Rc::new(move |media, window, cx| {
            let _ = view.update(cx, |this, cx| this.open_lightbox(media, window, cx));
        })
    }

    fn render_lightbox(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let media = self.lightbox.as_ref()?;
        let viewport = window.viewport_size();
        let (avail_w, avail_h) = (
            (viewport.width - px(80.)).max(px(100.)),
            (viewport.height - px(80.)).max(px(100.)),
        );
        let aspect = media.aspect.unwrap_or(16. / 9.);
        let w = avail_w.min(avail_h * aspect);
        let h = w / aspect;

        let picture: Option<AnyElement> = if media.kind == crate::parse::MediaKind::Photo {
            media.local.clone().map(|path| {
                img(path)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element()
            })
        } else if let Some(frame) = self.lightbox_player.as_ref().and_then(|p| p.frame()) {
            Some(
                img(frame)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
            )
        } else {
            media.poster.clone().map(|path| {
                img(path)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element()
            })
        };

        Some(
            div()
                .id("lightbox")
                .absolute()
                .inset_0()
                .occlude()
                .bg(black().opacity(0.92))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                // Click anywhere to close.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_lightbox(window, cx)),
                )
                .child(div().w(w).h(h).children(picture))
                .into_any_element(),
        )
    }

    fn set_autoscroll(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.autoscroll == on {
            return;
        }
        self.autoscroll = on;
        self.played.clear();
        // Restart the current video without looping so auto-scroll can wait for its end.
        if let Some(player) = self.player.take() {
            player.stop(window, cx);
        }
        cx.notify();
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.jobs.status();
        let changed = status.archive_version != self.status.archive_version;
        let visible_change = status.message != self.status.message
            || status.running != self.status.running
            || status.downloads_done != self.status.downloads_done;
        self.status = status;

        if let Some((ok, message)) = self.jobs.take_finished() {
            let kind = if ok {
                NotificationType::Success
            } else {
                NotificationType::Error
            };
            window.push_notification(Notification::new().message(message).with_type(kind), cx);
        }
        if changed {
            self.reload_all(cx);
        } else if visible_change {
            cx.notify();
        }
    }

    /// The pasted login cookie, cleared from the field once used (Chrome keeps it).
    fn take_login_token(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let token = self.login_token.read(cx).value().trim().to_owned();
        if token.is_empty() {
            return None;
        }
        self.login_token
            .update(cx, |state, cx| state.set_value("", window, cx));
        Some(token)
    }

    fn start(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        if !self.jobs.start(job) {
            window.push_notification(
                Notification::new()
                    .message("Another task is still running.")
                    .with_type(NotificationType::Warning),
                cx,
            );
        }
        self.status = self.jobs.status();
        cx.notify();
    }

    // ---- profiles ---------------------------------------------------------

    fn switch_profile(&mut self, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.autoscroll = false;
        if profile == self.profile {
            self.page = Page::Likes;
            cx.notify();
            return;
        }
        if self.jobs.is_running() {
            window.push_notification(
                Notification::new()
                    .message("Wait for the running task to finish (or stop it) before switching profiles.")
                    .with_type(NotificationType::Warning),
                cx,
            );
            return;
        }
        let store = match Store::open(&profile.dir) {
            Ok(store) => store,
            Err(error) => {
                window.push_notification(
                    Notification::new()
                        .message(format!("{error:#}"))
                        .with_type(NotificationType::Error),
                    cx,
                );
                return;
            }
        };
        let _ = store.close_stale_sync_logs();
        let _ = self.profiles.set_active(&profile.folder);
        self.store = store;
        self.jobs = Jobs::new(profile.dir.clone());
        self.status = JobStatus::default();
        self.profile = profile;
        self.query = TweetQuery::default();
        self.page = Page::Likes;
        self.search
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.ids.clear();
        self.reload_all(cx);
        if self.store.needs_rebuild().unwrap_or(false) {
            self.jobs.start(Job::Rebuild);
        }
    }

    fn new_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Alt account"));
        input.update(cx, |state, cx| state.focus(window, cx));
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let input = input.clone();
            dialog
                .confirm()
                .title("New profile")
                .description(
                    "A separate archive with its own Chrome login. Run a sync in it and sign in to the other X account there.",
                )
                .child(Input::new(&input))
                .ok_text("Create")
                .on_ok(move |_, window, cx| {
                    let name = input.read(cx).value().to_string();
                    let _ = view.update(cx, |this, cx| {
                        if this.jobs.is_running() {
                            window.push_notification(
                                Notification::new()
                                    .message("Wait for the running task to finish first.")
                                    .with_type(NotificationType::Warning),
                                cx,
                            );
                            return;
                        }
                        let previous = this.profile.folder.clone();
                        match this.profiles.create(&name) {
                            Ok(profile) => {
                                // `create` already made it active; switch_profile reopens everything.
                                let _ = this.profiles.set_active(&previous);
                                this.switch_profile(profile, window, cx);
                                this.page = Page::Sync;
                            }
                            Err(error) => window.push_notification(
                                Notification::new().message(format!("{error:#}")).with_type(NotificationType::Error),
                                cx,
                            ),
                        }
                    });
                    true
                })
        });
    }

    // ---- actions ----------------------------------------------------------

    fn confirm_delete(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let id = id.clone();
            dialog
                .confirm()
                .title("Delete this like from the archive?")
                .description("Its downloaded media is removed too, and later syncs will skip it.")
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        match this.store.delete_tweets(std::slice::from_ref(&id)) {
                            Ok(_) => this.reload_all(cx),
                            Err(error) => window.push_notification(
                                Notification::new()
                                    .message(format!("{error:#}"))
                                    .with_type(NotificationType::Error),
                                cx,
                            ),
                        }
                    });
                    true
                })
        });
    }

    fn edit_tags(&mut self, tweet: Rc<TweetView>, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("design, read later, …");
            state.set_value(tweet.tags.join(", "), window, cx);
            state
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        let view = cx.entity().downgrade();
        let known: Vec<String> = self.tags.iter().map(|tag| tag.name.clone()).collect();

        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let view = view.clone();
            let input = input.clone();
            let id = tweet.id.clone();
            dialog
                .confirm()
                .title("Tags")
                .description("Comma-separated.")
                .child(
                    v_flex()
                        .gap_2()
                        .child(Input::new(&input))
                        .when(!known.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("Existing: {}", known.join(", "))),
                            )
                        }),
                )
                .ok_text("Save")
                .on_ok(move |_, _, cx| {
                    let tags: Vec<String> = input
                        .read(cx)
                        .value()
                        .split([',', '，'])
                        .map(|tag| tag.trim().trim_start_matches('#').to_owned())
                        .filter(|tag| !tag.is_empty())
                        .collect();
                    let _ = view.update(cx, |this, cx| {
                        if this.store.set_tags(&id, &tags).is_ok() {
                            this.reload_all(cx);
                        }
                    });
                    true
                })
        });
    }

    fn pick_export_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Export here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.start(Job::Export(path), window, cx)
                });
            }
        })
        .detach();
    }

    fn pick_like_js(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import like.js".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.start(Job::ImportLikeJs(path), window, cx)
                });
            }
        })
        .detach();
    }

    fn confirm_rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .confirm()
                .title("Rebuild from saved captures?")
                .description(
                    "Re-imports every capture in sync-captures and re-parses stored tweets. \
                     Downloads, tags and deletions are kept.",
                )
                .ok_text("Rebuild")
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| this.start(Job::Rebuild, window, cx));
                    true
                })
        });
    }

    // ---- rendering --------------------------------------------------------

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let likes_active = self.page == Page::Likes;
        let library = SidebarMenu::new()
            .child(
                SidebarMenuItem::new("All likes")
                    .icon(IconName::Heart)
                    .active(likes_active && self.query.tag.is_none() && !self.query.media_only)
                    .suffix({
                        let count = format_count(self.stats.likes);
                        move |_, _| div().text_xs().child(count.clone())
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_query(
                            |query| {
                                query.tag = None;
                                query.media_only = false;
                            },
                            cx,
                        )
                    })),
            )
            .child(
                SidebarMenuItem::new("With media")
                    .icon(IconName::GalleryVerticalEnd)
                    .active(likes_active && self.query.tag.is_none() && self.query.media_only)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_query(
                            |query| {
                                query.tag = None;
                                query.media_only = true;
                            },
                            cx,
                        )
                    })),
            );

        let tags = SidebarMenu::new().children(self.tags.iter().map(|tag| {
            let name = tag.name.clone();
            SidebarMenuItem::new(SharedString::from(format!("#{}", tag.name)))
                .icon(IconName::Star)
                .active(likes_active && self.query.tag.as_deref() == Some(&tag.name))
                .suffix({
                    let count = tag.count.to_string();
                    move |_, _| div().text_xs().child(count.clone())
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let name = name.clone();
                    this.set_query(|query| query.tag = Some(name), cx)
                }))
        }));

        let running = self.status.running.is_some();
        let app = SidebarMenu::new()
            .child(
                SidebarMenuItem::new("Sync")
                    .icon(if running {
                        IconName::LoaderCircle
                    } else {
                        IconName::RefreshCw
                    })
                    .active(self.page == Page::Sync)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.page = Page::Sync;
                        cx.notify();
                    })),
            )
            .child(
                SidebarMenuItem::new("Settings")
                    .icon(IconName::Settings)
                    .active(self.page == Page::Settings)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.page = Page::Settings;
                        cx.notify();
                    })),
            );

        let profiles = SidebarMenu::new()
            .children(self.profiles.all().into_iter().map(|profile| {
                let active = profile == self.profile;
                SidebarMenuItem::new(SharedString::from(profile.name.clone()))
                    .icon(IconName::CircleUser)
                    .active(
                        active && self.page == Page::Likes && self.query == TweetQuery::default(),
                    )
                    .when(active, |item| {
                        item.suffix(|_, _| div().text_xs().child("●"))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_profile(profile.clone(), window, cx)
                    }))
            }))
            .child(
                SidebarMenuItem::new("New profile…")
                    .icon(IconName::Plus)
                    .on_click(cx.listener(|this, _, window, cx| this.new_profile(window, cx))),
            );

        let subtitle = match &self.account {
            Some(account) => format!("{} · @{account}", self.profile.name),
            None => self.profile.name.clone(),
        };
        let mut sidebar = Sidebar::new("sidebar")
            .header(
                SidebarHeader::new().child(
                    v_flex()
                        .child(div().font_semibold().child("Likes Archive"))
                        .child(div().text_xs().opacity(0.6).child(subtitle)),
                ),
            )
            .child(SidebarGroup::new("Library").child(library));
        if !self.tags.is_empty() {
            sidebar = sidebar.child(SidebarGroup::new("Tags").child(tags));
        }
        sidebar
            .child(SidebarGroup::new("Profiles").child(profiles))
            .child(SidebarGroup::new("App").child(app))
    }

    fn render_likes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let query = self.query.clone();
        let toolbar = h_flex()
            .gap_2()
            .px_5()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div().flex_1().child(
                    Input::new(&self.search)
                        .prefix(Icon::new(IconName::Search).small())
                        .cleanable(true),
                ),
            )
            .child(
                Button::new("chinese")
                    .small()
                    .map(|b| {
                        if query.chinese_only {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .label("中文")
                    .tooltip("Only Chinese tweets")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_query(|q| q.chinese_only = !q.chinese_only, cx)
                    })),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("sort-liked")
                            .small()
                            .map(|b| {
                                if query.sort == SortKey::Liked {
                                    b.primary()
                                } else {
                                    b.outline()
                                }
                            })
                            .label("Liked")
                            .tooltip("Order by when you liked it")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_query(|q| q.sort = SortKey::Liked, cx)
                            })),
                    )
                    .child(
                        Button::new("sort-posted")
                            .small()
                            .map(|b| {
                                if query.sort == SortKey::Posted {
                                    b.primary()
                                } else {
                                    b.outline()
                                }
                            })
                            .label("Posted")
                            .tooltip("Order by tweet time")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_query(|q| q.sort = SortKey::Posted, cx)
                            })),
                    ),
            )
            .child(
                Button::new("direction")
                    .outline()
                    .small()
                    .icon(if query.newest_first {
                        IconName::SortDescending
                    } else {
                        IconName::SortAscending
                    })
                    .label(if query.newest_first {
                        "Newest first"
                    } else {
                        "Oldest first"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_query(|q| q.newest_first = !q.newest_first, cx)
                    })),
            )
            .child(
                Button::new("grid")
                    .small()
                    .map(|b| if self.grid { b.primary() } else { b.outline() })
                    .icon(IconName::LayoutDashboard)
                    .label("Grid")
                    .tooltip("Masonry grid; videos play while hovered")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.grid = !this.grid;
                        this.hovered_video = None;
                        this.autoscroll = false;
                        if let Some(player) = this.player.take() {
                            player.stop(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("sound")
                    .small()
                    .map(|b| if self.sound { b.primary() } else { b.outline() })
                    .label(if self.sound { "Sound on" } else { "Muted" })
                    .tooltip("Play the sound of autoplayed videos")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.sound = !this.sound;
                        // Restart the current video with or without sound.
                        if let Some(player) = this.player.take() {
                            player.stop(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("autoscroll")
                    .small()
                    .map(|b| {
                        if self.autoscroll {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .icon(if self.autoscroll {
                        IconName::Pause
                    } else {
                        IconName::Play
                    })
                    .label("Auto-scroll")
                    .tooltip("Scroll slowly; waits for videos. Any manual scroll stops it.")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let on = !this.autoscroll;
                        this.set_autoscroll(on, window, cx)
                    })),
            );

        let mut subtitle = format!("{} likes", format_count(self.ids.len() as i64));
        if let Some(tag) = &self.query.tag {
            subtitle.push_str(&format!(" tagged #{tag}"));
        }
        if self.query.media_only {
            subtitle.push_str(" with media");
        }
        if self.query.chinese_only {
            subtitle.push_str(" in Chinese");
        }

        let content: AnyElement = if let Some(error) = &self.load_error {
            div()
                .p_5()
                .text_color(theme.danger)
                .child(error.clone())
                .into_any_element()
        } else if self.ids.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(if self.stats.likes == 0 {
                    "No likes archived yet. Run a sync to capture them."
                } else {
                    "Nothing matches."
                })
                .into_any_element()
        } else if self.grid {
            self.render_grid(window, cx)
        } else {
            let list = list(
                self.list.clone(),
                cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)),
            )
            .size_full();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .on_scroll(cx.listener(|this, _: &ScrollEvent, window, cx| {
                    // Any manual scroll takes over from auto-scroll.
                    this.set_autoscroll(false, window, cx);
                }))
                .child(image_cache(self.images.clone()).size_full().child(list))
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .bottom_0()
                        .child(gpui_kit::component::scroll::Scrollbar::vertical(&self.list)),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .child(toolbar)
            .child(
                div()
                    .px_5()
                    .py_1p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(subtitle),
            )
            .child(content)
    }

    fn render_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let bounds = self.grid_scroll.bounds();
        let width = if bounds.size.width > px(0.) {
            bounds.size.width
        } else {
            window.viewport_size().width - px(280.)
        }
        .as_f32();
        let viewport_h = if bounds.size.height > px(0.) {
            bounds.size.height
        } else {
            window.viewport_size().height
        }
        .as_f32();

        if self.covers.is_none() {
            self.covers = Some(Rc::new(self.store.cover_media().unwrap_or_default()));
        }
        let covers = self.covers.clone().unwrap_or_default();
        if self.grid_texts.is_none() {
            self.grid_texts = Some(Rc::new(self.store.tweet_texts().unwrap_or_default()));
        }
        let texts = self.grid_texts.clone().unwrap_or_default();
        if self
            .grid_layout
            .as_ref()
            .is_none_or(|layout| (layout.width - width).abs() > 1.)
        {
            self.grid_layout = Some(masonry::layout(
                width,
                self.ids.iter().map(|id| masonry::Item {
                    media: covers.get(id).map(|cover| cover.aspect),
                    text: texts.get(id).map_or("", String::as_str),
                }),
            ));
        }

        let top = -self.grid_scroll.offset().y.as_f32();
        let visible: Vec<masonry::Tile> = self
            .grid_layout
            .as_ref()
            .map(|layout| {
                layout
                    .visible(top - 400., top + viewport_h + 400.)
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        let height = self.grid_layout.as_ref().map_or(0., |layout| layout.height);
        let tiles: Vec<AnyElement> = visible
            .into_iter()
            .filter_map(|tile| self.render_grid_tile(tile, cx))
            .collect();

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                image_cache(self.images.clone()).size_full().child(
                    div()
                        .id("grid")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.grid_scroll)
                        .on_scroll(cx.listener(|this, _: &ScrollEvent, window, cx| {
                            this.set_autoscroll(false, window, cx);
                            cx.notify();
                        }))
                        .child(div().relative().w_full().h(px(height)).children(tiles)),
                ),
            )
            .into_any_element()
    }

    fn render_grid_tile(
        &mut self,
        tile: masonry::Tile,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tweet = self.tweet_at(tile.ix)?;
        let theme = cx.theme().clone();
        let media = tweet.media.first().cloned();
        let open_media = self.media_action(cx);

        let area = match &media {
            Some(media) => {
                let is_video = media.kind != crate::parse::MediaKind::Photo;
                let frame = self
                    .player
                    .as_ref()
                    .filter(|player| {
                        is_video && media.local.as_deref() == Some(player.path.as_path())
                    })
                    .and_then(|player| player.frame());
                let playing = frame.is_some();
                let preview = if is_video {
                    media.poster.clone()
                } else {
                    media.local.clone()
                };
                let picture: Option<AnyElement> = match (frame, preview) {
                    (Some(frame), _) => Some(
                        img(frame)
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element(),
                    ),
                    (None, Some(path)) => Some(
                        img(path)
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element(),
                    ),
                    (None, None) => None,
                };
                let item = media.clone();
                let hover_target = media
                    .local
                    .clone()
                    .filter(|_| is_video)
                    .map(|path| (path, media.aspect));
                div()
                    .id(SharedString::from(format!("grid-media-{}", tweet.id)))
                    .relative()
                    .w_full()
                    .h(px(tile.media_h))
                    .bg(if playing { black() } else { theme.muted })
                    .cursor_pointer()
                    .children(picture)
                    .when(is_video && !playing, |area| {
                        area.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .size(px(36.))
                                        .rounded_full()
                                        .bg(black().opacity(0.55))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Icon::new(IconName::Play).small().text_color(white()),
                                        ),
                                ),
                        )
                    })
                    .when(tweet.media.len() > 1, |area| {
                        area.child(
                            div()
                                .absolute()
                                .top_2()
                                .right_2()
                                .px_1p5()
                                .rounded_sm()
                                .bg(black().opacity(0.6))
                                .text_xs()
                                .text_color(white())
                                .child(format!("1/{}", tweet.media.len())),
                        )
                    })
                    .when_some(hover_target, |area, target| {
                        area.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.hovered_video = Some(target.clone());
                            } else if this.hovered_video.as_ref().map(|(p, _)| p) == Some(&target.0)
                            {
                                this.hovered_video = None;
                            }
                            cx.notify();
                        }))
                    })
                    .on_click(move |_, window, cx| open_media(&item, window, cx))
                    .into_any_element()
            }
            None => div().into_any_element(),
        };
        let text = (tile.text_lines > 0).then(|| {
            let shown = tweet.text.trim();
            div()
                .w_full()
                .h(px(tile.text_h))
                .px(px(masonry::TEXT_PAD))
                .pt(px(masonry::TEXT_PAD))
                .overflow_hidden()
                .text_size(px(masonry::TEXT_SIZE))
                .line_height(px(masonry::TEXT_LINE))
                .line_clamp(tile.text_lines)
                .when(shown.is_empty(), |text| {
                    text.text_color(theme.muted_foreground)
                })
                .child(if shown.is_empty() {
                    "(no text)".to_owned()
                } else {
                    shown.chars().take(500).collect::<String>()
                })
        });

        let url = tweet.url.clone();
        let caption = h_flex()
            .id(SharedString::from(format!("grid-caption-{}", tweet.id)))
            .h(px(masonry::CAPTION))
            .px_2()
            .gap_1p5()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .on_click(move |_, _, cx| cx.open_url(&url))
            .child(tweet::avatar(
                tweet.author.avatar.as_deref(),
                &tweet.author.display_name,
                px(18.),
                cx,
            ))
            .child(
                div()
                    .text_xs()
                    .font_medium()
                    .truncate()
                    .flex_1()
                    .min_w_0()
                    .child(format!("@{}", tweet.author.username)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .whitespace_nowrap()
                    .child(short_date(&tweet.created_at)),
            );

        Some(
            v_flex()
                .absolute()
                .left(px(tile.x))
                .top(px(tile.y))
                .w(px(tile.w))
                .h(px(tile.h()))
                .rounded_lg()
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(area)
                .children(text)
                .child(caption)
                .into_any_element(),
        )
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Pictures may be up to ~3/4 of the window tall.
        let media_height = (window.viewport_size().height * 0.72).clamp(px(420.), px(900.));
        let open_media = self.media_action(cx);
        let playing = self.player.as_ref().and_then(|player| {
            Some(NowPlaying {
                path: player.path.clone(),
                frame: player.frame()?,
            })
        });
        let Some(tweet) = self.tweet_at(ix) else {
            return div().h(px(1.)).into_any_element();
        };
        let view = cx.entity().downgrade();
        let actions = RowActions {
            edit_tags: {
                let view = view.clone();
                let tweet = tweet.clone();
                Rc::new(move |window, cx| {
                    let _ = view.update(cx, |this, cx| this.edit_tags(tweet.clone(), window, cx));
                })
            },
            delete: {
                let view = view.clone();
                let id = tweet.id.clone();
                Rc::new(move |window, cx| {
                    let _ = view.update(cx, |this, cx| this.confirm_delete(id.clone(), window, cx));
                })
            },
            open_media,
            filter_tag: Rc::new(move |tag, _, cx| {
                let tag = tag.to_owned();
                let _ = view.update(cx, |this, cx| {
                    this.set_query(|query| query.tag = Some(tag), cx)
                });
            }),
        };
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(div().w_full().max_w(px(960.)).child(tweet::tweet_row(
                &tweet,
                actions,
                playing.as_ref(),
                media_height,
                cx,
            )))
            .into_any_element()
    }

    fn render_sync(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let status = &self.status;
        let running = status.running.is_some();

        let progress = running.then(|| {
            let mut block = v_flex()
                .gap_2()
                .p_4()
                .rounded_xl()
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(IconName::LoaderCircle).small())
                        .child(
                            div()
                                .font_semibold()
                                .child(status.running.unwrap_or_default()),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("cancel")
                                .outline()
                                .small()
                                .label("Stop")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.jobs.cancel();
                                    cx.notify();
                                })),
                        ),
                )
                .child(div().text_sm().child(status.message.clone()));
            if status.downloads_total > 0 {
                let share = status.downloads_done as f32 / status.downloads_total as f32;
                block = block.child(
                    div()
                        .h(px(6.))
                        .w_full()
                        .rounded_full()
                        .bg(theme.muted)
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(theme.primary)
                                .w(relative(share)),
                        ),
                );
            }
            block
        });

        let actions = h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("sync-new")
                    .primary()
                    .label("Sync new likes")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start(
                            Job::Sync {
                                incremental: true,
                                max_likes: None,
                                auth_token: this.take_login_token(window, cx),
                            },
                            window,
                            cx,
                        )
                    })),
            )
            .child(
                Button::new("sync-full")
                    .outline()
                    .label("Full resync")
                    .tooltip("Scroll the whole Likes timeline, refreshing every tweet")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start(
                            Job::Sync {
                                incremental: false,
                                max_likes: None,
                                auth_token: this.take_login_token(window, cx),
                            },
                            window,
                            cx,
                        )
                    })),
            )
            .child(
                Button::new("backup-account")
                    .outline()
                    .label("Back up account")
                    .tooltip("Save this account's profile, posts and following list, to rebuild it if you lose access")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start(
                            Job::BackupAccount {
                                auth_token: this.take_login_token(window, cx),
                            },
                            window,
                            cx,
                        )
                    })),
            )
            .child(
                Button::new("download")
                    .outline()
                    .label(format!(
                        "Download missing files ({})",
                        format_count(self.stats.pending_downloads)
                    ))
                    .disabled(running || self.stats.pending_downloads == 0)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start(Job::DownloadMissing, window, cx)
                    })),
            );

        let log = v_flex().gap_0().children(self.sync_log.iter().map(|entry| {
            let color = match entry.status.as_str() {
                "completed" => theme.success,
                "failed" => theme.danger,
                _ => theme.muted_foreground,
            };
            h_flex()
                .gap_3()
                .py_2()
                .border_b_1()
                .border_color(theme.border)
                .text_sm()
                .child(
                    div()
                        .w(px(150.))
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child(format_time(&entry.started_at)),
                )
                .child(
                    div()
                        .w(px(80.))
                        .flex_shrink_0()
                        .text_color(color)
                        .child(entry.status.clone()),
                )
                .child(div().flex_1().min_w_0().child(if entry.message.is_empty() {
                    format!("{} likes, {} new", entry.likes_seen, entry.likes_new)
                } else {
                    entry.message.clone()
                }))
        }));

        let account_line = match &self.account {
            Some(account) => format!(
                "Profile \"{}\" archives @{account}. Syncs signed in as any other account are refused.",
                self.profile.name
            ),
            None => format!(
                "Profile \"{}\" has no account yet: the first sync records whoever is signed in to its Chrome window.",
                self.profile.name
            ),
        };

        page(
            "Sync",
            "Opens Google Chrome with this profile's own login, scrolls your Likes timeline and \
             saves every response. Sign in there the first time.",
            v_flex()
                .gap_5()
                .child(div().text_sm().child(account_line))
                .children(progress)
                .child(actions)
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().font_semibold().child("Can't sign in again?"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(
                                    "In a browser that is still signed in to the account: x.com → DevTools \
                                     → Application → Cookies → https://x.com → copy the value of auth_token, \
                                     paste it here, then press Sync. The sync window gets that login.",
                                ),
                        )
                        .child(div().max_w(px(480.)).child(Input::new(&self.login_token))),
                )
                .child(stat_grid(&self.stats, &theme))
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().font_semibold().child("Recent runs"))
                        .child(log),
                ),
        )
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let running = self.status.running.is_some();
        let data_dir = self.store.data_dir().to_path_buf();

        let row = |title: &'static str, description: &'static str, control: AnyElement| {
            h_flex()
                .gap_4()
                .py_3()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    v_flex()
                        .flex_1()
                        .gap_0p5()
                        .child(div().font_medium().child(title))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(description),
                        ),
                )
                .child(control)
        };

        page(
            "Settings",
            "Everything lives in one folder: archive.db, media/, sync-captures/ and the Chrome profile.",
            v_flex()
                .child(row(
                    "Data folder",
                    "Back this folder up to keep your archive.",
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .max_w(px(260.))
                                .truncate()
                                .child(data_dir.display().to_string()),
                        )
                        .child(
                            Button::new("open-data")
                                .outline()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Open")
                                .on_click(move |_, _, cx| cx.open_with_system(&data_dir)),
                        )
                        .into_any_element(),
                ))
                .child(row(
                    "Export",
                    "Writes a consistent copy of archive.db plus a portable likes.json.",
                    Button::new("export")
                        .outline()
                        .small()
                        .label("Export…")
                        .disabled(running)
                        .on_click(cx.listener(|this, _, window, cx| this.pick_export_folder(window, cx)))
                        .into_any_element(),
                ))
                .child(row(
                    "Import like.js",
                    "From X's \"Download an archive of your data\". Adds likes the timeline no longer shows.",
                    Button::new("import")
                        .outline()
                        .small()
                        .label("Choose file…")
                        .disabled(running)
                        .on_click(cx.listener(|this, _, window, cx| this.pick_like_js(window, cx)))
                        .into_any_element(),
                ))
                .child(row(
                    "Rebuild from captures",
                    "Re-imports every saved capture with the current parser.",
                    Button::new("rebuild")
                        .outline()
                        .small()
                        .label("Rebuild…")
                        .disabled(running)
                        .on_click(cx.listener(|this, _, window, cx| this.confirm_rebuild(window, cx)))
                        .into_any_element(),
                )),
        )
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        self.images.update(cx, |images, _| images.begin_frame());
        let content = match self.page {
            Page::Likes => self.render_likes(window, cx).into_any_element(),
            Page::Sync => self.render_sync(cx).into_any_element(),
            Page::Settings => self.render_settings(cx).into_any_element(),
        };
        let lightbox = self.render_lightbox(window, cx);
        div()
            .relative()
            .size_full()
            .child(
                h_flex()
                    .size_full()
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(content)),
            )
            .children(lightbox)
    }
}

fn page(
    title: &'static str,
    description: &'static str,
    body: impl IntoElement,
) -> impl IntoElement {
    div().id(title).size_full().overflow_y_scroll().child(
        v_flex()
            .max_w(px(760.))
            .gap_5()
            .px_8()
            .py_6()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xl().font_semibold().child(title))
                    .child(div().text_sm().opacity(0.7).child(description)),
            )
            .child(body),
    )
}

fn stat_grid(stats: &Stats, theme: &gpui_kit::component::Theme) -> impl IntoElement {
    let cell = |label: &'static str, value: String| {
        v_flex()
            .flex_1()
            .gap_0p5()
            .p_3()
            .rounded_lg()
            .bg(theme.muted.opacity(0.5))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(div().text_lg().font_semibold().child(value))
    };
    h_flex()
        .gap_2()
        .child(cell("Likes", format_count(stats.likes)))
        .child(cell("Authors", format_count(stats.authors)))
        .child(cell(
            "Media saved",
            format!(
                "{} / {}",
                format_count(stats.media_local),
                format_count(stats.media)
            ),
        ))
        .child(cell(
            "Last seen",
            stats
                .last_seen_at
                .as_deref()
                .map(short_date)
                .unwrap_or_else(|| "never".into()),
        ))
}

fn format_time(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| iso.to_owned())
}
