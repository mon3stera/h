use serde::{Serialize, Serializer};

use crate::config::ReasoningEffort;

/// A command entered through the prompt box instead of sent to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Clear,
    Compact,
    Dream,
    Effort(ReasoningEffort),
    Fork,
}

/// An entry in the interactive slash-command completion menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandChoice {
    /// Text inserted into the prompt box when completed.
    pub text: &'static str,
    /// Display label in the menu.
    pub label: &'static str,
    /// Short description shown next to the label.
    pub description: &'static str,
    /// `Some` when selecting this entry can submit a command directly; `None`
    /// when selecting it should complete `text` to prompt for an argument.
    pub command: Option<Command>,
}

const TOP_LEVEL_CHOICES: [CommandChoice; 6] = [
    CommandChoice {
        text: "/clear",
        label: "/clear",
        description: "start a new session",
        command: Some(Command::Clear),
    },
    CommandChoice {
        text: "/compact",
        label: "/compact",
        description: "compact this session",
        command: Some(Command::Compact),
    },
    CommandChoice {
        text: "/dream",
        label: "/dream",
        description: "verify and promote session facts",
        command: Some(Command::Dream),
    },
    CommandChoice {
        text: "/effort ",
        label: "/effort",
        description: "change thinking effort",
        command: None,
    },
    CommandChoice {
        text: "/fork",
        label: "/fork",
        description: "branch this conversation",
        command: Some(Command::Fork),
    },
    CommandChoice {
        text: "/btw ",
        label: "/btw",
        description: "ask a side question in a tab",
        command: None,
    },
];

const EFFORT_CHOICES: [CommandChoice; 7] = [
    CommandChoice {
        text: "/effort none",
        label: "/effort none",
        description: ReasoningEffort::None.description(),
        command: Some(Command::Effort(ReasoningEffort::None)),
    },
    CommandChoice {
        text: "/effort minimal",
        label: "/effort minimal",
        description: ReasoningEffort::Minimal.description(),
        command: Some(Command::Effort(ReasoningEffort::Minimal)),
    },
    CommandChoice {
        text: "/effort low",
        label: "/effort low",
        description: ReasoningEffort::Low.description(),
        command: Some(Command::Effort(ReasoningEffort::Low)),
    },
    CommandChoice {
        text: "/effort medium",
        label: "/effort medium",
        description: ReasoningEffort::Medium.description(),
        command: Some(Command::Effort(ReasoningEffort::Medium)),
    },
    CommandChoice {
        text: "/effort high",
        label: "/effort high",
        description: ReasoningEffort::High.description(),
        command: Some(Command::Effort(ReasoningEffort::High)),
    },
    CommandChoice {
        text: "/effort xhigh",
        label: "/effort xhigh",
        description: ReasoningEffort::Xhigh.description(),
        command: Some(Command::Effort(ReasoningEffort::Xhigh)),
    },
    CommandChoice {
        text: "/effort max",
        label: "/effort max",
        description: ReasoningEffort::Max.description(),
        command: Some(Command::Effort(ReasoningEffort::Max)),
    },
];

impl Serialize for Command {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Clear => serializer.serialize_str("/clear"),
            Self::Compact => serializer.serialize_str("/compact"),
            Self::Dream => serializer.serialize_str("/dream"),
            Self::Fork => serializer.serialize_str("/fork"),
            Self::Effort(effort) => {
                serializer.serialize_str(&format!("/effort {}", effort.as_str()))
            }
        }
    }
}

impl Command {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Clear => "/clear",
            Self::Compact => "/compact",
            Self::Dream => "/dream",
            Self::Effort(_) => "/effort",
            Self::Fork => "/fork",
        }
    }

    pub fn matching(input: &str) -> Vec<CommandChoice> {
        if !input.starts_with('/') || input.contains('\n') || input.contains('\r') {
            return Vec::new();
        }

        if let Some(rest) = effort_argument_prefix(input) {
            if rest.chars().any(char::is_whitespace) {
                return Vec::new();
            }

            let prefix = rest.to_ascii_lowercase();
            return EFFORT_CHOICES
                .into_iter()
                .filter(|choice| {
                    choice
                        .command
                        .is_some_and(|command| matches!(command, Self::Effort(effort) if effort.as_str().starts_with(&prefix)))
                })
                .collect();
        }

        if input.chars().any(char::is_whitespace) {
            return Vec::new();
        }

        let prefix = input.to_ascii_lowercase();

        TOP_LEVEL_CHOICES
            .into_iter()
            .filter(|choice| choice.label.starts_with(&prefix))
            .collect()
    }

    pub fn parse(input: &str) -> Option<Self> {
        let mut parts = input.split_whitespace();
        let name = parts.next()?;

        if name.eq_ignore_ascii_case("/clear") {
            return parts.next().is_none().then_some(Self::Clear);
        }
        if name.eq_ignore_ascii_case("/compact") {
            return parts.next().is_none().then_some(Self::Compact);
        }
        if name.eq_ignore_ascii_case("/dream") {
            return parts.next().is_none().then_some(Self::Dream);
        }
        if name.eq_ignore_ascii_case("/fork") {
            return parts.next().is_none().then_some(Self::Fork);
        }
        if name.eq_ignore_ascii_case("/effort") {
            let level = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            return ReasoningEffort::parse(level).map(Self::Effort);
        }

        None
    }

    /// Returns a usage hint for known commands with missing or invalid arguments.
    pub fn usage_hint(input: &str) -> Option<&'static str> {
        let name = input.split_whitespace().next()?;
        if name.eq_ignore_ascii_case("/effort") && Self::parse(input).is_none() {
            return Some("Usage: /effort <none|minimal|low|medium|high|xhigh|max>");
        }
        if name.eq_ignore_ascii_case("/fork") && Self::parse(input).is_none() {
            return Some("Usage: /fork");
        }
        None
    }
}

/// The argument of a side question, including an empty argument for usage
/// handling. Unlike session commands, this is a standalone read-only job.
pub fn btw_argument(input: &str) -> Option<&str> {
    let input = input.trim();
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    input[..end]
        .eq_ignore_ascii_case("/btw")
        .then(|| input[end..].trim_start())
}

fn effort_argument_prefix(input: &str) -> Option<&str> {
    let prefix = input.get(..7)?;
    if !prefix.eq_ignore_ascii_case("/effort") {
        return None;
    }
    let after = &input[7..];
    let first = after.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    Some(after.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slash_lists_every_top_level_command() {
        let labels: Vec<_> = Command::matching("/")
            .into_iter()
            .map(|choice| choice.label)
            .collect();
        assert_eq!(
            labels,
            ["/clear", "/compact", "/dream", "/effort", "/fork", "/btw"]
        );
    }

    #[test]
    fn btw_recognizes_only_the_command_and_preserves_the_question() {
        assert_eq!(
            btw_argument(" /BTW  Why?\nExplain. "),
            Some("Why?\nExplain.")
        );
        assert_eq!(btw_argument("/btw"), Some(""));
        assert_eq!(btw_argument("/btw-extra"), None);
        assert_eq!(btw_argument("talk /btw"), None);
    }

    #[test]
    fn matching_uses_a_case_insensitive_prefix() {
        let matches = Command::matching("/CO");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, Some(Command::Compact));
    }

    #[test]
    fn effort_with_space_lists_and_filters_levels() {
        let all = Command::matching("/effort ");
        assert_eq!(all.len(), ReasoningEffort::ALL.len());
        assert_eq!(all[0].command, Some(Command::Effort(ReasoningEffort::None)));
        assert_eq!(all[6].command, Some(Command::Effort(ReasoningEffort::Max)));

        let filtered = Command::matching("/EFFORT h");
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0].command,
            Some(Command::Effort(ReasoningEffort::High))
        );
    }

    #[test]
    fn ordinary_and_multiline_input_have_no_matches() {
        assert!(Command::matching("compact").is_empty());
        assert!(Command::matching("/compact now").is_empty());
        assert!(Command::matching("/compact\nmore").is_empty());
        assert!(Command::matching("/effort high extra").is_empty());
        assert!(Command::matching("/effort\nhigh").is_empty());
    }

    #[test]
    fn parsing_requires_a_complete_command() {
        assert_eq!(Command::parse("/CLEAR"), Some(Command::Clear));
        assert_eq!(Command::parse("/FORK"), Some(Command::Fork));
        assert_eq!(Command::parse("/fork extra"), None);
        assert_eq!(Command::usage_hint("/fork extra"), Some("Usage: /fork"));
        assert_eq!(Command::parse("/cl"), None);
        assert_eq!(
            Command::parse("/effort HIGH"),
            Some(Command::Effort(ReasoningEffort::High))
        );
        assert_eq!(
            Command::parse("/effort   xhigh"),
            Some(Command::Effort(ReasoningEffort::Xhigh))
        );
        assert_eq!(Command::parse("/effort"), None);
        assert_eq!(Command::parse("/effort invalid"), None);
        assert_eq!(Command::parse("/effort high extra"), None);
    }

    #[test]
    fn usage_hint_flags_invalid_effort_arguments() {
        assert!(Command::usage_hint("/effort").is_some());
        assert!(Command::usage_hint("/effort bogus").is_some());
        assert!(Command::usage_hint("/effort high").is_none());
        assert!(Command::usage_hint("hello").is_none());
    }

    #[test]
    fn effort_command_serializes_with_level() {
        assert_eq!(
            serde_json::to_value(Command::Effort(ReasoningEffort::Medium)).unwrap(),
            serde_json::json!("/effort medium")
        );
    }
}
