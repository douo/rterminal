use std::sync::OnceLock;

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::{COUNT, Colors};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Rgb};

const ANSI_16_RGB: [(u8, u8, u8); 16] = [
    (0x1d, 0x1f, 0x21), // Black
    (0xcc, 0x66, 0x66), // Red
    (0xb5, 0xbd, 0x68), // Green
    (0xf0, 0xc6, 0x74), // Yellow
    (0x81, 0xa2, 0xbe), // Blue
    (0xb2, 0x94, 0xbb), // Magenta
    (0x8a, 0xbe, 0xb7), // Cyan
    (0xc5, 0xc8, 0xc6), // White
    (0x66, 0x66, 0x66), // BrightBlack
    (0xd5, 0x4e, 0x53), // BrightRed
    (0xb9, 0xca, 0x4a), // BrightGreen
    (0xe7, 0xc5, 0x47), // BrightYellow
    (0x7a, 0xa6, 0xda), // BrightBlue
    (0xc3, 0x97, 0xd8), // BrightMagenta
    (0x70, 0xc0, 0xba), // BrightCyan
    (0xea, 0xea, 0xea), // BrightWhite
];

const DEFAULT_FG_RGB: (u8, u8, u8) = (0xd7, 0xda, 0xe0);
const DEFAULT_BG_RGB: (u8, u8, u8) = (0x0f, 0x11, 0x15);
const DEFAULT_CURSOR_RGB: (u8, u8, u8) = (0x3b, 0x82, 0xf6);
const BRIGHT_FG_RGB: (u8, u8, u8) = (0xff, 0xff, 0xff);

#[inline]
fn rgb_to_hsla((r, g, b): (u8, u8, u8)) -> gpui::Hsla {
    gpui::rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32).into()
}

fn default_slot_rgb(index: usize) -> (u8, u8, u8) {
    match index {
        0..=15 => ANSI_16_RGB[index],
        16..=231 => {
            let idx = (index - 16) as u8;
            (
                cube_value(idx / 36),
                cube_value((idx % 36) / 6),
                cube_value(idx % 6),
            )
        }
        232..=255 => {
            let gray = 8 + (index as u8 - 232) * 10;
            (gray, gray, gray)
        }
        x if x == NamedColor::Foreground as usize => DEFAULT_FG_RGB,
        x if x == NamedColor::Background as usize => DEFAULT_BG_RGB,
        x if x == NamedColor::Cursor as usize => DEFAULT_CURSOR_RGB,
        x if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&x) => {
            dim_rgb(ANSI_16_RGB[x - NamedColor::DimBlack as usize])
        }
        x if x == NamedColor::BrightForeground as usize => BRIGHT_FG_RGB,
        x if x == NamedColor::DimForeground as usize => dim_rgb(DEFAULT_FG_RGB),
        _ => DEFAULT_FG_RGB,
    }
}

fn default_hsla_table() -> &'static [gpui::Hsla; COUNT] {
    static TABLE: OnceLock<[gpui::Hsla; COUNT]> = OnceLock::new();
    TABLE.get_or_init(|| std::array::from_fn(|i| rgb_to_hsla(default_slot_rgb(i))))
}

/// 按 `alacritty_terminal::term::color::Colors` 的 269 槽位预计算的 HSLA 查找表。
///
/// 热路径里把每个 cell 的浮点 RGB→HSLA 转换降为 1 次数组索引；当终端通过 OSC 4/10/11/104
/// 覆写调色板时，`sync()` 只重算发生变化的槽位并返回 `true` 触发全量重绘。
pub(crate) struct ColorLut {
    overrides: [Option<Rgb>; COUNT],
    hsla: [gpui::Hsla; COUNT],
}

impl Default for ColorLut {
    fn default() -> Self {
        Self {
            overrides: [None; COUNT],
            hsla: *default_hsla_table(),
        }
    }
}

impl ColorLut {
    pub(crate) fn sync(&mut self, colors: &Colors) -> bool {
        let mut changed = false;
        let defaults = default_hsla_table();
        for i in 0..COUNT {
            let current = colors[i];
            if current != self.overrides[i] {
                self.overrides[i] = current;
                self.hsla[i] = match current {
                    Some(rgb) => rgb_to_hsla((rgb.r, rgb.g, rgb.b)),
                    None => defaults[i],
                };
                changed = true;
            }
        }
        changed
    }

    #[inline]
    pub(crate) fn default_fg(&self) -> gpui::Hsla {
        self.hsla[NamedColor::Foreground as usize]
    }

    #[inline]
    pub(crate) fn resolve_bg(&self, color: AnsiColor) -> Option<gpui::Hsla> {
        match color {
            AnsiColor::Named(NamedColor::Background) => None,
            other => Some(self.resolve(other, Flags::empty(), false)),
        }
    }

    #[inline]
    pub(crate) fn resolve(
        &self,
        color: AnsiColor,
        flags: Flags,
        is_foreground: bool,
    ) -> gpui::Hsla {
        match color {
            AnsiColor::Named(named) => {
                self.hsla[named_color_variant(named, flags, is_foreground) as usize]
            }
            AnsiColor::Indexed(index) => {
                let slot = if is_foreground && flags.contains(Flags::DIM) {
                    match index {
                        8..=15 => (index - 8) as usize,
                        0..=7 => NamedColor::DimBlack as usize + index as usize,
                        _ => index as usize,
                    }
                } else {
                    index as usize
                };
                self.hsla[slot]
            }
            AnsiColor::Spec(rgb) => {
                let mut value = (rgb.r, rgb.g, rgb.b);
                // DIM 对 BOLD+DIM 同样生效（DSP-5）：alacritty 把两者并存按 DIM 处理。
                if is_foreground && flags.contains(Flags::DIM) {
                    value = dim_rgb(value);
                }
                rgb_to_hsla(value)
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn ansi_bg_to_hsla(color: AnsiColor, colors: &Colors) -> Option<gpui::Hsla> {
    let mut lut = ColorLut::default();
    lut.sync(colors);
    lut.resolve_bg(color)
}

#[cfg(test)]
pub(crate) fn ansi_to_hsla(
    color: AnsiColor,
    colors: &Colors,
    flags: Flags,
    is_foreground: bool,
) -> gpui::Hsla {
    let mut lut = ColorLut::default();
    lut.sync(colors);
    lut.resolve(color, flags, is_foreground)
}

#[inline]
fn named_color_variant(named: NamedColor, flags: Flags, is_foreground: bool) -> NamedColor {
    if !is_foreground {
        return named;
    }

    match (
        flags.contains(Flags::BOLD),
        flags.contains(Flags::DIM),
        named,
    ) {
        (true, false, NamedColor::Foreground) => NamedColor::BrightForeground,
        (true, false, value) => value.to_bright(),
        // DIM 压过 BOLD+DIM（DSP-5）：此前落进兜底分支返回原色。
        (_, true, value) => value.to_dim(),
        _ => named,
    }
}

pub(crate) fn indexed_to_rgb(index: u8, colors: &Colors) -> (u8, u8, u8) {
    if let Some(rgb) = colors[index as usize] {
        return (rgb.r, rgb.g, rgb.b);
    }
    default_slot_rgb(index as usize)
}

fn cube_value(step: u8) -> u8 {
    match step {
        0 => 0,
        n => 55 + n * 40,
    }
}

fn dim_rgb((r, g, b): (u8, u8, u8)) -> (u8, u8, u8) {
    (
        ((r as f32) * 0.66) as u8,
        ((g as f32) * 0.66) as u8,
        ((b as f32) * 0.66) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::vte::ansi::Rgb;

    fn hsla(color: AnsiColor, flags: Flags) -> gpui::Hsla {
        ansi_to_hsla(color, &Colors::default(), flags, true)
    }

    /// 回归（DSP-5）：BOLD+DIM 并存按 DIM 处理（对齐 alacritty），不再返回原色。
    #[test]
    fn bold_dim_named_color_resolves_to_dim_variant() {
        let bold_dim = hsla(AnsiColor::Named(NamedColor::Red), Flags::BOLD | Flags::DIM);
        let dim = hsla(AnsiColor::Named(NamedColor::Red), Flags::DIM);
        let plain = hsla(AnsiColor::Named(NamedColor::Red), Flags::empty());

        assert_eq!(bold_dim, dim);
        assert_ne!(bold_dim, plain);
    }

    /// 回归（DSP-5）：Spec 真彩色的 DIM 同样压过 BOLD。
    #[test]
    fn bold_dim_spec_color_is_dimmed() {
        let spec = AnsiColor::Spec(Rgb {
            r: 200,
            g: 100,
            b: 50,
        });
        assert_eq!(hsla(spec, Flags::BOLD | Flags::DIM), hsla(spec, Flags::DIM));
        assert_ne!(
            hsla(spec, Flags::BOLD | Flags::DIM),
            hsla(spec, Flags::empty())
        );
    }

    /// 回归（DSP-6）：Indexed 前景不再忽略 DIM——标准色落 Dim 变体、亮色回落基色。
    #[test]
    fn indexed_foreground_honors_dim() {
        let dim_red = hsla(AnsiColor::Indexed(1), Flags::DIM);
        let named_dim_red = hsla(AnsiColor::Named(NamedColor::DimRed), Flags::empty());
        assert_eq!(dim_red, named_dim_red);

        let dim_bright_red = hsla(AnsiColor::Indexed(9), Flags::DIM);
        let plain_red = hsla(AnsiColor::Indexed(1), Flags::empty());
        assert_eq!(dim_bright_red, plain_red);

        // 256 色区间不做变暗（对齐 alacritty）。
        assert_eq!(
            hsla(AnsiColor::Indexed(120), Flags::DIM),
            hsla(AnsiColor::Indexed(120), Flags::empty())
        );
    }

    /// 背景色不受 DIM/BOLD 变体影响。
    #[test]
    fn background_ignores_dim_and_bold() {
        let colors = Colors::default();
        let bg = ansi_bg_to_hsla(AnsiColor::Indexed(1), &colors);
        assert!(bg.is_some());
        assert_eq!(
            bg,
            Some(ansi_to_hsla(
                AnsiColor::Indexed(1),
                &colors,
                Flags::empty(),
                false
            ))
        );
    }

    #[test]
    fn color_lut_sync_applies_and_resets_palette_overrides() {
        let mut colors = Colors::default();
        let mut lut = ColorLut::default();
        assert!(!lut.sync(&colors));
        let default_red = lut.resolve(AnsiColor::Named(NamedColor::Red), Flags::empty(), true);

        colors[NamedColor::Red] = Some(Rgb {
            r: 10,
            g: 20,
            b: 30,
        });
        assert!(lut.sync(&colors));
        assert!(!lut.sync(&colors));
        assert_eq!(
            lut.resolve(AnsiColor::Named(NamedColor::Red), Flags::empty(), true),
            rgb_to_hsla((10, 20, 30))
        );

        colors[NamedColor::Red] = None;
        assert!(lut.sync(&colors));
        assert_eq!(
            lut.resolve(AnsiColor::Named(NamedColor::Red), Flags::empty(), true),
            default_red
        );
    }
}
