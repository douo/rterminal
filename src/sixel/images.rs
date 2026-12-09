//! The decoded SIXEL image layer.
//!
//! Images live alongside — not inside — the terminal grid: the grid only
//! reserves blank layout space for them, while the pixels are kept here as
//! [`RenderImage`]s and painted by the renderer. [`TerminalImages`] owns that
//! collection together with the bookkeeping that keeps image rows aligned with
//! the text that scrolls and erases around them.

use std::sync::Arc;

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::sixel::SixelImage;
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use gpui::{Pixels, RenderImage, px};

#[derive(Clone)]
pub(crate) struct TerminalImage {
    pub(crate) row: isize,
    pub(crate) col: usize,
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    /// 图片属于主屏还是 alt screen（DSP-2）。两个屏是独立的绘制面：主屏图片
    /// 不该浮在 vim/less 之上，alt screen 里预览的图片退出后也不该残留在主屏。
    /// 渲染与滚动/擦除记账都按当前屏过滤。
    pub(crate) alt_screen: bool,
    pub(crate) image: Arc<RenderImage>,
    pixel_bytes: usize,
}

impl TerminalImage {
    #[inline]
    fn intersects_rows(&self, region_top: isize, region_bottom: isize) -> bool {
        let image_bottom = self.row + self.rows as isize;
        self.row < region_bottom && image_bottom > region_top
    }
}

/// Owns the live set of placed images and the invariants that keep them in sync
/// with the terminal grid.
#[derive(Clone)]
pub(crate) struct TerminalImages {
    images: Arc<Vec<TerminalImage>>,
    total_pixel_bytes: usize,
}

impl Default for TerminalImages {
    fn default() -> Self {
        Self {
            images: Arc::new(Vec::new()),
            total_pixel_bytes: 0,
        }
    }
}

impl TerminalImages {
    /// Cap on retained images and total pixel memory, bounding memory growth.
    /// The oldest images are dropped past either limit.
    const MAX_IMAGES: usize = 128;
    const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    pub(crate) fn iter(&self) -> std::slice::Iter<'_, TerminalImage> {
        self.images.iter()
    }

    /// Decode and place a SIXEL image at its anchor, reserving grid layout below it.
    ///
    /// Returns `false` (storing nothing) if the payload does not form a valid image.
    ///
    /// [`reserve_sixel_layout`] reserves vertical space with real line feeds; when
    /// the anchor sits near the bottom margin those scroll the grid and emit
    /// `Scroll` events. The terminal drains those events into [`Self::scroll_region`],
    /// which moves this freshly-stored image up in lockstep so it lands inside the
    /// reserved region rather than below the viewport.
    pub(crate) fn store<T: EventListener>(
        &mut self,
        image: SixelImage,
        cell_width: Pixels,
        line_height: Pixels,
        alt_screen: bool,
        processor: &mut Processor<StdSyncHandler>,
        term: &mut Term<T>,
    ) -> bool {
        let row = image.row;
        let col = image.col;
        let occupied_cols = sixel_occupied_cells(image.width, cell_width);
        let occupied_rows = sixel_occupied_cells(image.height, line_height);
        let pixel_bytes = image.rgba.len();
        let Some(render_image) = render_image_from_sixel(image) else {
            return false;
        };

        let images = Arc::make_mut(&mut self.images);
        images.push(TerminalImage {
            row: row as isize,
            col,
            cols: occupied_cols,
            rows: occupied_rows,
            alt_screen,
            image: render_image,
            pixel_bytes,
        });
        self.total_pixel_bytes = self.total_pixel_bytes.saturating_add(pixel_bytes);

        let mut drop_count = 0usize;
        while images.len() - drop_count > Self::MAX_IMAGES
            || (images.len() - drop_count > 1 && self.total_pixel_bytes > Self::MAX_IMAGE_BYTES)
        {
            self.total_pixel_bytes = self
                .total_pixel_bytes
                .saturating_sub(images[drop_count].pixel_bytes);
            drop_count += 1;
        }
        if drop_count > 0 {
            images.drain(0..drop_count);
        }

        reserve_sixel_layout(processor, term, occupied_cols, occupied_rows, row);
        true
    }

    /// Move images intersecting `[region_top, region_bottom)` by `delta` rows,
    /// dropping any pushed fully out of the region. Only images on the given
    /// screen are affected: vim scrolling inside the alt screen must not drag
    /// main-screen images around.
    pub(crate) fn scroll_region(
        &mut self,
        region_top: usize,
        region_bottom: usize,
        delta: i32,
        alt_screen: bool,
    ) {
        if self.images.is_empty() {
            return;
        }
        let images = Arc::make_mut(&mut self.images);
        scroll_images_in_region(images, region_top, region_bottom, delta, alt_screen);
        self.total_pixel_bytes = images.iter().map(|img| img.pixel_bytes).sum();
    }

    /// Drop images on the given screen intersecting `[region_top, region_bottom)`.
    pub(crate) fn erase_region(
        &mut self,
        region_top: usize,
        region_bottom: usize,
        alt_screen: bool,
    ) {
        if self.images.is_empty() {
            return;
        }
        let images = Arc::make_mut(&mut self.images);
        erase_images_in_region(images, region_top, region_bottom, alt_screen);
        self.total_pixel_bytes = images.iter().map(|img| img.pixel_bytes).sum();
    }
}

fn render_image_from_sixel(mut sixel: SixelImage) -> Option<Arc<RenderImage>> {
    if sixel.width == 0 || sixel.height == 0 || sixel.rgba.len() != sixel.width * sixel.height * 4 {
        return None;
    }

    for pixel in sixel.rgba.chunks_exact_mut(4) {
        let [r, _, b, _] = pixel else { unreachable!() };
        std::mem::swap(r, b);
    }

    let pixels = image::RgbaImage::from_raw(sixel.width as u32, sixel.height as u32, sixel.rgba)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// Reserve `occupied_rows` of vertical layout for an image anchored at `anchor_row`,
/// returning how many rows the grid actually scrolled to make room.
///
/// Space is reserved with real line feeds rather than `CUD` (`ESC[nB`): cursor-down
/// clamps at the bottom margin and never scrolls, so an image anchored near the
/// bottom would not push content up to make room and would be painted (mostly)
/// below the viewport. A line feed scrolls at the bottom margin and emits a `Scroll`
/// event, which moves the stored image up in lockstep so it lands inside the
/// reserved region.
fn reserve_sixel_layout<T: EventListener>(
    processor: &mut Processor<StdSyncHandler>,
    term: &mut Term<T>,
    occupied_cols: usize,
    occupied_rows: usize,
    anchor_row: usize,
) -> usize {
    let mut reservation = Vec::with_capacity(32);
    if occupied_cols > 0 {
        reservation.extend_from_slice(format!("\x1b[{}C", occupied_cols).as_bytes());
    }
    for _ in 0..occupied_rows.max(1) {
        reservation.push(b'\r');
        reservation.push(b'\n');
    }
    processor.advance(term, &reservation);

    let content = term.renderable_content();
    let cursor_row = (content.cursor.point.line.0 + content.display_offset as i32).max(0) as usize;
    anchor_row
        .saturating_add(occupied_rows)
        .saturating_sub(cursor_row)
}

fn sixel_occupied_cells(image_px: usize, cell_px: Pixels) -> usize {
    let cell_px = f32::from(cell_px.max(px(1.0)));
    ((image_px as f32) / cell_px).ceil().max(1.0) as usize
}

fn scroll_images_in_region(
    images: &mut Vec<TerminalImage>,
    region_top: usize,
    region_bottom: usize,
    delta: i32,
    alt_screen: bool,
) {
    if delta == 0 || region_top >= region_bottom {
        return;
    }

    let region_top = region_top as isize;
    let region_bottom = region_bottom as isize;
    let delta = delta as isize;
    images.retain_mut(|image| {
        if image.alt_screen != alt_screen || !image.intersects_rows(region_top, region_bottom) {
            return true;
        }
        image.row += delta;
        image.intersects_rows(region_top, region_bottom)
    });
}

fn erase_images_in_region(
    images: &mut Vec<TerminalImage>,
    region_top: usize,
    region_bottom: usize,
    alt_screen: bool,
) {
    if region_top >= region_bottom {
        return;
    }

    let region_top = region_top as isize;
    let region_bottom = region_bottom as isize;
    images.retain(|image| {
        image.alt_screen != alt_screen || !image.intersects_rows(region_top, region_bottom)
    });
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::Term;
    use alacritty_terminal::event::EventListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::sixel::decode_sixel_payload;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use gpui::px;

    use super::{
        TerminalImage, erase_images_in_region, reserve_sixel_layout, scroll_images_in_region,
        sixel_occupied_cells,
    };
    use crate::sixel::parser::{SixelStreamAction, SixelStreamParser};
    use crate::terminal::GridSize;

    /// Test event sink: the layout tests only inspect the resulting grid, not the
    /// emitted events, so the default no-op `send_event` is enough.
    struct NoopListener;
    impl EventListener for NoopListener {}

    fn test_image(row: isize, rows: usize, alt_screen: bool) -> TerminalImage {
        let pixels = image::RgbaImage::from_raw(1, 1, vec![0, 0, 0, 255]).unwrap();
        TerminalImage {
            row,
            col: 0,
            cols: 1,
            rows,
            alt_screen,
            image: std::sync::Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)])),
            pixel_bytes: 4,
        }
    }

    #[test]
    fn sixel_layout_reservation_places_following_text_below_image() {
        let mut term = Term::new(
            Config::default(),
            &GridSize { cols: 80, rows: 6 },
            NoopListener,
        );
        let mut processor = Processor::<StdSyncHandler>::new();
        let mut parser = SixelStreamParser::default();
        let actions = parser.advance(b"before\r\n\x1bPq\"1;1;1;36#1~\x1b\\after");

        for action in actions {
            match action {
                SixelStreamAction::Bytes(bytes) => processor.advance(&mut term, &bytes),
                SixelStreamAction::Sixel(payload) => {
                    let content = term.renderable_content();
                    let row = (content.cursor.point.line.0 + content.display_offset as i32).max(0)
                        as usize;
                    let col = content.cursor.point.column.0;
                    let image = decode_sixel_payload(row, col, &payload).unwrap();
                    reserve_sixel_layout(
                        &mut processor,
                        &mut term,
                        sixel_occupied_cells(image.width, px(8.0)),
                        sixel_occupied_cells(image.height, px(18.0)),
                        row,
                    );
                }
                _ => panic!("unexpected stream action"),
            }
        }

        let rendered: String = (0..5)
            .map(|col| term.grid()[Line(3)][Column(col)].c)
            .collect();
        assert_eq!(rendered, "after");
    }

    #[test]
    fn sixel_layout_reservation_reports_scroll_when_image_starts_at_bottom() {
        let mut term = Term::new(
            Config::default(),
            &GridSize { cols: 80, rows: 4 },
            NoopListener,
        );
        let mut processor = Processor::<StdSyncHandler>::new();

        processor.advance(&mut term, b"\x1b[4;1H");
        let scrolled_rows = reserve_sixel_layout(&mut processor, &mut term, 1, 2, 3);
        processor.advance(&mut term, b"after");

        let rendered: String = (0..5)
            .map(|col| term.grid()[Line(3)][Column(col)].c)
            .collect();
        assert_eq!(scrolled_rows, 2);
        assert_eq!(rendered, "after");
    }

    #[test]
    fn sixel_images_follow_normal_text_scrollback() {
        let mut term = Term::new(
            Config::default(),
            &GridSize { cols: 80, rows: 4 },
            NoopListener,
        );
        let mut processor = Processor::<StdSyncHandler>::new();
        let mut images = vec![test_image(2, 3, false)];

        processor.advance(&mut term, b"one\r\ntwo\r\nthree\r\nfour");
        let mut feed_and_scroll = |images: &mut Vec<TerminalImage>, bytes: &[u8]| {
            let before = term.grid().history_size();
            processor.advance(&mut term, bytes);
            let after = term.grid().history_size();
            if after > before {
                scroll_images_in_region(
                    images,
                    0,
                    usize::MAX / 2,
                    -((after - before) as i32),
                    false,
                );
            }
        };

        feed_and_scroll(&mut images, b"\r\nfive");
        assert_eq!(images[0].row, 1);

        feed_and_scroll(&mut images, b"\r\nsix\r\nseven\r\neight");
        assert_eq!(images[0].row, -2);

        feed_and_scroll(&mut images, b"\r\nnine");
        assert!(images.is_empty());
    }

    #[test]
    fn terminal_region_scroll_moves_intersecting_sixel_images() {
        let mut images = vec![test_image(2, 2, false), test_image(5, 1, false)];

        scroll_images_in_region(&mut images, 1, 4, -1, false);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].row, 1);
        assert_eq!(images[1].row, 5);

        scroll_images_in_region(&mut images, 1, 4, -3, false);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].row, 5);
    }

    /// 回归（DSP-2）：滚动/擦除只影响同一屏的图片。vim 在 alt screen 里滚动
    /// 不能拖动主屏图片，alt screen 的清屏也不能把主屏图片抹掉。
    #[test]
    fn scroll_and_erase_only_touch_images_on_the_same_screen() {
        let mut images = vec![test_image(2, 2, false), test_image(2, 2, true)];

        // alt screen 内滚动：只动 alt 图片。
        scroll_images_in_region(&mut images, 0, 10, -1, true);
        assert_eq!(images[0].row, 2);
        assert_eq!(images[1].row, 1);

        // alt screen 内擦除：只删 alt 图片。
        erase_images_in_region(&mut images, 0, 10, true);
        assert_eq!(images.len(), 1);
        assert!(!images[0].alt_screen);
    }

    #[test]
    fn terminal_erase_removes_intersecting_sixel_images() {
        let mut images = vec![test_image(2, 2, false), test_image(5, 1, false)];

        erase_images_in_region(&mut images, 0, 4, false);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].row, 5);
    }
}
