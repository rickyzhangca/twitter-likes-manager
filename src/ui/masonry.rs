//! Masonry (column) layout for the grid view. Pure geometry: each tweet gets
//! a tile in the currently shortest column; tiles keep their picture's ratio.

pub const GAP: f32 = 12.;
pub const PADDING: f32 = 20.;
pub const CAPTION: f32 = 34.;
const MIN_COLUMN: f32 = 340.;
const MAX_COLUMNS: usize = 5;
/// Height of the text area for tweets without media.
const TEXT_CARD: f32 = 150.;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tile {
    pub ix: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    /// Picture (or text) area; the caption sits below it.
    pub media_h: f32,
}

impl Tile {
    pub fn h(&self) -> f32 {
        self.media_h + CAPTION
    }
}

#[derive(Debug, Default)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub tiles: Vec<Tile>,
}

/// `items[i]` is `None` for a tweet without media, else the picture's
/// width/height ratio when known.
pub fn layout(width: f32, items: impl IntoIterator<Item = Option<Option<f32>>>) -> Layout {
    let inner = (width - 2. * PADDING).max(MIN_COLUMN);
    let columns = (((inner + GAP) / (MIN_COLUMN + GAP)).floor() as usize).clamp(1, MAX_COLUMNS);
    let column_width = (inner - GAP * (columns as f32 - 1.)) / columns as f32;
    let mut heights = vec![PADDING; columns];
    let mut tiles = Vec::new();

    for (ix, item) in items.into_iter().enumerate() {
        let media_h = match item {
            None => TEXT_CARD,
            Some(aspect) => column_width / aspect.unwrap_or(1.).clamp(0.4, 2.5),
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
        let layout = layout(760., [Some(Some(1.)), Some(Some(0.5)), None, Some(None)]);
        let columns: Vec<f32> = layout.tiles.iter().map(|t| t.x).collect();
        assert_eq!(columns[0], PADDING);
        assert!(columns[1] > PADDING);
        // The square in column 0 is shorter than the tall one, so the third goes under it.
        assert_eq!(columns[2], PADDING);
        assert!((layout.tiles[1].media_h - 2. * layout.tiles[0].media_h).abs() < 0.01);
        assert_eq!(layout.tiles[2].media_h, TEXT_CARD);
        assert_eq!(layout.visible(0., 100.).count(), 2);
    }

    #[test]
    fn caps_column_count() {
        let layout = layout(5000., (0..10).map(|_| Some(Some(1.))));
        let mut xs: Vec<f32> = layout.tiles.iter().map(|t| t.x).collect();
        xs.dedup();
        xs.sort_by(f32::total_cmp);
        xs.dedup();
        assert_eq!(xs.len(), MAX_COLUMNS);
    }
}
