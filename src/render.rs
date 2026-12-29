use std::collections::HashMap;
use std::sync::Arc;

use alacritty_terminal::vte::ansi::CursorShape;
use gpui::{
    Bounds, ContentMask, Context, Corners, ExternalPaths, Font, FontFallbacks, FontStyle,
    FontWeight, Hitbox, HitboxBehavior, Hsla, MouseButton, Pixels, Render, ShapedLine, Window,
    canvas, div, fill, font, point, prelude::*, px, rgb, rgba, size,
};

use crate::cli::Theme;
use crate::convenience::cursor_indicator::cursor_color_for_focus;
use crate::grid_cells::{
    CellSnapshot, FLAG_BOLD, FLAG_ITALIC, FLAG_STRIKETHROUGH, FLAG_UNDERCURL, FLAG_UNDERLINE,
    RowSnapshot, ScreenSnapshot, SelectionPoint, iter_visual_cells, selection_row_col_range,
    visual_extra_cols_before_row,
};
use crate::sixel::TerminalImages;
use crate::{AgentTerminal, AgentTerminalInputHandler};

pub(crate) const LINE_HEIGHT_SCALE: f32 = 18.0 / 14.0;
pub(crate) const TEXT_PADDING_X: Pixels = px(12.0);
pub(crate) const TEXT_PADDING_Y: Pixels = px(1.0);
const MIN_TEXT_PADDING_Y: Pixels = px(1.0);
pub(crate) const CUSTOM_TITLE_BAR_HEIGHT: Pixels = px(32.0);
pub(crate) const STATUS_BAR_HEIGHT: Pixels = px(42.0);
const CURSOR_TRAIL_MIN_LEN_CELLS: f32 = 0.34;
const CURSOR_TRAIL_MAX_LEN_CELLS: f32 = 1.35;
const CURSOR_TRAIL_PRIMARY_ALPHA_SCALE: f32 = 0.62;
const CURSOR_TRAIL_SECONDARY_ALPHA_SCALE: f32 = 0.28;
const CURSOR_TRAIL_SECONDARY_LEN_SCALE: f32 = 1.6;
const MAX_CACHED_ROWS: usize = 512;

pub(crate) fn measure_text_width(
    window: &mut Window,
    font_family: &str,
    font_fallbacks: Option<&FontFallbacks>,
    font_size: Pixels,
    text: &str,
) -> Pixels {
    let mono = build_terminal_font(font_family, font_fallbacks);
    let run = gpui::TextRun {
        len: text.len(),
        font: mono,
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text.to_string().into(), font_size, &[run], None)
        .width
}

pub(crate) fn measure_cell_width(
    window: &mut Window,
    font_family: &str,
    font_fallbacks: Option<&FontFallbacks>,
    font_size: Pixels,
) -> Pixels {
    let mono = build_terminal_font(font_family, font_fallbacks);
    let font_id = window.text_system().resolve_font(&mono);
    if let Ok(advance) = window.text_system().advance(font_id, font_size, 'M') {
        return advance.width;
    }

    // advance 测量失败（字体名完全无效等）时，退到与渲染同一条 shaping 路径量
    // 一个 'M'（DSP-13）：渲染仍会用系统回退字体的真实 advance 画字，网格/PTY
    // winsize 必须用同一把尺子，否则视觉与网格错位。固定 px(8.0) 只是最后防线。
    let width = measure_text_width(window, font_family, font_fallbacks, font_size, "M");
    if width > px(0.0) { width } else { px(8.0) }
}

pub(crate) fn build_terminal_font(
    font_family: &str,
    font_fallbacks: Option<&FontFallbacks>,
) -> Font {
    let mut mono = font(font_family.to_string());
    mono.fallbacks = font_fallbacks.cloned();
    mono
}

fn build_font_variants(font_family: &str, font_fallbacks: Option<&FontFallbacks>) -> [Font; 4] {
    let regular = build_terminal_font(font_family, font_fallbacks);
    let mut bold = regular.clone();
    bold.weight = FontWeight::BOLD;
    let mut italic = regular.clone();
    italic.style = FontStyle::Italic;
    let mut bold_italic = bold.clone();
    bold_italic.style = FontStyle::Italic;
    [regular, bold, italic, bold_italic]
}

fn link_hover_bounds(
    snapshot: &ScreenSnapshot,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cell_width: Pixels,
    line_height: Pixels,
) -> Option<Bounds<Pixels>> {
    let mouse = window.mouse_position();
    if !bounds.contains(&mouse) {
        return None;
    }

    let cell_width = cell_width.max(px(1.0));
    let dynamic_padding_y =
        terminal_content_padding_y(bounds.size.height, line_height, snapshot.cells.len());
    let origin = bounds.origin + point(TEXT_PADDING_X, dynamic_padding_y);
    let raw_row = ((mouse.y - origin.y) / line_height).floor() as isize;
    if raw_row < 0 {
        return None;
    }
    let row_index = raw_row as usize;
    let row = snapshot.cells.get(row_index)?;
    if !row.has_links {
        return None;
    }
    let raw_visual_col = ((mouse.x - origin.x) / cell_width).floor() as f32;
    if raw_visual_col < 0.0 {
        return None;
    }

    for (_, x_cols, cell) in iter_visual_cells(row) {
        let width_cols = f32::from(cell.width_cols);
        if cell.link().is_some() && raw_visual_col >= x_cols && raw_visual_col < x_cols + width_cols
        {
            let cell_origin = point(
                origin.x + x_cols * cell_width,
                origin.y + row_index as f32 * line_height,
            );
            return Some(Bounds::new(
                cell_origin,
                size(cell_width.max(px(2.0)) * width_cols, line_height),
            ));
        }
    }

    None
}

pub(crate) fn line_height_for(font_size: Pixels) -> Pixels {
    (font_size * LINE_HEIGHT_SCALE).max(font_size + px(2.0))
}

pub(crate) fn terminal_content_padding_y(
    surface_height: Pixels,
    line_height: Pixels,
    rows: usize,
) -> Pixels {
    let grid_painted_height = line_height * rows as f32;
    let vertical_slack = (surface_height - grid_painted_height).max(MIN_TEXT_PADDING_Y * 2.0);
    (vertical_slack / 2.0).max(MIN_TEXT_PADDING_Y)
}

#[derive(Clone, Copy)]
pub(crate) struct RenderPalette {
    pub(crate) app_bg: Hsla,
    pub(crate) terminal_bg: Hsla,
    pub(crate) title_bg: Hsla,
    pub(crate) title_fg: Hsla,
    pub(crate) selection_bg: Hsla,
    pub(crate) cursor_bg: Hsla,
    /// 默认前景色，IME 组合文本等"不属于任何 cell"的文字用它（DSP-9）。
    pub(crate) foreground: Hsla,
}

struct TerminalCanvasPrepaint {
    link_hover_hitbox: Option<Hitbox>,
}

const RUN_FLAG_LINK: u8 = 1 << 5;
const RUN_DECORATION_MASK: u8 = RUN_FLAG_LINK | FLAG_UNDERLINE | FLAG_STRIKETHROUGH;

/// 相邻 cell 能否并进同一个 `TextRun` 的样式判据。
#[derive(Clone, Copy, PartialEq)]
struct RunStyleKey {
    flags: u8,
    color: Hsla,
}

impl RunStyleKey {
    #[inline]
    fn from_cell(cell: &CellSnapshot, link_color: Option<Hsla>) -> Self {
        let link = link_color.filter(|_| cell.link().is_some());
        Self {
            flags: cell.style_flags() | if link.is_some() { RUN_FLAG_LINK } else { 0 },
            color: link.unwrap_or(cell.fg),
        }
    }

    fn to_text_run(self, len: usize, fonts: &[Font; 4]) -> gpui::TextRun {
        let font_index = usize::from(self.flags & FLAG_BOLD != 0)
            | (usize::from(self.flags & FLAG_ITALIC != 0) << 1);
        let underline = self.flags & (RUN_FLAG_LINK | FLAG_UNDERLINE) != 0;
        gpui::TextRun {
            len,
            font: fonts[font_index].clone(),
            color: self.color,
            background_color: None,
            underline: underline.then_some(gpui::UnderlineStyle {
                color: Some(self.color),
                thickness: px(1.0),
                wavy: self.flags & FLAG_UNDERCURL != 0,
            }),
            strikethrough: (self.flags & FLAG_STRIKETHROUGH != 0).then_some(
                gpui::StrikethroughStyle {
                    color: Some(self.color),
                    thickness: px(1.0),
                },
            ),
        }
    }
}

struct ActiveRowStyle {
    font_family: String,
    font_fallbacks: Option<FontFallbacks>,
    font_size: Pixels,
    cell_width: Pixels,
    link_color: Option<Hsla>,
    fonts: [Font; 4],
}

struct CachedRow {
    bg_runs: Vec<(f32, f32, Hsla)>,
    shaped_segments: Vec<(f32, ShapedLine)>,
}

/// 跨帧行级渲染缓存（被 `AgentTerminal` 与 `SnapshotTab` 共用）：
/// 按 `RowSnapshot::generation` 缓存合并后的背景色块和已 shape 好的 `ShapedLine`。
#[derive(Default)]
pub(crate) struct RowRenderCache {
    active: Option<ActiveRowStyle>,
    rows: HashMap<u64, CachedRow>,
}

impl RowRenderCache {
    pub(crate) fn prepare_frame(
        &mut self,
        font_family: &str,
        font_fallbacks: Option<&FontFallbacks>,
        font_size: Pixels,
        cell_width: Pixels,
        link_color: Option<Hsla>,
    ) {
        let same = self.active.as_ref().is_some_and(|s| {
            s.font_size == font_size
                && s.cell_width == cell_width
                && s.link_color == link_color
                && s.font_family == font_family
                && s.font_fallbacks.as_ref() == font_fallbacks
        });
        if !same {
            self.active = Some(ActiveRowStyle {
                font_family: font_family.to_string(),
                font_fallbacks: font_fallbacks.cloned(),
                font_size,
                cell_width,
                link_color,
                fonts: build_font_variants(font_family, font_fallbacks),
            });
            self.rows.clear();
        } else if self.rows.len() > MAX_CACHED_ROWS {
            self.rows.clear();
        }
    }

    pub(crate) fn regular_font(&self) -> Option<&Font> {
        self.active.as_ref().map(|s| &s.fonts[0])
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn paint_row(
        &mut self,
        row: &RowSnapshot,
        row_index: usize,
        origin_x: Pixels,
        y: Pixels,
        line_height: Pixels,
        selection: Option<(SelectionPoint, SelectionPoint)>,
        selection_bg: Hsla,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let Some(style) = self.active.as_ref() else {
            return;
        };
        let (cell_width, font_size, link_color) =
            (style.cell_width, style.font_size, style.link_color);
        let cell_quad_width = cell_width.max(px(2.0));

        let cached_entry;
        let cached: &CachedRow = if row.generation == 0 {
            cached_entry =
                build_cached_row(row, &style.fonts, font_size, cell_width, link_color, window);
            &cached_entry
        } else {
            self.rows.entry(row.generation).or_insert_with(|| {
                build_cached_row(row, &style.fonts, font_size, cell_width, link_color, window)
            })
        };

        for &(x_cols, width_cols, bg) in &cached.bg_runs {
            window.paint_quad(fill(
                Bounds::new(
                    point(origin_x + x_cols * cell_width, y),
                    size(cell_quad_width * width_cols, line_height),
                ),
                bg,
            ));
        }

        if let Some((start, end)) = selection
            && let Some((x_start, x_end)) = selection_visual_span(row, row_index, start, end)
        {
            window.paint_quad(fill(
                Bounds::new(
                    point(origin_x + x_start * cell_width, y),
                    size(cell_quad_width * (x_end - x_start), line_height),
                ),
                selection_bg,
            ));
        }

        for (x_cols, shaped) in &cached.shaped_segments {
            let _ = shaped.paint(
                point(origin_x + *x_cols * cell_width, y),
                line_height,
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}

#[derive(Default)]
struct SegmentBuilder {
    start_x: Option<f32>,
    text: String,
    runs: Vec<(RunStyleKey, gpui::TextRun)>,
    trailing_spaces: usize,
    out: Vec<(f32, ShapedLine)>,
}

impl SegmentBuilder {
    fn push_run(&mut self, key: RunStyleKey, len: usize, fonts: &[Font; 4]) {
        if let Some((last_key, last_run)) = self.runs.last_mut()
            && *last_key == key
        {
            last_run.len += len;
        } else {
            self.runs.push((key, key.to_text_run(len, fonts)));
        }
    }

    fn flush(&mut self, font_size: Pixels, cell_width: Pixels, window: &mut Window) {
        self.trailing_spaces = 0;
        let Some(start_x) = self.start_x.take() else {
            return;
        };
        if self.text.is_empty() {
            self.runs.clear();
            return;
        }
        let text = std::mem::take(&mut self.text);
        let runs: Vec<gpui::TextRun> = self.runs.drain(..).map(|(_, run)| run).collect();
        let shaped =
            window
                .text_system()
                .shape_line(text.into(), font_size, &runs, Some(cell_width));
        self.out.push((start_x, shaped));
    }
}

fn build_cached_row(
    row: &RowSnapshot,
    fonts: &[Font; 4],
    font_size: Pixels,
    cell_width: Pixels,
    link_color: Option<Hsla>,
    window: &mut Window,
) -> CachedRow {
    let mut bg_runs: Vec<(f32, f32, Hsla)> = Vec::new();
    let mut seg = SegmentBuilder::default();
    let cell_quad_width = cell_width.max(px(2.0));

    // 同行内连续单列宽 cell 合并为同一个 `shape_line` 调用，行尾空白延迟丢弃。
    for (_, x_cols, cell) in iter_visual_cells(row) {
        let width_cols = f32::from(cell.width_cols.max(1));
        if let Some(bg) = cell.bg() {
            if let Some(last) = bg_runs.last_mut()
                && last.2 == bg
                && (last.0 + last.1 - x_cols).abs() < 0.001
            {
                last.1 += width_cols;
            } else {
                bg_runs.push((x_cols, width_cols, bg));
            }
        }

        if cell.width_cols <= 1 && cell.zerowidth().is_empty() && !cell.expands_layout() {
            if cell.is_blank() {
                if seg.start_x.is_some() {
                    seg.trailing_spaces += 1;
                    if seg.trailing_spaces >= 4 {
                        seg.flush(font_size, cell_width, window);
                    }
                }
            } else {
                if seg.start_x.is_none() {
                    seg.start_x = Some(x_cols);
                } else if seg.trailing_spaces > 0 {
                    let spaces = std::mem::take(&mut seg.trailing_spaces);
                    seg.text.extend(std::iter::repeat_n(' ', spaces));
                    if let Some((last_key, last_run)) = seg.runs.last_mut()
                        && last_key.flags & RUN_DECORATION_MASK == 0
                    {
                        last_run.len += spaces;
                    } else {
                        seg.push_run(
                            RunStyleKey {
                                flags: 0,
                                color: cell.fg,
                            },
                            spaces,
                            fonts,
                        );
                    }
                }
                seg.text.push(cell.ch);
                seg.push_run(
                    RunStyleKey::from_cell(cell, link_color),
                    cell.ch.len_utf8(),
                    fonts,
                );
            }
        } else {
            seg.flush(font_size, cell_width, window);
            if !cell.is_blank() {
                let text = cell.text();
                let run = RunStyleKey::from_cell(cell, link_color).to_text_run(text.len(), fonts);
                let shaped = window.text_system().shape_line(
                    text.into(),
                    font_size,
                    &[run],
                    Some(cell_quad_width * width_cols),
                );
                seg.out.push((x_cols, shaped));
            }
        }
    }

    seg.flush(font_size, cell_width, window);
    CachedRow {
        bg_runs,
        shaped_segments: seg.out,
    }
}

fn selection_visual_span(
    row: &RowSnapshot,
    row_index: usize,
    start: SelectionPoint,
    end: SelectionPoint,
) -> Option<(f32, f32)> {
    let (col_start, col_end) = selection_row_col_range(start, end, row_index, row.len())?;
    let (x_start, x_end) = if !row.has_expands_layout {
        let s = col_start + usize::from(col_start > 0 && row[col_start - 1].spans_next_col());
        if s > col_end {
            return None;
        }
        let end_x = if col_end > 0 && row[col_end - 1].spans_next_col() {
            (col_end + 1) as f32
        } else {
            col_end as f32 + f32::from(row[col_end].width_cols.max(1))
        };
        (s as f32, end_x)
    } else {
        let mut span: Option<(f32, f32)> = None;
        for (col, x_cols, cell) in iter_visual_cells(row) {
            if col < col_start {
                continue;
            }
            if col > col_end {
                break;
            }
            let right = x_cols + f32::from(cell.width_cols.max(1));
            span = Some((span.map_or(x_cols, |(l, _)| l), right));
        }
        span?
    };
    (x_end > x_start).then_some((x_start, x_end))
}

pub(crate) fn palette_for(theme: Theme) -> RenderPalette {
    match theme {
        Theme::Default => RenderPalette {
            app_bg: rgb(0x0f1115).into(),
            terminal_bg: rgb(0x000000).into(),
            title_bg: rgb(0x171a21).into(),
            title_fg: rgb(0xa9b1c6).into(),
            selection_bg: rgba(0x4b93ffaa).into(),
            cursor_bg: rgba(0xffea00a6).into(),
            foreground: rgb(0xd7dae0).into(),
        },
        Theme::EyeCare => RenderPalette {
            app_bg: rgb(0x151b17).into(),
            terminal_bg: rgb(0x1b241e).into(),
            title_bg: rgb(0x222d26).into(),
            title_fg: rgb(0xc0cbbd).into(),
            selection_bg: rgba(0x7ca67899).into(),
            cursor_bg: rgba(0xffea00a6).into(),
            foreground: rgb(0xccd6c8).into(),
        },
    }
}

fn paint_sixel_images(
    images: &TerminalImages,
    snapshot: &ScreenSnapshot,
    bounds: Bounds<Pixels>,
    origin: gpui::Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    window: &mut Window,
) {
    if images.is_empty() {
        return;
    }
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for image in images.iter() {
            // DSP-2：图片只画在它所属的屏上——主屏图片不浮在 vim/less 之上，alt screen 退出不残留。
            if image.alt_screen != snapshot.alt_screen
                || image.row >= snapshot.cells.len() as isize
                || image.row + image.rows as isize <= 0
            {
                continue;
            }
            let extra = snapshot
                .cells
                .get(image.row.max(0) as usize)
                .map(|row| visual_extra_cols_before_row(row, image.col))
                .unwrap_or(0.0);
            let image_bounds = Bounds::new(
                point(
                    origin.x + (image.col as f32 + extra) * cell_width,
                    origin.y + image.row as f32 * line_height,
                ),
                size(
                    cell_width * image.cols.max(1) as f32,
                    line_height * image.rows.max(1) as f32,
                ),
            );
            let _ = window.paint_image(
                image_bounds,
                Corners::default(),
                image.image.clone(),
                0,
                false,
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn paint_ime_marked_text(
    text_to_mark: &str,
    snapshot: &ScreenSnapshot,
    origin: gpui::Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    font_size: Pixels,
    ime_font: Font,
    palette: RenderPalette,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let extra = snapshot
        .cells
        .get(snapshot.cursor_row)
        .map(|row| visual_extra_cols_before_row(row, snapshot.cursor_col))
        .unwrap_or(0.0);
    let marked_origin = point(
        origin.x + (snapshot.cursor_col as f32 + extra) * cell_width,
        origin.y + snapshot.cursor_row as f32 * line_height,
    );
    let ime_run = gpui::TextRun {
        len: text_to_mark.len(),
        font: ime_font,
        // IME 组合文本走默认前景色，随主题（DSP-9）。
        color: palette.foreground,
        background_color: None,
        underline: Some(gpui::UnderlineStyle {
            color: Some(palette.foreground),
            thickness: px(1.0),
            wavy: false,
        }),
        strikethrough: None,
    };
    let shaped = window.text_system().shape_line(
        text_to_mark.to_string().into(),
        font_size,
        &[ime_run],
        None,
    );
    window.paint_quad(fill(
        Bounds::new(marked_origin, size(shaped.width, line_height)),
        palette.terminal_bg,
    ));
    let _ = shaped.paint(
        marked_origin,
        line_height,
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[derive(Clone, Copy)]
struct CursorPaint {
    shape: CursorShape,
    row: usize,
    col: f32,
    sliding: bool,
    trail_enabled: bool,
    anim_from_col: f32,
    color: Hsla,
}

fn paint_cursor(
    snapshot: &ScreenSnapshot,
    origin: gpui::Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    cursor: CursorPaint,
    window: &mut Window,
) {
    let col_floor = cursor.col.max(0.0).floor() as usize;
    let row = snapshot.cells.get(cursor.row);
    let extra = row
        .map(|r| visual_extra_cols_before_row(r, col_floor))
        .unwrap_or(0.0);
    let pos = point(
        origin.x + (cursor.col + extra) * cell_width,
        origin.y + cursor.row as f32 * line_height,
    );
    let single_w = cell_width.max(px(2.0));
    // Block/Underline/HollowBlock 覆盖所在 cell 全部列宽（DSP-8）；Beam 按单格算。
    let cell_w = single_w
        * row
            .and_then(|r| r.get(col_floor))
            .map_or(1.0, |c| f32::from(c.width_cols.max(1)));
    let mut quad = |p, dims, color| window.paint_quad(fill(Bounds::new(p, dims), color));

    match cursor.shape {
        CursorShape::Beam => {
            let beam_w = (single_w * 0.14).max(px(2.0));
            let delta = cursor.col - cursor.anim_from_col;
            if cursor.trail_enabled && cursor.sliding && delta.abs() > f32::EPSILON {
                let primary_w = single_w
                    * (delta.abs() * 0.7)
                        .clamp(CURSOR_TRAIL_MIN_LEN_CELLS, CURSOR_TRAIL_MAX_LEN_CELLS);
                let secondary_w = (primary_w * CURSOR_TRAIL_SECONDARY_LEN_SCALE)
                    .min(single_w * (CURSOR_TRAIL_MAX_LEN_CELLS * 1.8));
                for (w, alpha) in [
                    (primary_w, CURSOR_TRAIL_PRIMARY_ALPHA_SCALE),
                    (secondary_w, CURSOR_TRAIL_SECONDARY_ALPHA_SCALE),
                ] {
                    let x = if delta > 0.0 {
                        pos.x - w
                    } else {
                        pos.x + beam_w
                    };
                    let mut c = cursor.color;
                    c.a = (c.a * alpha).clamp(0.0, 1.0);
                    quad(point(x, pos.y), size(w, line_height), c);
                }
            }
            quad(pos, size(beam_w, line_height), cursor.color);
        }
        CursorShape::Underline => {
            let h = (line_height * 0.12).max(px(2.0));
            quad(
                point(pos.x, pos.y + line_height - h),
                size(cell_w, h),
                cursor.color,
            );
        }
        CursorShape::HollowBlock => {
            let (bx, by) = (
                (cell_w * 0.08).max(px(1.0)),
                (line_height * 0.08).max(px(1.0)),
            );
            for (p, d) in [
                (pos, size(cell_w, by)),
                (point(pos.x, pos.y + line_height - by), size(cell_w, by)),
                (pos, size(bx, line_height)),
                (point(pos.x + cell_w - bx, pos.y), size(bx, line_height)),
            ] {
                quad(p, d, cursor.color);
            }
        }
        CursorShape::Hidden => {}
        CursorShape::Block => quad(pos, size(cell_w, line_height), cursor.color),
    }
}

impl Render for AgentTerminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 渲染保持只读（除按需刷新延迟快照）：AX 同步与输入法状态刷新在周期任务里。
        self.ensure_snapshot_fresh();
        let next_window_title = self.window_title();
        if self.last_window_title != next_window_title {
            window.set_window_title(&next_window_title);
            self.last_window_title = next_window_title;
        }
        let snapshot = Arc::clone(&self.snapshot);
        let images = self.images.clone();
        let ime_marked_text = self.ime_marked_text.clone();
        let (cursor_row, cursor_col, cursor_sliding) = self
            .cursor_slide
            .visual_state(snapshot.cursor_row, snapshot.cursor_col);
        if cursor_sliding {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let focused = self.focus_handle.is_focused(window);
        let focus_handle = self.focus_handle.clone();
        let entity = cx.entity();
        let font_family = self.font_family.clone();
        let font_fallbacks = self.font_fallbacks.clone();
        let font_size = self.font_size;
        let line_height = self.line_height();
        let cell_width = self.cell_width.max(px(1.0));
        let selection = self.selection.bounds();
        let palette = palette_for(self.theme);
        // 灰化判据是"终端失焦"而不只是"窗口失活"（DSP-15）：同窗口内焦点转移也应灰化光标。
        let cursor = CursorPaint {
            shape: self.cursor_shape,
            row: cursor_row,
            col: cursor_col,
            sliding: cursor_sliding,
            trail_enabled: self.cursor_trail_enabled,
            anim_from_col: self.cursor_slide.anim_from_col(),
            color: cursor_color_for_focus(
                palette.cursor_bg,
                self.convenience_state.input_mode(),
                window.is_window_active() && focused,
            ),
        };
        let canvas_font_family = font_family.clone();
        let canvas_bounds_shared = Arc::clone(&self.canvas_bounds);
        let row_render_cache = Arc::clone(&self.row_render_cache);
        let canvas_snapshot = Arc::clone(&snapshot);

        let mut terminal_surface = div()
            .relative()
            .size_full()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_drag_move::<ExternalPaths>(cx.listener(Self::on_external_paths_drag_move))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .on_drop::<ExternalPaths>(cx.listener(Self::on_external_paths_drop))
            .child(
                canvas(
                    move |bounds, window, _| TerminalCanvasPrepaint {
                        link_hover_hitbox: link_hover_bounds(
                            &canvas_snapshot,
                            bounds,
                            window,
                            cell_width,
                            line_height,
                        )
                        .map(|b| window.insert_hitbox(b, HitboxBehavior::Normal)),
                    },
                    move |bounds, prepaint, window, cx| {
                        *canvas_bounds_shared.lock() = Some(bounds);
                        window.handle_input(
                            &focus_handle,
                            AgentTerminalInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                        window.paint_quad(fill(bounds, palette.terminal_bg));

                        if let Some(hitbox) = prepaint.link_hover_hitbox.as_ref()
                            && hitbox.is_hovered(window)
                        {
                            window.set_cursor_style(gpui::CursorStyle::PointingHand, hitbox);
                        }

                        let origin = bounds.origin
                            + point(
                                TEXT_PADDING_X,
                                terminal_content_padding_y(
                                    bounds.size.height,
                                    line_height,
                                    snapshot.cells.len(),
                                ),
                            );

                        let mut cache = row_render_cache.lock();
                        cache.prepare_frame(
                            &canvas_font_family,
                            font_fallbacks.as_ref(),
                            font_size,
                            cell_width,
                            Some(rgb(0x6aa8ff).into()),
                        );
                        for (row_index, row) in snapshot.cells.iter().enumerate() {
                            cache.paint_row(
                                row,
                                row_index,
                                origin.x,
                                origin.y + row_index as f32 * line_height,
                                line_height,
                                selection,
                                palette.selection_bg,
                                window,
                                cx,
                            );
                        }
                        let regular_font = cache.regular_font().cloned();
                        drop(cache);

                        paint_sixel_images(
                            &images,
                            &snapshot,
                            bounds,
                            origin,
                            cell_width,
                            line_height,
                            window,
                        );

                        if focused
                            && let Some(text_to_mark) = ime_marked_text.as_deref()
                            && !text_to_mark.is_empty()
                        {
                            let ime_font = regular_font.unwrap_or_else(|| {
                                build_terminal_font(&canvas_font_family, font_fallbacks.as_ref())
                            });
                            paint_ime_marked_text(
                                text_to_mark,
                                &snapshot,
                                origin,
                                cell_width,
                                line_height,
                                font_size,
                                ime_font,
                                palette,
                                window,
                                cx,
                            );
                        }

                        if snapshot.cursor_visible && ime_marked_text.is_none() {
                            paint_cursor(
                                &snapshot,
                                origin,
                                cell_width,
                                line_height,
                                cursor,
                                window,
                            );
                        }
                    },
                )
                .size_full(),
            );

        if let Some(active) = &self.active_image_paste {
            let status_text = format!("{} · Esc / Ctrl+C to cancel", active.status_text);
            terminal_surface = terminal_surface.child(
                div()
                    .absolute()
                    .right_3()
                    .bottom_3()
                    .px_3()
                    .py_2()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(0x41a1f0))
                    .bg(rgba(0x141821ee))
                    .text_color(rgb(0xe8eef8))
                    .font_family(font_family.clone())
                    .text_size(px(12.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().text_color(rgb(0x6aa8ff)).child("↑"))
                    .child(status_text)
                    .child(
                        div()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x2d3442))
                            .text_color(rgb(0xffffff))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.cancel_active_image_paste(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child("Cancel"),
                    ),
            );
        } else if let Some(notice) = &self.image_paste_notice {
            let border_color = if notice.is_error {
                rgb(0xe05a5a)
            } else {
                rgb(0x3ba776)
            };
            let icon = if notice.is_error { "!" } else { "✓" };
            let message = notice.message.clone();
            terminal_surface = terminal_surface.child(
                div()
                    .absolute()
                    .right_3()
                    .bottom_3()
                    .px_3()
                    .py_2()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(rgba(0x141821ee))
                    .text_color(rgb(0xe8eef8))
                    .font_family(font_family.clone())
                    .text_size(px(12.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().text_color(border_color).child(icon))
                    .child(message)
                    .child(
                        div()
                            .px_1()
                            .rounded(px(4.0))
                            .text_color(rgb(0xa9b1c6))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.dismiss_image_paste_notice(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child("×"),
                    ),
            );
        }

        let root = div()
            .id("agent-terminal")
            .size_full()
            .bg(palette.app_bg)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up));

        let root = if self.show_status_bar {
            let status = self.debug.status_summary();
            let status_line = if let Some(note) = self.debug.note() {
                format!(
                    "agent terminal | {} | {} | note: {}",
                    self.shell, status, note
                )
            } else {
                format!("agent terminal | {} | {}", self.shell, status)
            };
            root.child(
                div()
                    .w_full()
                    .h(STATUS_BAR_HEIGHT)
                    .px_3()
                    .flex()
                    .items_center()
                    .bg(palette.title_bg)
                    .text_color(palette.title_fg)
                    .font_family(font_family)
                    .child(status_line),
            )
        } else {
            root
        };

        root.child(terminal_surface)
    }
}

#[cfg(test)]
mod tests {
    fn count_occurrences(haystack: &str, needle: &str) -> usize {
        haystack.match_indices(needle).count()
    }

    #[test]
    fn render_keeps_keydown_binding_on_root() {
        let source = include_str!("render.rs");
        let keydown_binding = [".on_key_down(", "cx.listener(Self::on_key_down)", ")"].concat();
        assert!(
            source.contains(&keydown_binding),
            "render root must bind keydown so Backspace/Ctrl combos reach terminal"
        );
    }

    #[test]
    fn render_binds_keydown_exactly_once() {
        let source = include_str!("render.rs");
        let keydown_binding = [".on_key_down(", "cx.listener(Self::on_key_down)", ")"].concat();
        assert_eq!(
            count_occurrences(source, &keydown_binding),
            1,
            "keydown listener should be bound once to avoid duplicate key handling"
        );
    }

    #[test]
    fn render_keeps_keyup_binding_on_root() {
        let source = include_str!("render.rs");
        let keyup_binding = [".on_key_up(", "cx.listener(Self::on_key_up)", ")"].concat();
        assert!(
            source.contains(&keyup_binding),
            "render root must bind keyup so kitty REPORT_EVENT_TYPES can emit release events"
        );
    }

    #[test]
    fn render_binds_keyup_exactly_once() {
        let source = include_str!("render.rs");
        let keyup_binding = [".on_key_up(", "cx.listener(Self::on_key_up)", ")"].concat();
        assert_eq!(
            count_occurrences(source, &keyup_binding),
            1,
            "keyup listener should be bound once to avoid duplicate release events"
        );
    }
}
