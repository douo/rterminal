use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KittyKeyEventType {
    Press,
    Repeat,
    Release,
}

pub(crate) fn encode_keystroke(keystroke: &gpui::Keystroke) -> Option<Vec<u8>> {
    // Reserve platform/function chords for app-level shortcuts such as paste.
    if keystroke.modifiers.platform || keystroke.modifiers.function {
        return None;
    }

    if let Some(bytes) = encode_special_keystroke(keystroke) {
        return Some(bytes);
    }

    encode_printable_keystroke(keystroke)
}

pub(crate) fn encode_keystroke_with_mode(
    keystroke: &gpui::Keystroke,
    mode: TermMode,
    event_type: KittyKeyEventType,
) -> Option<Vec<u8>> {
    // Reserve platform/function chords for app-level shortcuts such as paste.
    if keystroke.modifiers.platform || keystroke.modifiers.function {
        return None;
    }

    if mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL)
        && let Some(bytes) = encode_kitty_keystroke(keystroke, mode, event_type)
    {
        return Some(bytes);
    }

    match event_type {
        KittyKeyEventType::Release => None,
        KittyKeyEventType::Press | KittyKeyEventType::Repeat => encode_keystroke(keystroke),
    }
}

fn encode_special_keystroke(keystroke: &gpui::Keystroke) -> Option<Vec<u8>> {
    let key = keystroke.key.as_str();
    let m = keystroke.modifiers;

    if !m.shift && !m.alt && !m.control {
        return match key {
            "space" => Some(vec![b' ']),
            "enter" => Some(vec![b'\r']),
            "tab" => Some(vec![b'\t']),
            "backspace" => Some(vec![0x7f]),
            "escape" => Some(vec![0x1b]),
            _ => functional_key_spec(key).map(|(_, _, seq)| seq.to_vec()),
        };
    }

    match (key, m.shift, m.alt, m.control) {
        ("tab", true, false, false) => return Some(b"\x1b[Z".to_vec()),
        ("enter", true, false, false) => return Some(vec![b'\n']),
        ("enter", false, true, false) => return Some(vec![0x1b, b'\r']),
        ("backspace", false, false, true) => return Some(vec![0x08]),
        ("backspace", false, true, false) => return Some(vec![0x1b, 0x7f]),
        ("space", false, false, true) => return Some(vec![0x00]),
        _ => {}
    }

    if let Some(bytes) = encode_functional_key(key, modifier_code(m), None) {
        return Some(bytes);
    }

    // macOS Option-as-Meta 会把 key_char 变成 Option 变体字形（如 Option+W -> ∑），
    // 终端 Meta 绑定优先使用物理 ASCII 键名。
    if m.alt && !m.control {
        let kc = keystroke
            .key_char
            .as_deref()
            .filter(|v| !v.is_empty() && !v.chars().any(char::is_control));
        let meta_text = if key.len() == 1 && kc.is_some_and(|v| !v.is_ascii()) {
            Some(key)
        } else {
            kc.or_else(|| (key.chars().count() == 1).then_some(key))
        };
        if let Some(text) = meta_text {
            let mut bytes = Vec::with_capacity(1 + text.len());
            bytes.push(0x1b);
            bytes.extend_from_slice(text.as_bytes());
            return Some(bytes);
        }
    }

    None
}

fn encode_kitty_keystroke(
    keystroke: &gpui::Keystroke,
    mode: TermMode,
    event_type: KittyKeyEventType,
) -> Option<Vec<u8>> {
    if (event_type != KittyKeyEventType::Press && !mode.contains(TermMode::REPORT_EVENT_TYPES))
        || keystroke.is_ime_in_progress()
    {
        return None;
    }

    let key = keystroke.key.as_str();
    let mods = modifier_code(keystroke.modifiers);
    let report_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let disambiguate = mode.contains(TermMode::DISAMBIGUATE_ESC_CODES);
    let report_events = mode.contains(TermMode::REPORT_EVENT_TYPES);

    if report_all {
        return encode_kitty_csi_u(keystroke, mode, event_type)
            .or_else(|| encode_functional_key(key, mods, report_events.then_some(event_type)));
    }
    if report_events && event_type != KittyKeyEventType::Press {
        // REPORT_EVENT_TYPES 要求所有键（含可打印键）的 release/repeat 都上报（COR-12）。
        return encode_functional_key(key, mods, Some(event_type))
            .or_else(|| encode_kitty_csi_u(keystroke, mode, event_type));
    }
    if disambiguate && should_disambiguate_as_csi_u(keystroke) {
        return encode_kitty_csi_u(keystroke, mode, event_type);
    }
    if report_events && event_type == KittyKeyEventType::Press {
        return encode_functional_key(key, mods, Some(event_type));
    }
    None
}

fn should_disambiguate_as_csi_u(keystroke: &gpui::Keystroke) -> bool {
    let key = keystroke.key.as_str();
    let m = keystroke.modifiers;
    if key == "escape" {
        return true;
    }
    // Shift+Tab 有无歧义 legacy 编码 CSI Z，不提升为 CSI-u。
    if matches!(key, "tab" | "enter" | "backspace") {
        return m.control || m.alt;
    }
    (m.alt || m.control) && kitty_key_code(keystroke).is_some()
}

fn encode_kitty_csi_u(
    keystroke: &gpui::Keystroke,
    mode: TermMode,
    event_type: KittyKeyEventType,
) -> Option<Vec<u8>> {
    use std::fmt::Write as _;

    let key_code = kitty_key_code(keystroke)?;
    let mut seq = String::with_capacity(24);
    let _ = write!(&mut seq, "\x1b[{key_code}");
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS)
        && keystroke.modifiers.shift
        && let Some(shifted) = single_non_control_key_char(keystroke).map(|c| c as u32)
        && shifted != key_code
    {
        let _ = write!(&mut seq, ":{shifted}");
    }
    let _ = write!(&mut seq, ";{}", modifier_code(keystroke.modifiers));
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        let _ = write!(&mut seq, ":{}", event_type as u8 + 1);
    }
    // kitty 规范：associated text 不随 release 上报（COR-12）。
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_ASSOCIATED_TEXT)
        && event_type != KittyKeyEventType::Release
        && let Some(text) = keystroke.key_char.as_deref()
        && !text.is_empty()
        && !text.chars().any(char::is_control)
    {
        for (i, ch) in text.chars().enumerate() {
            let _ = write!(&mut seq, "{}{}", if i == 0 { ';' } else { ':' }, ch as u32);
        }
    }
    seq.push('u');
    Some(seq.into_bytes())
}

fn kitty_key_code(keystroke: &gpui::Keystroke) -> Option<u32> {
    let named = match keystroke.key.as_str() {
        "escape" => 27,
        "enter" => 13,
        "tab" => 9,
        "backspace" => 127,
        "space" => 32,
        "shift" => 57441,
        "control" | "ctrl" => 57442,
        "alt" | "option" => 57443,
        "super" | "cmd" | "command" => 57444,
        _ => {
            let ch =
                single_char(&keystroke.key).or_else(|| single_non_control_key_char(keystroke))?;
            return Some(ch.to_ascii_lowercase() as u32);
        }
    };
    Some(named)
}

fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}

fn single_non_control_key_char(keystroke: &gpui::Keystroke) -> Option<char> {
    single_char(keystroke.key_char.as_deref()?).filter(|ch| !ch.is_control())
}

/// 功能键/方向键的唯一规范表：`(modified_param, modified_suffix, unmodified_seq)`。
/// 带修饰 F3 用 xterm 的 `CSI 13;m~` 避开与 DSR `CSI 1;mR` 冲突（COR-12）。
fn functional_key_spec(key: &str) -> Option<(u8, char, &'static [u8])> {
    Some(match key {
        "up" => (1, 'A', b"\x1b[A"),
        "down" => (1, 'B', b"\x1b[B"),
        "right" => (1, 'C', b"\x1b[C"),
        "left" => (1, 'D', b"\x1b[D"),
        "home" => (1, 'H', b"\x1b[H"),
        "end" => (1, 'F', b"\x1b[F"),
        "insert" => (2, '~', b"\x1b[2~"),
        "delete" => (3, '~', b"\x1b[3~"),
        "pageup" => (5, '~', b"\x1b[5~"),
        "pagedown" => (6, '~', b"\x1b[6~"),
        "f1" => (1, 'P', b"\x1bOP"),
        "f2" => (1, 'Q', b"\x1bOQ"),
        "f3" => (13, '~', b"\x1bOR"),
        "f4" => (1, 'S', b"\x1bOS"),
        "f5" => (15, '~', b"\x1b[15~"),
        "f6" => (17, '~', b"\x1b[17~"),
        "f7" => (18, '~', b"\x1b[18~"),
        "f8" => (19, '~', b"\x1b[19~"),
        "f9" => (20, '~', b"\x1b[20~"),
        "f10" => (21, '~', b"\x1b[21~"),
        "f11" => (23, '~', b"\x1b[23~"),
        "f12" => (24, '~', b"\x1b[24~"),
        _ => return None,
    })
}

fn encode_functional_key(
    key: &str,
    modifier_code: u8,
    event_type: Option<KittyKeyEventType>,
) -> Option<Vec<u8>> {
    let (param, suffix, _) = functional_key_spec(key)?;
    let seq = match event_type {
        Some(ev) => format!("\x1b[{param};{modifier_code}:{}{suffix}", ev as u8 + 1),
        None => format!("\x1b[{param};{modifier_code}{suffix}"),
    };
    Some(seq.into_bytes())
}

fn modifier_code(m: gpui::Modifiers) -> u8 {
    1 + u8::from(m.shift) + (u8::from(m.alt) << 1) + (u8::from(m.control) << 2)
}

/// Ctrl+键 → 控制字节。表外的键**不发送任何字节**。
///
/// 之前这里对任意单字节 ASCII 键统一做 `to_ascii_lowercase() & 0x1f`，可那个运算只对
/// 字母和少数符号有意义。对标点和数字它会产出完全无关的控制字节，而且不是"没反应"
/// 这种无害的错，是会动到用户数据的错：
///
/// - `Ctrl+-` → `0x2d & 0x1f` = `0x0d` = **CR**，等于替用户按回车、执行掉当前命令行
/// - `Ctrl+3` → `0x13` = XOFF，在开了 ixon 的终端里直接冻结输出
/// - `Ctrl+2` → `0x12` = ^R，误触发 bash 的反向搜索
/// - `Ctrl+;` → `0x1b` = ESC，把 vim 踢出插入模式
///
/// 表与 alacritty 的 `ctrl_mapping` 一致（本项目本来就用它的 VT 状态机，行为对齐它
/// 比自创一套更可靠）。宁可什么都不发，也不要猜一个字节出来。
///
/// 注意 `Ctrl+Space` → NUL 不在这里：它的 key 是 `"space"`（多字符），
/// 在 `encode_special_keystroke` 里已经处理过了。
fn ctrl_mapping(key: &str) -> Option<u8> {
    Some(match single_char(key)? {
        '@' => 0x00,
        'a'..='z' => key.as_bytes()[0] - 0x60,
        'A'..='Z' => key.as_bytes()[0] - 0x40,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' => 0x1f,
        '?' => 0x7f,
        _ => return None,
    })
}

fn encode_printable_keystroke(keystroke: &gpui::Keystroke) -> Option<Vec<u8>> {
    if keystroke.is_ime_in_progress() {
        return None;
    }
    if keystroke.modifiers.control {
        let byte = ctrl_mapping(&keystroke.key)?;
        // Ctrl+Alt+x 的 xterm 传统是 ESC 前缀 + ctrl 字节（COR-7）。
        return Some(if keystroke.modifiers.alt {
            vec![0x1b, byte]
        } else {
            vec![byte]
        });
    }
    if let Some(kc) = keystroke.key_char.as_deref().filter(|v| !v.is_empty()) {
        return Some(kc.as_bytes().to_vec());
    }
    (keystroke.key.chars().count() == 1).then(|| keystroke.key.as_bytes().to_vec())
}

pub(crate) fn should_defer_to_text_input(
    keystroke: &gpui::Keystroke,
    option_as_meta: bool,
) -> bool {
    let m = keystroke.modifiers;
    let key = keystroke.key.as_str();
    if !cfg!(target_os = "macos")
        || m.control
        || m.platform
        || m.function
        || (m.alt && option_as_meta)
        || matches!(key, "enter" | "tab" | "backspace" | "escape")
        || functional_key_spec(key).is_some()
    {
        return false;
    }

    // 死键（Option+E/I/N/U/`）此刻 key_char 为 None，只对单可打印键放行给 IME（COR-9）。
    if m.alt
        && !option_as_meta
        && keystroke.key_char.is_none()
        && single_char(key).is_some_and(|ch| !ch.is_control() && !ch.is_whitespace())
    {
        return true;
    }

    keystroke
        .key_char
        .as_deref()
        .is_some_and(|ch| !ch.is_empty() && !ch.chars().any(char::is_control))
}

pub(crate) fn is_paste_shortcut(keystroke: &gpui::Keystroke) -> bool {
    let m = keystroke.modifiers;
    keystroke.key.eq_ignore_ascii_case("v")
        && ((m.platform && !m.control) || (m.control && m.shift))
}

pub(crate) fn is_copy_shortcut(keystroke: &gpui::Keystroke) -> bool {
    cfg!(target_os = "macos")
        && is_platform_shortcut(keystroke.modifiers)
        && keystroke.key.eq_ignore_ascii_case("c")
}

pub(crate) fn is_select_all_shortcut(keystroke: &gpui::Keystroke) -> bool {
    cfg!(target_os = "macos")
        && is_platform_shortcut(keystroke.modifiers)
        && !keystroke.modifiers.shift
        && keystroke.key.eq_ignore_ascii_case("a")
}

/// Cancel an in-progress remote image upload while the tab's input is locked.
pub(crate) fn is_upload_cancel_shortcut(keystroke: &gpui::Keystroke) -> bool {
    let m = keystroke.modifiers;
    if m.platform || m.alt || m.shift || m.function {
        return false;
    }
    (!m.control && keystroke.key.eq_ignore_ascii_case("escape"))
        || (m.control && keystroke.key.eq_ignore_ascii_case("c"))
}

/// Shortcuts allowed to bubble up to `TerminalTabs` / the OS while this tab's
/// PTY input is locked during a remote image upload (switching/creating/closing
/// tabs, quitting, etc.). Mutating shortcuts such as Cmd+V / Cmd+A stay blocked.
pub(crate) fn should_pass_through_while_input_locked(keystroke: &gpui::Keystroke) -> bool {
    if is_paste_shortcut(keystroke) || is_select_all_shortcut(keystroke) {
        return false;
    }
    let m = keystroke.modifiers;
    if is_platform_shortcut(m) {
        return true;
    }
    m.control && !m.platform && !m.alt && !m.function && keystroke.key.eq_ignore_ascii_case("tab")
}

pub(crate) fn is_zoom_in_shortcut(keystroke: &gpui::Keystroke) -> bool {
    is_platform_key_or_char(keystroke, &["=", "equal", "plus", "+"], &["=", "+"])
}

pub(crate) fn is_zoom_out_shortcut(keystroke: &gpui::Keystroke) -> bool {
    is_platform_key_or_char(keystroke, &["-", "minus", "_"], &["-", "_"])
}

fn is_platform_key_or_char(keystroke: &gpui::Keystroke, keys: &[&str], chars: &[&str]) -> bool {
    is_platform_shortcut(keystroke.modifiers)
        && (keys.iter().any(|c| keystroke.key.eq_ignore_ascii_case(c))
            || keystroke
                .key_char
                .as_deref()
                .is_some_and(|ch| chars.contains(&ch)))
}

fn is_platform_shortcut(m: gpui::Modifiers) -> bool {
    m.platform && !m.control && !m.alt && !m.function
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(key: &str) -> gpui::Keystroke {
        gpui::Keystroke {
            modifiers: gpui::Modifiers {
                control: true,
                ..gpui::Modifiers::none()
            },
            key: key.to_string(),
            key_char: None,
        }
    }

    /// 回归（COR-1）：Ctrl+标点/数字 曾经被 `& 0x1f` 打成完全无关的控制字节。
    /// 其中 Ctrl+- 会发出 CR，等于替用户执行掉当前命令行。
    /// 现在表外的键一个字节都不发。
    #[test]
    fn ctrl_punctuation_and_digits_send_nothing() {
        for key in ["-", "/", "1", "2", "3", ";", ",", ".", "=", "'"] {
            assert_eq!(
                encode_keystroke(&ctrl(key)),
                None,
                "ctrl-{key} must not produce a control byte"
            );
        }
    }

    /// 具体钉住那几个最危险的旧行为，防止有人"顺手"把掩码写回来。
    #[test]
    fn ctrl_dash_no_longer_sends_carriage_return() {
        assert_ne!(encode_keystroke(&ctrl("-")), Some(vec![b'\r']));
        // 0x13 = XOFF，会冻结终端输出。
        assert_ne!(encode_keystroke(&ctrl("3")), Some(vec![0x13]));
        // 0x1b = ESC，会把 vim 踢出插入模式。
        assert_ne!(encode_keystroke(&ctrl(";")), Some(vec![0x1b]));
    }

    #[test]
    fn ctrl_letters_and_symbols_use_the_standard_table() {
        assert_eq!(encode_keystroke(&ctrl("a")), Some(vec![0x01]));
        assert_eq!(encode_keystroke(&ctrl("c")), Some(vec![0x03]));
        assert_eq!(encode_keystroke(&ctrl("z")), Some(vec![0x1a]));
        assert_eq!(encode_keystroke(&ctrl("@")), Some(vec![0x00]));
        assert_eq!(encode_keystroke(&ctrl("[")), Some(vec![0x1b]));
        assert_eq!(encode_keystroke(&ctrl("\\")), Some(vec![0x1c]));
        assert_eq!(encode_keystroke(&ctrl("]")), Some(vec![0x1d]));
        assert_eq!(encode_keystroke(&ctrl("^")), Some(vec![0x1e]));
        assert_eq!(encode_keystroke(&ctrl("_")), Some(vec![0x1f]));
        assert_eq!(encode_keystroke(&ctrl("?")), Some(vec![0x7f]));
    }

    fn ks(key: &str, key_char: Option<&str>, modifiers: gpui::Modifiers) -> gpui::Keystroke {
        gpui::Keystroke {
            modifiers,
            key: key.to_string(),
            key_char: key_char.map(str::to_string),
        }
    }

    fn plain(key: &str) -> gpui::Keystroke {
        ks(key, Some(key), gpui::Modifiers::none())
    }

    #[test]
    fn ctrl_space_still_sends_nul() {
        let ks = gpui::Keystroke::parse("ctrl-space").expect("parse ctrl-space");
        assert_eq!(encode_keystroke(&ks), Some(vec![0x00]));
    }

    /// 回归（COR-7）：Ctrl+Alt+x 的 xterm 传统是 ESC 前缀 + ctrl 字节。
    /// 少了前缀，Emacs 的 C-M-* 与 readline 绑定全部失效。
    #[test]
    fn ctrl_alt_letter_gets_escape_prefix() {
        let mut mods = gpui::Modifiers::control();
        mods.alt = true;
        assert_eq!(
            encode_keystroke(&ks("x", None, mods)),
            Some(vec![0x1b, 0x18])
        );
    }

    /// 回归（COR-9）：--no-option-as-meta 下的死键（Option+E 等）此刻 key_char 为 None，
    /// 但 macOS 已经开始组合。此前会既发出 ESC+key 又提交组合结果 → 双重输入。
    #[test]
    fn dead_keys_defer_to_text_input_when_option_is_not_meta() {
        let dead_key = ks("e", None, gpui::Modifiers::alt());

        assert!(should_defer_to_text_input(&dead_key, false));
        // option_as_meta 打开时 Alt 就是 Meta，仍然走编码路径。
        assert!(!should_defer_to_text_input(&dead_key, true));
    }

    /// 上面那条不能顺手把 Alt+功能键吞掉。
    #[test]
    fn alt_function_keys_still_reach_the_encoder() {
        assert!(!should_defer_to_text_input(
            &ks("f1", None, gpui::Modifiers::alt()),
            false
        ));
    }

    #[test]
    fn encodes_shift_tab() {
        let ks = gpui::Keystroke::parse("shift-tab").expect("parse shift-tab");
        assert_eq!(encode_keystroke(&ks), Some(b"\x1b[Z".to_vec()));
    }

    #[test]
    fn encodes_ctrl_left() {
        let ks = gpui::Keystroke::parse("ctrl-left").expect("parse ctrl-left");
        assert_eq!(encode_keystroke(&ks), Some(b"\x1b[1;5D".to_vec()));
    }

    #[test]
    fn encodes_alt_printable_with_escape_prefix() {
        let ks = gpui::Keystroke::parse("alt-x").expect("parse alt-x");
        assert_eq!(encode_keystroke(&ks), Some(vec![0x1b, b'x']));
    }

    #[test]
    fn encodes_alt_ascii_key_instead_of_macos_option_glyph() {
        let k = ks("w", Some("∑"), gpui::Modifiers::alt());
        assert_eq!(encode_keystroke(&k), Some(vec![0x1b, b'w']));
    }

    #[test]
    fn preserves_alt_shift_ascii_key_characters() {
        let mut mods = gpui::Modifiers::alt();
        mods.shift = true;
        let k = ks("w", Some("W"), mods);
        assert_eq!(encode_keystroke(&k), Some(vec![0x1b, b'W']));
    }

    #[test]
    fn mode_aware_encoding_keeps_default_legacy_behavior() {
        let ks = gpui::Keystroke::parse("alt-x").expect("parse alt-x");
        assert_eq!(
            encode_keystroke_with_mode(&ks, TermMode::default(), KittyKeyEventType::Press),
            Some(vec![0x1b, b'x'])
        );
    }

    #[test]
    fn kitty_disambiguates_alt_printable_as_csi_u() {
        let ks = gpui::Keystroke::parse("alt-x").expect("parse alt-x");
        assert_eq!(
            encode_keystroke_with_mode(
                &ks,
                TermMode::DISAMBIGUATE_ESC_CODES,
                KittyKeyEventType::Press
            ),
            Some(b"\x1b[120;3u".to_vec())
        );
    }

    #[test]
    fn kitty_reports_all_plain_printable_keys_as_csi_u() {
        assert_eq!(
            encode_keystroke_with_mode(
                &plain("x"),
                TermMode::REPORT_ALL_KEYS_AS_ESC,
                KittyKeyEventType::Press
            ),
            Some(b"\x1b[120;1u".to_vec())
        );
    }

    #[test]
    fn kitty_reports_repeat_event_type_when_requested() {
        assert_eq!(
            encode_keystroke_with_mode(
                &plain("x"),
                TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_EVENT_TYPES,
                KittyKeyEventType::Repeat
            ),
            Some(b"\x1b[120;1:2u".to_vec())
        );
    }

    #[test]
    fn kitty_reports_release_event_type_when_requested() {
        assert_eq!(
            encode_keystroke_with_mode(
                &plain("x"),
                TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_EVENT_TYPES,
                KittyKeyEventType::Release
            ),
            Some(b"\x1b[120;1:3u".to_vec())
        );
    }

    /// 回归（COR-12）：仅 DISAMBIGUATE+REPORT_EVENT_TYPES 时，可打印键的
    /// release 也要以 CSI-u 上报，否则应用端无法配对 press/release。
    #[test]
    fn kitty_reports_printable_release_without_report_all() {
        assert_eq!(
            encode_keystroke_with_mode(
                &plain("a"),
                TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_EVENT_TYPES,
                KittyKeyEventType::Release
            ),
            Some(b"\x1b[97;1:3u".to_vec())
        );
    }

    /// 回归（COR-12）：release 事件不携带 associated text（kitty 规范仅 press/repeat 带）。
    #[test]
    fn kitty_release_omits_associated_text() {
        let k = plain("a");
        let mode = TermMode::REPORT_ALL_KEYS_AS_ESC
            | TermMode::REPORT_EVENT_TYPES
            | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(
            encode_keystroke_with_mode(&k, mode, KittyKeyEventType::Press),
            Some(b"\x1b[97;1:1;97u".to_vec())
        );
        assert_eq!(
            encode_keystroke_with_mode(&k, mode, KittyKeyEventType::Release),
            Some(b"\x1b[97;1:3u".to_vec())
        );
    }

    /// 回归（COR-12）：legacy 带修饰 F3 不再编码成 CSI 1;mR——那与 DSR 光标
    /// 位置应答（CSI row;colR）形态冲突。改用 xterm 的 CSI 13;m~。
    #[test]
    fn legacy_modified_f3_avoids_dsr_collision() {
        let k = ks("f3", None, gpui::Modifiers::shift());
        assert_eq!(
            encode_keystroke_with_mode(&k, TermMode::empty(), KittyKeyEventType::Press),
            Some(b"\x1b[13;2~".to_vec())
        );
    }

    #[test]
    fn kitty_associated_text_embeds_key_char_codepoints() {
        let k = ks("a", Some("A"), gpui::Modifiers::shift());
        assert_eq!(
            encode_keystroke_with_mode(
                &k,
                TermMode::REPORT_ALL_KEYS_AS_ESC
                    | TermMode::REPORT_ALTERNATE_KEYS
                    | TermMode::REPORT_ASSOCIATED_TEXT,
                KittyKeyEventType::Press
            ),
            Some(b"\x1b[97:65;2;65u".to_vec())
        );
    }

    #[test]
    fn upload_cancel_shortcut_matches_only_esc_and_ctrl_c() {
        assert!(is_upload_cancel_shortcut(&ks(
            "escape",
            None,
            gpui::Modifiers::none()
        )));
        assert!(is_upload_cancel_shortcut(&ctrl("c")));
        assert!(!is_upload_cancel_shortcut(&ctrl("b")));
        assert!(!is_upload_cancel_shortcut(&ks(
            "c",
            None,
            gpui::Modifiers::command()
        )));
        assert!(!is_upload_cancel_shortcut(&ks(
            "escape",
            None,
            gpui::Modifiers::shift()
        )));
    }

    #[test]
    fn locked_input_passes_tab_switching_shortcuts_and_blocks_terminal_input() {
        let cmd = gpui::Modifiers::command();
        let cmd_shift = gpui::Modifiers {
            platform: true,
            shift: true,
            ..gpui::Modifiers::none()
        };
        let ctrl_shift = gpui::Modifiers {
            control: true,
            shift: true,
            ..gpui::Modifiers::none()
        };

        // Tab & app shortcuts must keep working while current tab is locked
        assert!(should_pass_through_while_input_locked(&ks("1", None, cmd)));
        assert!(should_pass_through_while_input_locked(&ks("t", None, cmd)));
        assert!(should_pass_through_while_input_locked(&ks("w", None, cmd)));
        assert!(should_pass_through_while_input_locked(&ks(
            "]", None, cmd_shift
        )));
        assert!(should_pass_through_while_input_locked(&ctrl("tab")));
        assert!(should_pass_through_while_input_locked(&ks(
            "tab", None, ctrl_shift
        )));

        // Mutating shortcuts and regular PTY input must stay blocked
        assert!(!should_pass_through_while_input_locked(&ks("v", None, cmd)));
        assert!(!should_pass_through_while_input_locked(&ks("a", None, cmd)));
        assert!(!should_pass_through_while_input_locked(&ks(
            "v", None, ctrl_shift
        )));
        assert!(!should_pass_through_while_input_locked(&ctrl("b")));
        assert!(!should_pass_through_while_input_locked(&plain("x")));
    }
}
