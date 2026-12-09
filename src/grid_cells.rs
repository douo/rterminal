//! 网格 cell 语义的唯一实现点。
//!
//! 这里收纳的都是"曾经被复制过 2–4 份"的东西：cell 快照类型、网格 cell → 快照的
//! 转换（INVERSE/HIDDEN/宽字符/zerowidth/link 全套语义）、列宽推进、选区归一化与
//! 文本提取、宽字符的视觉列偏移。宽字符类 bug（COR-4 / COR-5 / DSP-4 一族）之所以
//! 能各自独立写错，就是因为这些语义散落多处——**任何新的列宽/选区逻辑必须写在这里，
//! 不要在渲染或输入模块里再抄一份。**

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;

use alacritty_terminal::term::cell::{Cell, Flags};
#[cfg(test)]
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor};

use crate::color::ColorLut;

pub(crate) const FLAG_BOLD: u8 = 1 << 0;
pub(crate) const FLAG_ITALIC: u8 = 1 << 1;
pub(crate) const FLAG_UNDERLINE: u8 = 1 << 2;
pub(crate) const FLAG_UNDERCURL: u8 = 1 << 3;
pub(crate) const FLAG_STRIKETHROUGH: u8 = 1 << 4;
const FLAG_SPANS_NEXT_COL: u8 = 1 << 5;
const FLAG_EXPANDS_LAYOUT: u8 = 1 << 6;
const FLAG_HAS_BG: u8 = 1 << 7;
const STYLE_FLAGS_MASK: u8 =
    FLAG_BOLD | FLAG_ITALIC | FLAG_UNDERLINE | FLAG_UNDERCURL | FLAG_STRIKETHROUGH;

#[derive(Clone, Default)]
struct CellExtra {
    zerowidth: Box<[char]>,
    link: Option<Arc<str>>,
}

#[derive(Clone)]
pub(crate) struct CellSnapshot {
    pub(crate) ch: char,
    pub(crate) fg: gpui::Hsla,
    bg: gpui::Hsla,
    extra: Option<Arc<CellExtra>>,
    pub(crate) width_cols: u8,
    flags: u8,
}

impl Default for CellSnapshot {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: gpui::Hsla::default(),
            bg: gpui::Hsla::default(),
            extra: None,
            width_cols: 1,
            flags: 0,
        }
    }
}

macro_rules! cell_flag_getters {
    ($($(#[$meta:meta])* $name:ident => $flag:expr),+ $(,)?) => {
        $(
            $(#[$meta])*
            #[inline]
            pub(crate) fn $name(&self) -> bool {
                self.flags & $flag != 0
            }
        )+
    };
}

impl CellSnapshot {
    cell_flag_getters!(
        #[cfg(test)] bold => FLAG_BOLD,
        #[cfg(test)] italic => FLAG_ITALIC,
        #[cfg(test)] underline => FLAG_UNDERLINE,
        #[cfg(test)] undercurl => FLAG_UNDERCURL,
        #[cfg(test)] strikethrough => FLAG_STRIKETHROUGH,
        spans_next_col => FLAG_SPANS_NEXT_COL,
        expands_layout => FLAG_EXPANDS_LAYOUT,
    );

    #[inline]
    pub(crate) fn style_flags(&self) -> u8 {
        self.flags & STYLE_FLAGS_MASK
    }

    #[inline]
    pub(crate) fn bg(&self) -> Option<gpui::Hsla> {
        (self.flags & FLAG_HAS_BG != 0).then_some(self.bg)
    }

    #[inline]
    pub(crate) fn zerowidth(&self) -> &[char] {
        self.extra
            .as_deref()
            .map(|extra| extra.zerowidth.as_ref())
            .unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn link(&self) -> Option<&str> {
        self.extra
            .as_deref()
            .and_then(|extra| extra.link.as_deref())
    }

    pub(crate) fn set_link_if_none(&mut self, uri: &Arc<str>) -> bool {
        if self.link().is_some() {
            return false;
        }
        let extra = Arc::make_mut(
            self.extra
                .get_or_insert_with(|| Arc::new(CellExtra::default())),
        );
        extra.link = Some(Arc::clone(uri));
        true
    }

    #[cfg(test)]
    pub(crate) fn with_char(ch: char) -> Self {
        Self {
            ch,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_zerowidth(mut self, zerowidth: Vec<char>) -> Self {
        if !zerowidth.is_empty() {
            let extra = Arc::make_mut(
                self.extra
                    .get_or_insert_with(|| Arc::new(CellExtra::default())),
            );
            extra.zerowidth = zerowidth.into_boxed_slice();
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn with_wide(mut self) -> Self {
        self.width_cols = 2;
        self.flags |= FLAG_SPANS_NEXT_COL;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_forced_double(mut self) -> Self {
        self.width_cols = 2;
        self.flags |= FLAG_EXPANDS_LAYOUT;
        self
    }

    #[inline]
    pub(crate) fn push_text_to(&self, text: &mut String) {
        text.push(self.ch);
        if let Some(extra) = self.extra.as_deref() {
            text.extend(extra.zerowidth.iter().copied());
        }
    }

    pub(crate) fn text(&self) -> String {
        let zw = self.zerowidth();
        let mut text = String::with_capacity(
            self.ch.len_utf8() + zw.iter().map(|ch| ch.len_utf8()).sum::<usize>(),
        );
        self.push_text_to(&mut text);
        text
    }

    #[inline]
    pub(crate) fn is_blank(&self) -> bool {
        self.ch == ' ' && self.zerowidth().is_empty()
    }
}

/// 一行快照：附带单调递增的 `generation`（供渲染缓存跨帧跳过未变行），
/// 以及预计算的 `has_links` / `has_expands_layout` 标记（让 hover 与列映射走 O(1) 快路径）。
#[derive(Clone, Default)]
pub(crate) struct RowSnapshot {
    pub(crate) generation: u64,
    pub(crate) cells: Box<[CellSnapshot]>,
    pub(crate) has_links: bool,
    pub(crate) has_expands_layout: bool,
}

impl RowSnapshot {
    pub(crate) fn from_parts(
        generation: u64,
        cells: Vec<CellSnapshot>,
        has_links: bool,
        has_expands_layout: bool,
    ) -> Self {
        Self {
            generation,
            cells: cells.into_boxed_slice(),
            has_links,
            has_expands_layout,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_cells(generation: u64, cells: Vec<CellSnapshot>) -> Self {
        let has_links = cells.iter().any(|c| c.link().is_some());
        let has_expands_layout = cells.iter().any(CellSnapshot::expands_layout);
        Self::from_parts(generation, cells, has_links, has_expands_layout)
    }
}

impl Deref for RowSnapshot {
    type Target = [CellSnapshot];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.cells
    }
}

#[derive(Clone, Default)]
pub(crate) struct ScreenSnapshot {
    pub(crate) cells: Vec<Arc<RowSnapshot>>,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_col: usize,
    pub(crate) cursor_visible: bool,
    pub(crate) alt_screen: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SelectionPoint {
    pub(crate) row: usize,
    pub(crate) col: usize,
}

/// 一行的空白填充 cell：只有前景色需要跟随主题，其余取默认。
#[inline]
pub(crate) fn blank_cell(default_fg: gpui::Hsla) -> CellSnapshot {
    CellSnapshot {
        fg: default_fg,
        ..Default::default()
    }
}

/// 网格 cell → 快照 cell 的热路径转换点（使用预计算的 [`ColorLut`]）。
/// WIDE_CHAR_SPACER 返回 None：占位列由前一格 `width_cols` 覆盖，调用方保留空白填充。
#[inline]
pub(crate) fn snapshot_cell_with_lut(
    cell: &Cell,
    lut: &ColorLut,
    forced_double_width_chars: &HashSet<char>,
) -> Option<CellSnapshot> {
    let cf = cell.flags;
    if cf.contains(Flags::WIDE_CHAR_SPACER) {
        return None;
    }

    // 90%+ 的屏幕格子是默认空白格：跳过颜色解析、HashSet 查询与 extra 检查。
    if cell.c == ' '
        && cf.is_empty()
        && cell.fg == AnsiColor::Named(NamedColor::Foreground)
        && cell.bg == AnsiColor::Named(NamedColor::Background)
        && cell.extra.is_none()
        && (forced_double_width_chars.is_empty() || !forced_double_width_chars.contains(&' '))
    {
        return Some(blank_cell(lut.default_fg()));
    }

    // INVERSE 交换的是解析后的颜色（DSP-7）：BOLD/DIM 变体先施加到前景再交换到背景。
    let resolved_fg = lut.resolve(cell.fg, cf, true);
    let (fg, bg) = if cf.contains(Flags::INVERSE) {
        (
            lut.resolve(cell.bg, Flags::empty(), false),
            Some(resolved_fg),
        )
    } else {
        (resolved_fg, lut.resolve_bg(cell.bg))
    };

    let hidden = cf.contains(Flags::HIDDEN);
    let ch = if hidden { ' ' } else { cell.c };
    let zw = if hidden {
        &[]
    } else {
        cell.zerowidth().unwrap_or(&[])
    };
    let hyperlink = cell.hyperlink();
    let extra = if zw.is_empty() && hyperlink.is_none() {
        None
    } else {
        Some(Arc::new(CellExtra {
            zerowidth: zw.into(),
            link: hyperlink.as_ref().map(|link| Arc::<str>::from(link.uri())),
        }))
    };

    let spans = cf.contains(Flags::WIDE_CHAR);
    let expands =
        !spans && !forced_double_width_chars.is_empty() && forced_double_width_chars.contains(&ch);
    let mut flags = (u8::from(cf.contains(Flags::BOLD)) * FLAG_BOLD)
        | (u8::from(cf.contains(Flags::ITALIC)) * FLAG_ITALIC)
        | (u8::from(cf.intersects(Flags::ALL_UNDERLINES)) * FLAG_UNDERLINE)
        | (u8::from(cf.contains(Flags::UNDERCURL)) * FLAG_UNDERCURL)
        | (u8::from(cf.contains(Flags::STRIKEOUT)) * FLAG_STRIKETHROUGH)
        | (u8::from(spans) * FLAG_SPANS_NEXT_COL)
        | (u8::from(expands) * FLAG_EXPANDS_LAYOUT);
    let bg_color = match bg {
        Some(color) => {
            flags |= FLAG_HAS_BG;
            color
        }
        None => gpui::Hsla::default(),
    };

    Some(CellSnapshot {
        ch,
        fg,
        bg: bg_color,
        extra,
        width_cols: if spans || expands { 2 } else { 1 },
        flags,
    })
}

#[cfg(test)]
pub(crate) fn snapshot_cell(
    cell: &Cell,
    colors: &Colors,
    forced_double_width_chars: &HashSet<char>,
) -> Option<CellSnapshot> {
    let mut lut = ColorLut::default();
    lut.sync(colors);
    snapshot_cell_with_lut(cell, &lut, forced_double_width_chars)
}

/// 这个 cell 在网格里占几个逻辑列（宽字符为 2，其余为 1）。
///
/// 注意 `expands_layout`（强制双宽渲染）**不占**额外逻辑列——它只在视觉上加宽，
/// 网格坐标不变；视觉偏移由 [`visual_extra_cols_before`] 单独计算。
#[inline]
pub(crate) fn cell_advance_cols(cell: &CellSnapshot) -> usize {
    if cell.spans_next_col() {
        usize::from(cell.width_cols.max(1))
    } else {
        1
    }
}

/// 遍历一行中所有非占位 cell，同时推进视觉列坐标 `x_cols`。
pub(crate) struct VisualCellsIter<'a> {
    row: &'a [CellSnapshot],
    col: usize,
    extra_visual_cols: f32,
}

impl<'a> Iterator for VisualCellsIter<'a> {
    type Item = (usize, f32, &'a CellSnapshot);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let cell = self.row.get(self.col)?;
        let col = self.col;
        let x_cols = col as f32 + self.extra_visual_cols;
        self.col = col.saturating_add(cell_advance_cols(cell));
        if cell.expands_layout() && cell.width_cols > 1 {
            self.extra_visual_cols += f32::from(cell.width_cols - 1);
        }
        Some((col, x_cols, cell))
    }
}

#[inline]
pub(crate) fn iter_visual_cells(row: &[CellSnapshot]) -> VisualCellsIter<'_> {
    VisualCellsIter {
        row,
        col: 0,
        extra_visual_cols: 0.0,
    }
}

/// 提取整行文本，跳过宽字符的占位列。
pub(crate) fn row_text_without_wide_spacers(cells: &[CellSnapshot]) -> String {
    let mut text = String::with_capacity(cells.len());
    push_row_text_without_wide_spacers(cells, &mut text);
    text
}

pub(crate) fn push_row_text_without_wide_spacers(cells: &[CellSnapshot], text: &mut String) {
    let mut col = 0usize;
    while col < cells.len() {
        let cell = &cells[col];
        cell.push_text_to(text);
        col = col.saturating_add(cell_advance_cols(cell));
    }
}

/// 逻辑列 `logical_col` 之前累计的视觉额外列数（由 `expands_layout` 的强制双宽产生）。
/// 渲染与鼠标坐标换算必须用同一份实现，否则 hover 与点击会指向不同的 cell。
pub(crate) fn visual_extra_cols_before_row(row: &RowSnapshot, logical_col: usize) -> f32 {
    if !row.has_expands_layout {
        return 0.0;
    }
    visual_extra_cols_before(&row.cells, logical_col)
}

pub(crate) fn visual_extra_cols_before(row: &[CellSnapshot], logical_col: usize) -> f32 {
    let mut extra_cols = 0f32;
    for (col_index, _, cell) in iter_visual_cells(row) {
        if col_index >= logical_col {
            break;
        }
        if cell.expands_layout() && cell.width_cols > 1 {
            extra_cols += f32::from(cell.width_cols - 1);
        }
    }
    extra_cols
}

/// 视觉列 → 逻辑列（[`visual_extra_cols_before`] 的逆映射）。
///
/// 渲染把 cell 画在 `col_index + extra_visual_cols` 的视觉位置；鼠标命中必须走
/// 同一套换算，否则 `--double-width-chars` 下 hover 高亮（走渲染语义，正确）与
/// 点击命中（此前是纯线性除法）会指向不同的 cell（DSP-4）。
pub(crate) fn logical_col_for_visual_col_row(row: &RowSnapshot, visual_col: f32) -> usize {
    if !row.has_expands_layout {
        if row.cells.is_empty() {
            return 0;
        }
        let col = (visual_col.max(0.0).floor() as usize).min(row.cells.len() - 1);
        return normalize_selection_col(&row.cells, col);
    }
    logical_col_for_visual_col(&row.cells, visual_col)
}

pub(crate) fn logical_col_for_visual_col(row: &[CellSnapshot], visual_col: f32) -> usize {
    let visual_col = visual_col.max(0.0);
    let mut last_content_col = 0usize;

    for (col_index, x_cols, cell) in iter_visual_cells(row) {
        let visual_width = f32::from(cell.width_cols.max(1));
        if visual_col < x_cols + visual_width {
            return col_index;
        }
        last_content_col = col_index;
    }

    last_content_col
}

pub(crate) fn normalize_selection_bounds(
    start: SelectionPoint,
    end: SelectionPoint,
) -> (SelectionPoint, SelectionPoint) {
    if (start.row, start.col) <= (end.row, end.col) {
        (start, end)
    } else {
        (end, start)
    }
}

/// 把选区端点吸附到宽字符的起始列：落在占位列上的坐标回退到前一格。
pub(crate) fn normalize_selection_col(cells: &[CellSnapshot], col: usize) -> usize {
    if cells.is_empty() {
        return 0;
    }

    let mut normalized = col.min(cells.len().saturating_sub(1));
    while normalized > 0 {
        let prev = normalized - 1;
        let prev_span = cell_advance_cols(&cells[prev]);
        if prev_span > 1 && prev.saturating_add(prev_span) > normalized {
            normalized = prev;
            continue;
        }
        break;
    }

    normalized
}

#[cfg(test)]
pub(crate) fn selection_contains_cell(
    start: SelectionPoint,
    end: SelectionPoint,
    row: usize,
    col: usize,
) -> bool {
    ((start.row, start.col)..=(end.row, end.col)).contains(&(row, col))
}

/// 返回某一行内与选区相交的闭区间 `[start_col, end_col]`（若不相交则返回 `None`）。
#[inline]
pub(crate) fn selection_row_col_range(
    start: SelectionPoint,
    end: SelectionPoint,
    row: usize,
    row_len: usize,
) -> Option<(usize, usize)> {
    if row < start.row || row > end.row || row_len == 0 {
        return None;
    }
    let last_col = row_len - 1;
    let col_start = if row == start.row { start.col } else { 0 };
    let col_end = if row == end.row {
        end.col.min(last_col)
    } else {
        last_col
    };
    (col_start <= col_end).then_some((col_start, col_end))
}

pub(crate) trait CellRow {
    fn as_cells(&self) -> &[CellSnapshot];
}

impl CellRow for Vec<CellSnapshot> {
    fn as_cells(&self) -> &[CellSnapshot] {
        self
    }
}

impl CellRow for Arc<RowSnapshot> {
    fn as_cells(&self) -> &[CellSnapshot] {
        &self.cells
    }
}

/// 提取选区文本：跳过宽字符占位列、行尾去空白、行间以 `\n` 连接。
pub(crate) fn extract_selection_text<R: CellRow>(
    lines: &[R],
    start: SelectionPoint,
    end: SelectionPoint,
) -> String {
    let mut out = Vec::new();
    for row in start.row..=end.row {
        let Some(row_ref) = lines.get(row) else {
            break;
        };
        let cells = row_ref.as_cells();
        let Some((col_start, col_end)) = selection_row_col_range(start, end, row, cells.len())
        else {
            out.push(String::new());
            continue;
        };
        let line_start = normalize_selection_col(cells, col_start);
        let line_end = normalize_selection_col(cells, col_end).min(cells.len() - 1);
        if line_start > line_end {
            out.push(String::new());
            continue;
        }
        let mut text = row_text_without_wide_spacers(&cells[line_start..=line_end]);
        text.truncate(text.trim_end().len());
        out.push(text);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn narrow(ch: char) -> CellSnapshot {
        CellSnapshot {
            ch,
            ..Default::default()
        }
    }

    fn wide(ch: char) -> CellSnapshot {
        narrow(ch).with_wide()
    }

    fn spacer() -> CellSnapshot {
        CellSnapshot::default()
    }

    fn forced_double(ch: char) -> CellSnapshot {
        narrow(ch).with_forced_double()
    }

    #[test]
    fn cell_style_flags_preserve_terminal_text_styles() {
        let raw = Cell {
            c: 'a',
            flags: Flags::BOLD
                | Flags::ITALIC
                | Flags::UNDERLINE
                | Flags::UNDERCURL
                | Flags::STRIKEOUT,
            ..Cell::default()
        };
        let cell = snapshot_cell(&raw, &Colors::default(), &HashSet::new()).expect("content cell");
        assert!(
            cell.bold()
                && cell.italic()
                && cell.underline()
                && cell.undercurl()
                && cell.strikethrough()
        );
    }

    #[test]
    fn advance_cols_wide_char_covers_two_columns() {
        assert_eq!(cell_advance_cols(&narrow('a')), 1);
        assert_eq!(cell_advance_cols(&wide('中')), 2);
    }

    #[test]
    fn advance_cols_forced_double_width_stays_one_logical_column() {
        // expands_layout 只加宽视觉，不吃掉下一逻辑列。
        assert_eq!(cell_advance_cols(&forced_double('…')), 1);
    }

    #[test]
    fn row_text_skips_wide_spacers() {
        let row = vec![wide('中'), spacer(), narrow('a'), wide('文'), spacer()];
        assert_eq!(row_text_without_wide_spacers(&row), "中a文");
    }

    #[test]
    fn row_text_keeps_zerowidth_attached_to_base_char() {
        let cell = narrow('e').with_zerowidth(vec!['\u{301}']);
        let row = vec![cell, narrow('x')];
        assert_eq!(row_text_without_wide_spacers(&row), "e\u{301}x");
    }

    #[test]
    fn visual_extra_cols_counts_only_forced_double_width() {
        // 真宽字符（占两逻辑列）不产生额外视觉列；强制双宽产生 1 列。
        let row = vec![
            wide('中'),
            spacer(),
            forced_double('…'),
            narrow('a'),
            forced_double('—'),
        ];
        assert_eq!(visual_extra_cols_before(&row, 0), 0.0);
        assert_eq!(visual_extra_cols_before(&row, 2), 0.0);
        assert_eq!(visual_extra_cols_before(&row, 3), 1.0);
        assert_eq!(visual_extra_cols_before(&row, 5), 2.0);
    }

    #[test]
    fn logical_col_inverts_visual_offsets() {
        // 布局：中(宽,0-1) spacer …(强制双宽,视觉2-3) a(视觉4) b(视觉5)
        let row = vec![
            wide('中'),
            spacer(),
            forced_double('…'),
            narrow('a'),
            narrow('b'),
        ];
        assert_eq!(logical_col_for_visual_col(&row, 0.0), 0);
        assert_eq!(logical_col_for_visual_col(&row, 1.9), 0);
        assert_eq!(logical_col_for_visual_col(&row, 2.0), 2);
        assert_eq!(logical_col_for_visual_col(&row, 3.9), 2);
        // 强制双宽把后续 cell 视觉右移 1 列：视觉 4 是逻辑 3。
        assert_eq!(logical_col_for_visual_col(&row, 4.0), 3);
        assert_eq!(logical_col_for_visual_col(&row, 5.0), 4);
        // 超出行尾落到最后一个内容列。
        assert_eq!(logical_col_for_visual_col(&row, 99.0), 4);
        assert_eq!(logical_col_for_visual_col(&row, -3.0), 0);
    }

    #[test]
    fn logical_col_is_linear_without_special_widths() {
        let row: Vec<CellSnapshot> = "abcdef".chars().map(narrow).collect();
        for col in 0..6 {
            assert_eq!(logical_col_for_visual_col(&row, col as f32 + 0.5), col);
        }
    }

    #[test]
    fn normalize_selection_col_snaps_to_wide_char_start() {
        let row = vec![narrow('a'), wide('中'), spacer(), narrow('b')];
        assert_eq!(normalize_selection_col(&row, 2), 1);
        assert_eq!(normalize_selection_col(&row, 1), 1);
        assert_eq!(normalize_selection_col(&row, 3), 3);
        assert_eq!(normalize_selection_col(&row, 99), 3);
    }

    #[test]
    fn extract_selection_text_returns_expected_multiline_slice() {
        let lines = vec![
            vec![narrow('h'), narrow('i'), narrow(' '), narrow('x')],
            vec![narrow('y'), narrow('o'), narrow(' '), narrow(' ')],
        ];
        let start = SelectionPoint { row: 0, col: 1 };
        let end = SelectionPoint { row: 1, col: 1 };
        assert_eq!(extract_selection_text(&lines, start, end), "i x\nyo");
    }

    #[test]
    fn extract_selection_text_skips_wide_char_spacers() {
        let lines = vec![vec![wide('中'), spacer(), narrow('a')]];
        let start = SelectionPoint { row: 0, col: 0 };
        let end = SelectionPoint { row: 0, col: 2 };
        assert_eq!(extract_selection_text(&lines, start, end), "中a");
    }

    #[test]
    fn extract_selection_text_preserves_cell_zerowidth_sequence() {
        let flag = wide('\u{1F1E8}').with_zerowidth(vec!['\u{1F1F3}']);
        let lines = vec![vec![flag, spacer(), narrow('!')]];
        let start = SelectionPoint { row: 0, col: 0 };
        let end = SelectionPoint { row: 0, col: 2 };
        assert_eq!(
            extract_selection_text(&lines, start, end),
            "\u{1F1E8}\u{1F1F3}!"
        );
    }

    #[test]
    fn selection_bounds_are_normalized() {
        let a = SelectionPoint { row: 4, col: 10 };
        let b = SelectionPoint { row: 1, col: 2 };
        let (start, end) = normalize_selection_bounds(a, b);
        assert_eq!(start, b);
        assert_eq!(end, a);
    }

    #[test]
    fn selection_contains_cell_handles_multi_row_ranges() {
        let start = SelectionPoint { row: 1, col: 2 };
        let end = SelectionPoint { row: 3, col: 1 };
        assert!(!selection_contains_cell(start, end, 0, 5));
        assert!(!selection_contains_cell(start, end, 1, 1));
        assert!(selection_contains_cell(start, end, 1, 2));
        assert!(selection_contains_cell(start, end, 2, 0));
        assert!(selection_contains_cell(start, end, 3, 1));
        assert!(!selection_contains_cell(start, end, 3, 2));
        assert_eq!(selection_row_col_range(start, end, 0, 10), None);
        assert_eq!(selection_row_col_range(start, end, 1, 10), Some((2, 9)));
        assert_eq!(selection_row_col_range(start, end, 2, 10), Some((0, 9)));
        assert_eq!(selection_row_col_range(start, end, 3, 10), Some((0, 1)));
        assert_eq!(selection_row_col_range(start, end, 1, 2), None);
    }

    #[test]
    fn snapshot_cell_wide_char_and_spacer_semantics() {
        use alacritty_terminal::term::cell::Cell;

        let colors = Colors::default();
        let forced = HashSet::new();

        let wide_cell = Cell {
            c: '中',
            flags: Flags::WIDE_CHAR,
            ..Cell::default()
        };
        let snap = snapshot_cell(&wide_cell, &colors, &forced).expect("wide char is content");
        assert_eq!(snap.ch, '中');
        assert_eq!(snap.width_cols, 2);
        assert!(snap.spans_next_col());
        assert!(!snap.expands_layout());

        let spacer_cell = Cell {
            flags: Flags::WIDE_CHAR_SPACER,
            ..Cell::default()
        };
        assert!(snapshot_cell(&spacer_cell, &colors, &forced).is_none());
    }

    #[test]
    fn snapshot_cell_hidden_blanks_content_and_inverse_swaps_colors() {
        use alacritty_terminal::term::cell::Cell;
        use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor};

        let colors = Colors::default();
        let forced = HashSet::new();

        let hidden = Cell {
            c: 'x',
            flags: Flags::HIDDEN,
            ..Cell::default()
        };
        let snap = snapshot_cell(&hidden, &colors, &forced).expect("hidden cell keeps its slot");
        assert_eq!(snap.ch, ' ');
        assert!(snap.zerowidth().is_empty());

        let inverse = Cell {
            c: 'y',
            fg: AnsiColor::Named(NamedColor::Red),
            bg: AnsiColor::Named(NamedColor::Background),
            flags: Flags::INVERSE,
            ..Cell::default()
        };
        let snap = snapshot_cell(&inverse, &colors, &forced).expect("inverse cell is content");
        use crate::color::ansi_to_hsla;
        // INVERSE 交换后：原背景成为前景、红色成为背景。
        assert_eq!(
            snap.bg(),
            Some(ansi_to_hsla(
                AnsiColor::Named(NamedColor::Red),
                &colors,
                Flags::empty(),
                true
            ))
        );
    }

    /// 回归（DSP-7）：BOLD 的亮色变体先落到前景、再随 INVERSE 交换搬到背景——
    /// `\e[1;7;31m` 的反色块是**亮红**背景，不是普通红。
    #[test]
    fn inverse_swaps_resolved_colors_after_bold_variant() {
        use crate::color::ansi_to_hsla;
        use alacritty_terminal::term::cell::Cell;
        use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor};

        let colors = Colors::default();
        let forced = HashSet::new();

        let cell = Cell {
            c: 'z',
            fg: AnsiColor::Named(NamedColor::Red),
            bg: AnsiColor::Named(NamedColor::Background),
            flags: Flags::INVERSE | Flags::BOLD,
            ..Cell::default()
        };
        let snap = snapshot_cell(&cell, &colors, &forced).expect("content cell");

        let bright_red = ansi_to_hsla(
            AnsiColor::Named(NamedColor::Red),
            &colors,
            Flags::BOLD,
            true,
        );
        let plain_red = ansi_to_hsla(
            AnsiColor::Named(NamedColor::Red),
            &colors,
            Flags::empty(),
            true,
        );
        assert_eq!(snap.bg(), Some(bright_red));
        assert_ne!(snap.bg(), Some(plain_red));
        // 前景拿到的是解析后的默认背景色，不带任何变体。
        assert_eq!(
            snap.fg,
            ansi_to_hsla(
                AnsiColor::Named(NamedColor::Background),
                &colors,
                Flags::empty(),
                false
            )
        );
    }

    #[test]
    fn snapshot_cell_forced_double_width_expands_layout_only() {
        use alacritty_terminal::term::cell::Cell;

        let colors = Colors::default();
        let mut forced = HashSet::new();
        forced.insert('…');

        let cell = Cell {
            c: '…',
            ..Cell::default()
        };
        let snap = snapshot_cell(&cell, &colors, &forced).expect("content cell");
        assert!(snap.expands_layout());
        assert!(!snap.spans_next_col());
        assert_eq!(snap.width_cols, 2);
        assert_eq!(cell_advance_cols(&snap), 1);
    }
}
