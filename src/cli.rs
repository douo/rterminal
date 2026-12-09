use clap::{Parser, ValueEnum};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum AmbiguousWidth {
    Single,
    Double,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum Theme {
    Default,
    EyeCare,
}

#[derive(Clone, Parser)]
#[command(name = "agent_terminal")]
pub(crate) struct CliOptions {
    #[arg(long)]
    pub(crate) self_check: bool,
    #[arg(long)]
    pub(crate) show_status_bar: bool,
    #[arg(long, default_value = "Menlo")]
    pub(crate) font_family: String,
    #[arg(long = "font-fallback", value_delimiter = ',')]
    pub(crate) font_fallbacks: Vec<String>,
    #[arg(long = "double-width-char", value_delimiter = ',')]
    pub(crate) double_width_chars: Vec<String>,
    #[arg(long, value_enum, default_value_t = AmbiguousWidth::Single)]
    pub(crate) ambiguous_width: AmbiguousWidth,
    #[arg(long, value_enum, default_value_t = Theme::Default)]
    pub(crate) theme: Theme,
    #[arg(long)]
    pub(crate) input_log_file: Option<PathBuf>,
    #[arg(long)]
    pub(crate) input_log_raw: bool,
    #[arg(long, help = "Disable smooth cursor slide animation")]
    pub(crate) no_cursor_slide: bool,
    #[arg(
        long,
        help = "Force a vertical beam cursor regardless of app cursor mode"
    )]
    pub(crate) force_vertical_cursor: bool,
    #[arg(long, help = "Enable subtle trailing effect for vertical beam cursor")]
    pub(crate) cursor_trail: bool,
    #[arg(
        long,
        help = "Treat macOS Option key as plain text input instead of Meta/Alt"
    )]
    pub(crate) no_option_as_meta: bool,
    /// 默认关闭。这个接口能往 PTY 写任意字节，等于在用户 shell 里执行任意命令，
    /// 所以必须显式开启，而且开启后强制要求 token（见 --debug-http-token）。
    #[arg(
        long,
        help = "Enable the local debug HTTP server (can inject input into your shell)"
    )]
    pub(crate) debug_http: bool,
    #[arg(
        long,
        value_name = "TOKEN",
        help = "Token required by the debug HTTP server; a random one is generated when omitted"
    )]
    pub(crate) debug_http_token: Option<String>,
    /// AGENT_TUI_DEBUG_ADDR 指向非 loopback 地址时必须同时给这个 flag，
    /// 否则拒绝启动——把"任意命令执行"接口绑到 0.0.0.0 不该是一次手滑就能做到的事。
    #[arg(
        long,
        help = "Allow the debug HTTP server to bind a non-loopback address (dangerous)"
    )]
    pub(crate) debug_http_allow_remote: bool,
}

#[cfg(test)]
pub(crate) fn parse_cli_options_from(args: &[&str]) -> CliOptions {
    CliOptions::parse_from(std::iter::once("agent_terminal").chain(args.iter().copied()))
}

pub(crate) fn parse_cli_options() -> CliOptions {
    CliOptions::parse()
}

#[cfg(test)]
mod tests {
    use super::{AmbiguousWidth, Theme, parse_cli_options_from};

    #[test]
    fn ambiguous_width_defaults_to_single() {
        assert_eq!(
            parse_cli_options_from(&[]).ambiguous_width,
            AmbiguousWidth::Single
        );
    }

    #[test]
    fn ambiguous_width_accepts_double() {
        let cli = parse_cli_options_from(&["--ambiguous-width", "double"]);
        assert_eq!(cli.ambiguous_width, AmbiguousWidth::Double);
    }

    #[test]
    fn theme_defaults_to_default() {
        assert_eq!(parse_cli_options_from(&[]).theme, Theme::Default);
    }

    #[test]
    fn theme_accepts_eye_care() {
        let cli = parse_cli_options_from(&["--theme", "eye-care"]);
        assert_eq!(cli.theme, Theme::EyeCare);
    }

    #[test]
    fn input_log_file_argument_parses() {
        let cli = parse_cli_options_from(&["--input-log-file", "/tmp/agent-input.jsonl"]);
        assert_eq!(
            cli.input_log_file.as_deref(),
            Some(std::path::Path::new("/tmp/agent-input.jsonl"))
        );
    }

    /// 这个接口能往用户 shell 注入任意命令，默认必须是关的。
    #[test]
    fn debug_http_is_disabled_by_default() {
        let cli = parse_cli_options_from(&[]);
        assert!(!cli.debug_http);
        assert!(cli.debug_http_token.is_none());
        assert!(!cli.debug_http_allow_remote);
    }

    #[test]
    fn debug_http_flags_parse() {
        let cli = parse_cli_options_from(&[
            "--debug-http",
            "--debug-http-token",
            "s3cret",
            "--debug-http-allow-remote",
        ]);
        assert!(cli.debug_http);
        assert_eq!(cli.debug_http_token.as_deref(), Some("s3cret"));
        assert!(cli.debug_http_allow_remote);
    }

    #[test]
    fn cursor_slide_enabled_by_default() {
        assert!(!parse_cli_options_from(&[]).no_cursor_slide);
    }

    #[test]
    fn cursor_slide_can_be_disabled() {
        assert!(parse_cli_options_from(&["--no-cursor-slide"]).no_cursor_slide);
    }

    #[test]
    fn force_vertical_cursor_defaults_to_disabled() {
        assert!(!parse_cli_options_from(&[]).force_vertical_cursor);
    }

    #[test]
    fn force_vertical_cursor_flag_parses() {
        assert!(parse_cli_options_from(&["--force-vertical-cursor"]).force_vertical_cursor);
    }

    #[test]
    fn cursor_trail_defaults_to_disabled() {
        assert!(!parse_cli_options_from(&[]).cursor_trail);
    }

    #[test]
    fn cursor_trail_flag_parses() {
        assert!(parse_cli_options_from(&["--cursor-trail"]).cursor_trail);
    }

    #[test]
    fn font_fallback_accepts_repeated_and_comma_separated_values() {
        let cli = parse_cli_options_from(&[
            "--font-fallback",
            "Symbols Nerd Font Mono,Apple Symbols",
            "--font-fallback",
            "Noto Sans Symbols",
        ]);
        assert_eq!(
            cli.font_fallbacks,
            vec![
                "Symbols Nerd Font Mono",
                "Apple Symbols",
                "Noto Sans Symbols",
            ]
        );
    }

    #[test]
    fn double_width_char_accepts_repeated_and_comma_separated_values() {
        let cli =
            parse_cli_options_from(&["--double-width-char", "↑,↓", "--double-width-char", "↕"]);
        assert_eq!(cli.double_width_chars, vec!["↑", "↓", "↕"]);
    }
}
