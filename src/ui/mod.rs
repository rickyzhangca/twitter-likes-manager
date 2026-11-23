mod image_cache;
mod tweet;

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
use crate::store::{Stats, Store, SyncLogEntry, TagCount, TweetQuery, TweetView};
use image_cache::LruImageCache;
use tweet::{RowActions, format_count, short_date};

actions!(app, [Quit]);

pub fn run(root: PathBuf) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.on_window_closed(|cx, _| cx.quit()).detach();

            let bounds = Bounds::centered(None, size(px(1180.), px(880.)), cx);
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
    images: Entity<LruImageCache>,
    stats: Stats,
    tags: Vec<TagCount>,
    sync_log: Vec<SyncLogEntry>,
    status: JobStatus,
    load_error: Option<String>,
    _search_debounce: Option<Task<()>>,
    _poll: Task<()>,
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
            query: TweetQuery::default(),
            ids: Vec::new(),
            cache: HashMap::new(),
            list: ListState::new(0, ListAlignment::Top, px(800.)),
            search,
            images: LruImageCache::new(64, cx),
            stats: Stats::default(),
            tags: Vec::new(),
            sync_log: Vec::new(),
            status: JobStatus::default(),
            load_error: None,
            _search_debounce: None,
            _poll: poll,
            _subscriptions: vec![subscription],
        };
        view.reload_all(cx);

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
        self.reload_ids(cx);
    }

    fn reload_ids(&mut self, cx: &mut Context<Self>) {
        match self.store.query_ids(&self.query) {
            Ok(ids) => {
                self.load_error = None;
                if ids != self.ids {
                    self.ids = ids;
                    self.list.reset(self.ids.len());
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

    fn render_likes(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sort = self.query.sort;
        let next_sort = crate::store::SortOrder::ALL[(crate::store::SortOrder::ALL
            .iter()
            .position(|s| *s == sort)
            .unwrap_or(0)
            + 1)
            % 4];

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
                Button::new("sort")
                    .outline()
                    .small()
                    .label(sort.label())
                    .tooltip("Change order")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_query(|q| q.sort = next_sort, cx)
                    })),
            );

        let mut subtitle = format!("{} likes", format_count(self.ids.len() as i64));
        if let Some(tag) = &self.query.tag {
            subtitle.push_str(&format!(" tagged #{tag}"));
        }
        if self.query.media_only {
            subtitle.push_str(" with media");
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
        } else {
            let list = list(
                self.list.clone(),
                cx.processor(|this, ix: usize, _window, cx| this.render_row(ix, cx)),
            )
            .size_full();
            div()
                .relative()
                .flex_1()
                .min_h_0()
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

    fn render_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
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
            .child(
                div()
                    .w_full()
                    .max_w(px(720.))
                    .child(tweet::tweet_row(&tweet, actions, cx)),
            )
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content = match self.page {
            Page::Likes => self.render_likes(cx).into_any_element(),
            Page::Sync => self.render_sync(cx).into_any_element(),
            Page::Settings => self.render_settings(cx).into_any_element(),
        };
        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(div().flex_1().min_w_0().h_full().child(content))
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
