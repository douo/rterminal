use gpui::Keystroke;

pub(crate) const LATIN_INPUT_SOURCE_ID: &str = "com.apple.keylayout.ABC";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AutomationAction {
    SelectInputSource { source_id: String },
}

#[derive(Clone, Debug)]
pub(crate) struct AutomationRules {
    rules: Vec<AutomationRule>,
}

#[derive(Clone, Debug)]
struct AutomationRule {
    trigger: AutomationTrigger,
    actions: Vec<AutomationAction>,
}

#[derive(Clone, Debug)]
enum AutomationTrigger {
    KeyDown(KeyChord),
}

#[derive(Clone, Debug)]
struct KeyChord {
    key: String,
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    function: bool,
}

impl KeyChord {
    fn control(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            control: true,
            alt: false,
            shift: false,
            platform: false,
            function: false,
        }
    }

    fn matches(&self, keystroke: &Keystroke) -> bool {
        let modifiers = keystroke.modifiers;
        self.key.eq_ignore_ascii_case(&keystroke.key)
            && self.control == modifiers.control
            && self.alt == modifiers.alt
            && self.shift == modifiers.shift
            && self.platform == modifiers.platform
            && self.function == modifiers.function
    }
}

impl AutomationRules {
    pub(crate) fn actions_for_key_down(
        &self,
        keystroke: &Keystroke,
        is_repeat: bool,
    ) -> Vec<AutomationAction> {
        // 长按 prefix 时仍由原有键盘路径决定是否发送 repeat；输入源只需在首次
        // key-down 时切换一次，避免重复调用系统 API 和反复刷新输入上下文。
        if is_repeat {
            return Vec::new();
        }

        self.rules
            .iter()
            .filter_map(|rule| match &rule.trigger {
                AutomationTrigger::KeyDown(chord) if chord.matches(keystroke) => {
                    Some(rule.actions.iter().cloned())
                }
                _ => None,
            })
            .flatten()
            .collect()
    }
}

impl Default for AutomationRules {
    fn default() -> Self {
        Self {
            rules: vec![AutomationRule {
                trigger: AutomationTrigger::KeyDown(KeyChord::control("z")),
                actions: vec![AutomationAction::SelectInputSource {
                    source_id: LATIN_INPUT_SOURCE_ID.to_string(),
                }],
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Keystroke, Modifiers};

    use super::{AutomationAction, AutomationRules, LATIN_INPUT_SOURCE_ID};

    fn keystroke(key: &str, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_string(),
            key_char: None,
        }
    }

    #[test]
    fn ctrl_z_selects_the_latin_input_source() {
        let actions = AutomationRules::default().actions_for_key_down(
            &keystroke(
                "z",
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
            ),
            false,
        );

        assert_eq!(
            actions,
            vec![AutomationAction::SelectInputSource {
                source_id: LATIN_INPUT_SOURCE_ID.to_string(),
            }]
        );
    }

    #[test]
    fn ctrl_shift_z_does_not_match_the_tmux_prefix_rule() {
        let actions = AutomationRules::default().actions_for_key_down(
            &keystroke(
                "z",
                Modifiers {
                    control: true,
                    shift: true,
                    ..Modifiers::none()
                },
            ),
            false,
        );

        assert!(actions.is_empty());
    }

    #[test]
    fn repeated_ctrl_z_does_not_reselect_the_input_source() {
        let actions = AutomationRules::default().actions_for_key_down(
            &keystroke(
                "z",
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
            ),
            true,
        );

        assert!(actions.is_empty());
    }
}
