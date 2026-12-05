//! Masonry (column) layout for the grid view. Pure geometry: each tweet gets
//! a tile in the currently shortest column; tiles keep their picture's ratio
//! and leave room for a few lines of the tweet's text.

pub const GAP: f32 = 12.;
pub const PADDING: f32 = 20.;
pub const CAPTION: f32 = 34.;
const MIN_COLUMN: f32 = 340.;
const MAX_COLUMNS: usize = 5;
pub const TEXT_SIZE: f32 = 13.;
pub const TEXT_LINE: f32 = 18.;
pub const TEXT_PAD: f32 = 8.;
/// Text lines shown under a picture, and for tweets without media.
const MEDIA_TEXT_LINES: usize = 3;
const TEXT_ONLY_LINES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tile {
    pub ix: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    /// Picture area (0 without media); the text and the caption follow.
    pub media_h: f32,
    /// Lines of text to show (clamped), and the height they take.
    pub text_lines: usize,
    pub text_h: f32,
}

impl Tile {
    pub fn h(&self) -> f32 {
        self.media_h + self.text_h + CAPTION
    }
}

/// One tweet: its first picture's width/height ratio (`Some(None)` when the
/// ratio is unknown, `None` without media) and its text.
pub struct Item<'a> {
    pub media: Option<Option<f32>>,
    pub text: &'a str,
}

/// Estimated wrapped line count of `text` at `width` px. CJK and other wide
/// characters take a full em, everything else about half.
fn wrapped_lines(text: &str, width: f32) -> usize {
    let per_line = (width / TEXT_SIZE).max(1.);
    text.trim()
        .lines()
        .map(|line| {
            let ems: f32 = line
                .chars()
                .map(|c| if c as u32 >= 0x2E80 { 1. } else { 0.55 })
                .sum();
            // A little slack for word wrapping.
            ((ems * 1.08 / per_line).ceil() as usize).max(1)
        })
        .sum()
}

#[derive(Debug, Default)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub tiles: Vec<Tile>,
}

/// `items[i]` is `None` for a tweet without media, else the picture's
/// width/height ratio when known.
pub fn layout<'a>(width: f32, items: impl IntoIterator<Item = Item<'a>>) -> Layout {
    let inner = (width - 2. * PADDING).max(MIN_COLUMN);
    let columns = (((inner + GAP) / (MIN_COLUMN + GAP)).floor() as usize).clamp(1, MAX_COLUMNS);
    let column_width = (inner - GAP * (columns as f32 - 1.)) / columns as f32;
    let mut heights = vec![PADDING; columns];
    let mut tiles = Vec::new();

    for (ix, item) in items.into_iter().enumerate() {
        let (media_h, max_lines) = match item.media {
            None => (0., TEXT_ONLY_LINES),
            Some(aspect) => (
                column_width / aspect.unwrap_or(1.).clamp(0.4, 2.5),
                MEDIA_TEXT_LINES,
            ),
        };
        let mut text_lines = wrapped_lines(item.text, column_width - 2. * TEXT_PAD).min(max_lines);
        if item.media.is_none() {
            // A text card always shows something, even an empty tweet.
            text_lines = text_lines.max(1);
        }
        let text_h = if text_lines == 0 {
            0.
        } else {
            text_lines as f32 * TEXT_LINE + if item.media.is_none() { 2. } else { 1. } * TEXT_PAD
        };
        let (column, top) = heights
            .iter()
            .copied()
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((0, PADDING));
        let tile = Tile {
            ix,
            x: PADDING + column as f32 * (column_width + GAP),
            y: top,
            w: column_width,
            media_h,
            text_lines,
            text_h,
        };
        heights[column] = top + tile.h() + GAP;
        tiles.push(tile);
    }

    Layout {
        width,
        height: heights.into_iter().fold(0., f32::max) + PADDING,
        tiles,
    }
}

impl Layout {
    /// Tiles overlapping the vertical range `top..bottom`.
    pub fn visible(&self, top: f32, bottom: f32) -> impl Iterator<Item = &Tile> {
        self.tiles
            .iter()
            .filter(move |tile| tile.y < bottom && tile.y + tile.h() > top)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_shortest_column() {
        // 2 columns at this width.
        let item = |media, text| Item { media, text };
        let layout = layout(
            760.,
            [
                item(Some(Some(1.)), ""),
                item(Some(Some(0.5)), ""),
                item(None, "hello"),
                item(Some(None), ""),
            ],
        );
        let columns: Vec<f32> = layout.tiles.iter().map(|t| t.x).collect();
        assert_eq!(columns[0], PADDING);
        assert!(columns[1] > PADDING);
        // The square in column 0 is shorter than the tall one, so the third goes under it.
        assert_eq!(columns[2], PADDING);
        assert!((layout.tiles[1].media_h - 2. * layout.tiles[0].media_h).abs() < 0.01);
        assert_eq!(layout.tiles[2].media_h, 0.);
        assert_eq!(layout.tiles[2].text_lines, 1);
        assert_eq!(layout.visible(0., 100.).count(), 2);
    }

    #[test]
    fn text_lines_are_estimated_and_clamped() {
        assert_eq!(wrapped_lines("", 300.), 0);
        assert_eq!(wrapped_lines("short", 300.), 1);
        assert_eq!(wrapped_lines("a\nb\nc", 300.), 3);
        // 300px holds ~23 CJK characters per line.
        assert_eq!(wrapped_lines(&"中".repeat(40), 300.), 2);
        let long = "word ".repeat(200);
        let tile = layout(
            760.,
            [Item {
                media: Some(Some(1.)),
                text: &long,
            }],
        )
        .tiles[0];
        assert_eq!(tile.text_lines, MEDIA_TEXT_LINES);
        let tile = layout(
            760.,
            [Item {
                media: None,
                text: &long,
            }],
        )
        .tiles[0];
        assert_eq!(tile.text_lines, TEXT_ONLY_LINES);
    }

    #[test]
    fn caps_column_count() {
        let layout = layout(
            5000.,
            (0..10).map(|_| Item {
                media: Some(Some(1.)),
                text: "",
            }),
        );
        let mut xs: Vec<f32> = layout.tiles.iter().map(|t| t.x).collect();
        xs.dedup();
        xs.sort_by(f32::total_cmp);
        xs.dedup();
        assert_eq!(xs.len(), MAX_COLUMNS);
    }
}
