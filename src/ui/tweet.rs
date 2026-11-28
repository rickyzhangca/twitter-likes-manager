//! Rendering of one archived tweet (and its quoted tweet).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

use gpui_kit::assets::IconName;
use gpui_kit::component::StyledExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use regex::Regex;

use crate::parse::{Card, MediaKind};
use crate::store::{MediaView, TweetView};

pub type Action = Rc<dyn Fn(&mut Window, &mut App)>;
pub type TagAction = Rc<dyn Fn(&str, &mut Window, &mut App)>;
/// Opens a media item in the lightbox.
pub type MediaAction = Rc<dyn Fn(&MediaView, &mut Window, &mut App)>;

/// Link color: the theme's `link` is near-black, which made links look like plain text.
pub fn link_color() -> Hsla {
    rgb(0x1d9bf0).into()
}

/// The video currently playing inline: its local file and latest frame.
pub struct NowPlaying {
    pub path: PathBuf,
    pub frame: std::sync::Arc<RenderImage>,
}

pub struct RowActions {
    pub edit_tags: Action,
    pub delete: Action,
    pub filter_tag: TagAction,
    pub open_media: MediaAction,
}

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s<>"]+[^\s<>".,;:!?)\]}'"]"#).expect("valid regex"));

/// `media_height` caps how tall a single picture may be.
pub fn tweet_row(
    tweet: &TweetView,
    actions: RowActions,
    playing: Option<&NowPlaying>,
    media_height: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let id = tweet.id.clone();
    let url = tweet.url.clone();

    let header = h_flex()
        .gap_1p5()
        .items_center()
        .min_w_0()
        .child(
            div()
                .font_semibold()
                .text_sm()
                .truncate()
                .child(tweet.author.display_name.clone()),
        )
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .whitespace_nowrap()
                .child(format!(
                    "@{} · {}",
                    tweet.author.username,
                    short_date(&tweet.created_at)
                )),
        )
        .when(tweet.like_count > 0, |row| {
            row.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .whitespace_nowrap()
                    .child(format!(
                        "♥ {} · {} replies",
                        format_count(tweet.like_count),
                        format_count(tweet.reply_count)
                    )),
            )
        })
        .when(tweet.state == "archive-only", |row| {
            row.child(badge(
                "from X data archive",
                theme.muted,
                theme.muted_foreground,
            ))
        })
        .when(tweet.state == "protected", |row| {
            row.child(badge("protected", theme.muted, theme.muted_foreground))
        })
        .child(div().flex_1())
        .child(
            h_flex()
                .gap_0p5()
                .flex_shrink_0()
                .child(
                    Button::new(SharedString::from(format!("open-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::ExternalLink)
                        .tooltip("Open on X")
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .child({
                    let edit = actions.edit_tags.clone();
                    Button::new(SharedString::from(format!("tags-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Star)
                        .tooltip("Edit tags")
                        .on_click(move |_, window, cx| edit(window, cx))
                })
                .child({
                    let delete = actions.delete.clone();
                    Button::new(SharedString::from(format!("delete-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .tooltip("Delete from archive")
                        .on_click(move |_, window, cx| delete(window, cx))
                }),
        );

    let mut body = v_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .child(header)
        .children(reply_context(tweet, cx))
        .children(rich_text(&tweet.text, &format!("text-{id}")))
        .children(media_block(
            &tweet.media,
            &id,
            media_height,
            playing,
            &actions.open_media,
            cx,
        ))
        .children(card_block(tweet, cx));

    if let Some(quoted) = &tweet.quoted {
        body = body.child(quoted_block(
            quoted,
            playing,
            media_height * 0.6,
            &actions.open_media,
            cx,
        ));
    }

    if !tweet.tags.is_empty() {
        let filter = actions.filter_tag.clone();
        body = body.child(
            h_flex()
                .gap_1()
                .flex_wrap()
                .children(tweet.tags.iter().map(|tag| {
                    let filter = filter.clone();
                    let name = tag.clone();
                    div()
                        .id(SharedString::from(format!("tag-{id}-{tag}")))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .bg(theme.secondary)
                        .text_color(theme.secondary_foreground)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.secondary_hover))
                        .on_click(move |_, window, cx| filter(&name, window, cx))
                        .child(format!("#{tag}"))
                })),
        );
    }

    h_flex()
        .items_start()
        .gap_3()
        .px_5()
        .py_4()
        .border_b_1()
        .border_color(theme.border)
        .child(avatar(
            tweet.author.avatar.as_deref(),
            &tweet.author.display_name,
            px(40.),
            cx,
        ))
        .child(body)
        .into_any_element()
}

fn quoted_block(
    tweet: &TweetView,
    playing: Option<&NowPlaying>,
    media_height: Pixels,
    open_media: &MediaAction,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let url = tweet.url.clone();
    v_flex()
        .id(SharedString::from(format!("quote-{}", tweet.id)))
        .gap_2()
        .p_3()
        .rounded_xl()
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|style| style.bg(theme.muted.opacity(0.4)))
        .on_click(move |_, _, cx| cx.open_url(&url))
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .min_w_0()
                .child(avatar(
                    tweet.author.avatar.as_deref(),
                    &tweet.author.display_name,
                    px(20.),
                    cx,
                ))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .truncate()
                        .child(tweet.author.display_name.clone()),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .whitespace_nowrap()
                        .child(format!(
                            "@{} · {}",
                            tweet.author.username,
                            short_date(&tweet.created_at)
                        )),
                ),
        )
        .children(rich_text(&tweet.text, &format!("qtext-{}", tweet.id)))
        .children(media_block(
            &tweet.media,
            &format!("q{}", tweet.id),
            media_height,
            playing,
            open_media,
            cx,
        ))
        .into_any_element()
}

fn reply_context(tweet: &TweetView, cx: &App) -> Option<AnyElement> {
    let (status, username) = tweet.reply_to.clone()?;
    let url = match &username {
        Some(user) => format!("https://x.com/{user}/status/{status}"),
        None => format!("https://x.com/i/web/status/{status}"),
    };
    let theme = cx.theme();
    Some(
        h_flex()
            .gap_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child("Replying to")
            .child(
                div()
                    .id(SharedString::from(format!("reply-{}", tweet.id)))
                    .text_color(link_color())
                    .cursor_pointer()
                    .hover(|style| style.underline())
                    .on_click(move |_, _, cx| cx.open_url(&url))
                    .child(
                        username
                            .map(|user| format!("@{user}"))
                            .unwrap_or_else(|| "a tweet".into()),
                    ),
            )
            .into_any_element(),
    )
}

/// Tweet text with clickable, shortened links.
fn rich_text(text: &str, id: &str) -> Option<AnyElement> {
    if text.is_empty() {
        return None;
    }

    let mut display = String::with_capacity(text.len());
    let mut ranges = Vec::new();
    let mut urls = Vec::new();
    let mut last = 0;
    for found in URL_RE.find_iter(text) {
        display.push_str(&text[last..found.start()]);
        let start = display.len();
        display.push_str(&display_url(found.as_str()));
        ranges.push(start..display.len());
        urls.push(found.as_str().to_owned());
        last = found.end();
    }
    display.push_str(&text[last..]);

    let link = HighlightStyle {
        color: Some(link_color()),
        ..Default::default()
    };
    let styled =
        StyledText::new(display).with_highlights(ranges.iter().cloned().map(|range| (range, link)));
    Some(
        div()
            .text_sm()
            .child(
                InteractiveText::new(SharedString::from(id.to_owned()), styled)
                    .on_click(ranges, move |ix, _, cx| cx.open_url(&urls[ix])),
            )
            .into_any_element(),
    )
}

fn display_url(url: &str) -> String {
    let trimmed = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.");
    if trimmed.chars().count() > 48 {
        format!("{}…", trimmed.chars().take(47).collect::<String>())
    } else {
        trimmed.to_owned()
    }
}

fn media_block(
    media: &[MediaView],
    id: &str,
    max_height: Pixels,
    playing: Option<&NowPlaying>,
    open_media: &MediaAction,
    cx: &App,
) -> Option<AnyElement> {
    if media.is_empty() {
        return None;
    }

    // Justified rows: tiles in a row share one height and get widths in
    // proportion to their aspect ratios, so every picture is shown whole.
    let ratios: Vec<f32> = media.iter().map(tile_aspect).collect();
    let row_sizes = justified_rows(&ratios, MEDIA_WIDTH, (max_height * 0.7).as_f32());
    let row_height = max_height;

    let gap = px(4.);
    let mut start = 0;
    let rows = row_sizes.into_iter().map(|size| {
        let items = &media[start..start + size];
        let first = start;
        start += size;
        let ratios: Vec<f32> = items.iter().map(tile_aspect).collect();
        let total: f32 = ratios.iter().sum();
        // Never wider than the row is when at full height.
        let max_width = row_height * total + gap * (size as f32 - 1.);
        h_flex().gap(gap).w_full().max_w(max_width).children(
            items
                .iter()
                .zip(ratios)
                .enumerate()
                .map(|(col, (item, ratio))| {
                    div()
                        .flex_basis(px(0.))
                        .flex_grow(ratio)
                        .min_w_0()
                        .child(media_tile(
                            item,
                            &format!("{id}-m{}", first + col),
                            ratio,
                            playing,
                            open_media,
                            cx,
                        ))
                }),
        )
    });
    Some(v_flex().gap(gap).children(rows).into_any_element())
}

/// Width a tweet's media usually gets in the list (row width minus avatar and padding).
const MEDIA_WIDTH: f32 = 860.;

/// Splits pictures into rows: a row takes pictures until, laid out side by
/// side across `width`, it would be no taller than `target` (or holds 4).
/// Portraits therefore share a row while wide pictures get their own.
fn justified_rows(ratios: &[f32], width: f32, target: f32) -> Vec<usize> {
    let mut rows = Vec::new();
    let mut count = 0;
    let mut sum = 0.;
    for ratio in ratios {
        count += 1;
        sum += ratio;
        if count == 4 || width / sum <= target {
            rows.push(count);
            count = 0;
            sum = 0.;
        }
    }
    if count > 0 {
        // A lone leftover looks odd under a full row; borrow one if possible.
        if count == 1 && rows.last().is_some_and(|&last| last >= 3) {
            *rows.last_mut().unwrap() -= 1;
            count += 1;
        }
        rows.push(count);
    }
    rows
}

/// Picture ratio, clamped so extreme panoramas or strips stay usable; videos
/// without a poster default to 16:9.
pub fn tile_aspect(media: &MediaView) -> f32 {
    media.aspect.unwrap_or(16. / 9.).clamp(0.3, 4.)
}

fn media_tile(
    media: &MediaView,
    id: &str,
    aspect: f32,
    playing: Option<&NowPlaying>,
    open_media: &MediaAction,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let is_video = media.kind != MediaKind::Photo;
    let preview: Option<PathBuf> = if is_video {
        media.poster.clone()
    } else {
        media.local.clone()
    };
    let muted = theme.muted_foreground;
    let open = open_media.clone();
    let item = media.clone();

    let mut tile = div()
        .id(SharedString::from(id.to_owned()))
        .relative()
        .w_full()
        .aspect_ratio(aspect)
        .rounded_lg()
        .overflow_hidden()
        .bg(theme.muted)
        .cursor_pointer()
        .on_click(move |_, window, cx| {
            // Inside a quoted tweet, don't also open the quoted tweet.
            cx.stop_propagation();
            open(&item, window, cx);
        });

    let frame = playing
        .filter(|now| is_video && media.local.as_deref() == Some(now.path.as_path()))
        .map(|now| now.frame.clone());
    let is_playing = frame.is_some();

    tile = match (frame, preview) {
        (Some(frame), _) => tile.bg(black()).child(
            img(frame)
                .size_full()
                .rounded_lg()
                .object_fit(ObjectFit::Contain),
        ),
        (None, Some(path)) => tile.child(
            img(path)
                .size_full()
                .rounded_lg()
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || placeholder("Image unavailable", muted)),
        ),
        (None, None) if is_video => tile,
        (None, None) => tile.child(placeholder("Not downloaded — click to open on X", muted)),
    };

    if is_video && !is_playing {
        tile = tile.child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(44.))
                        .rounded_full()
                        .bg(black().opacity(0.55))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::Play).text_color(white())),
                ),
        );
        if media.kind == MediaKind::Gif {
            tile = tile.child(
                div()
                    .absolute()
                    .left_2()
                    .bottom_2()
                    .px_1p5()
                    .rounded_sm()
                    .bg(black().opacity(0.6))
                    .text_xs()
                    .text_color(white())
                    .child("GIF"),
            );
        }
    }

    tile.into_any_element()
}

fn placeholder(label: &'static str, color: Hsla) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(color)
        .child(label)
        .into_any_element()
}

fn card_block(tweet: &TweetView, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    match tweet.card.as_ref()? {
        Card::Poll {
            choices, is_final, ..
        } => {
            let total: i64 = choices.iter().map(|choice| choice.count).sum();
            Some(
                v_flex()
                    .gap_1p5()
                    .p_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .children(choices.iter().map(|choice| {
                        let share = if total > 0 {
                            choice.count as f32 / total as f32
                        } else {
                            0.
                        };
                        div()
                            .relative()
                            .rounded_md()
                            .overflow_hidden()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left_0()
                                    .w(relative(share))
                                    .bg(theme.muted),
                            )
                            .child(
                                h_flex()
                                    .relative()
                                    .justify_between()
                                    .px_2()
                                    .py_1()
                                    .child(choice.label.clone())
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("{}%", (share * 100.).round())),
                                    ),
                            )
                    }))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} vote{}{}",
                                format_count(total),
                                if total == 1 { "" } else { "s" },
                                if *is_final { " · Final results" } else { "" }
                            )),
                    )
                    .into_any_element(),
            )
        }
        Card::Link {
            url,
            title,
            description,
            domain,
            ..
        } => {
            let url = url.clone();
            let mut card = v_flex()
                .id(SharedString::from(format!("card-{}", tweet.id)))
                .rounded_xl()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .cursor_pointer()
                .hover(|style| style.bg(theme.muted.opacity(0.4)))
                .on_click(move |_, _, cx| {
                    if let Some(url) = &url {
                        cx.open_url(url);
                    }
                });
            if let Some(path) = &tweet.card_image {
                card = card.child(
                    img(path.clone())
                        .w_full()
                        .h(px(200.))
                        .object_fit(ObjectFit::Cover)
                        .with_fallback(|| div().into_any_element()),
                );
            }
            Some(
                card.child(
                    v_flex()
                        .gap_0p5()
                        .p_3()
                        .text_sm()
                        .children(domain.clone().map(|domain| {
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(domain)
                        }))
                        .children(title.clone().map(|title| div().font_medium().child(title)))
                        .children(description.clone().map(|description| {
                            div()
                                .text_color(theme.muted_foreground)
                                .line_clamp(2)
                                .child(description)
                        })),
                )
                .into_any_element(),
            )
        }
    }
}

pub fn avatar(path: Option<&Path>, name: &str, size: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let initial: String = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    let fallback_bg = theme.muted;
    let fallback_fg = theme.muted_foreground;
    let fallback = move || {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(fallback_bg)
            .text_color(fallback_fg)
            .text_xs()
            .child(initial.clone())
            .into_any_element()
    };

    div()
        .size(size)
        .flex_shrink_0()
        .rounded_full()
        .overflow_hidden()
        .bg(fallback_bg)
        .child(match path {
            Some(path) => img(path.to_path_buf())
                .size_full()
                .rounded_full()
                .object_fit(ObjectFit::Cover)
                .with_fallback(fallback)
                .into_any_element(),
            None => fallback(),
        })
        .into_any_element()
}

fn badge(label: &'static str, bg: Hsla, fg: Hsla) -> Div {
    div()
        .px_1p5()
        .rounded_sm()
        .text_xs()
        .bg(bg)
        .text_color(fg)
        .whitespace_nowrap()
        .child(label)
}

pub fn short_date(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|_| iso.chars().take(10).collect())
}

pub fn format_count(value: i64) -> String {
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 { format!("-{out}") } else { out }
}

#[cfg(test)]
mod tests {
    use super::justified_rows;

    #[test]
    fn rows_follow_aspect_ratios() {
        // Four portraits share one row; two landscapes do too; three wide panoramas don't.
        assert_eq!(justified_rows(&[0.5; 4], 860., 450.), [4]);
        assert_eq!(justified_rows(&[1.5, 1.5], 860., 450.), [2]);
        assert_eq!(justified_rows(&[3., 3., 3.], 860., 450.), [1, 1, 1]);
        assert_eq!(justified_rows(&[1.0; 5], 860., 450.), [2, 2, 1]);
        assert_eq!(justified_rows(&[0.5; 5], 860., 450.), [3, 2]);
    }
}
