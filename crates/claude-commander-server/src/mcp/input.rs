//! The MCP `create_session` tool's own rules for what a caller gives it: the
//! launch prompt and the session title.
//!
//! MCP input policy, not a wire contract: no route or client applies them,
//! so they live here rather than in `claude_commander_protocol`. The prompt
//! builds on the protocol's message rules
//! ([`normalize_message`]), which the message route and the remote client
//! share.

use claude_commander_protocol::message::{
    MessageRejection, directional, directional_formatting, normalize_message,
};

/// The longest session title [`normalize_title`] accepts, in characters: a
/// title is a label read in a list and aloud, not a description.
pub const MAX_TITLE_CHARS: usize = 100;

/// Why a launch prompt was refused. Its `Display` is a sentence to say back
/// to the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptRejection {
    /// It breaks a message rule ([`normalize_message`]).
    Message(MessageRejection),
    /// It starts with `-`, which the agent could read as a command-line
    /// option.
    LeadingDash,
}

impl std::fmt::Display for PromptRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(rejection) => rejection.fmt(f),
            Self::LeadingDash => f.write_str(
                "The prompt starts with \"-\", which the agent could read as a command-line option. Reword it so it starts with a word.",
            ),
        }
    }
}

/// Why a session title was refused. Its `Display` is a sentence to say back
/// to the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleRejection {
    /// Nothing but whitespace.
    Empty,
    /// Over [`MAX_TITLE_CHARS`]; `chars` is how long it was.
    TooLong { chars: usize },
    /// Any control character, a newline included: a title is one line.
    ControlCharacter,
    /// See [`MessageRejection::DirectionalFormatting`].
    DirectionalFormatting { code: u32 },
}

impl std::fmt::Display for TitleRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("The title is empty."),
            Self::TooLong { chars } => write!(
                f,
                "The title is too long ({chars} characters; the limit is {MAX_TITLE_CHARS})."
            ),
            Self::ControlCharacter => f.write_str(
                "The title contains a control character or line break. Use one line of plain text.",
            ),
            Self::DirectionalFormatting { code } => write!(f, "The title {}", directional(*code)),
        }
    }
}

/// The launch prompt to use for `raw` (`create_session`'s initial prompt), or
/// why it is refused: [`normalize_message`]'s rules, and not starting with
/// `-`.
///
/// The launch line already puts `--` before the prompt, so no supported
/// agent reads it as an option; this is the second guard. It is not a
/// message rule because a message is typed into a running agent's composer,
/// where "- item one" is just text.
pub fn normalize_prompt(raw: &str) -> Result<String, PromptRejection> {
    let text = normalize_message(raw).map_err(PromptRejection::Message)?;
    if text.starts_with('-') {
        return Err(PromptRejection::LeadingDash);
    }
    Ok(text)
}

/// The session title to use for `raw`, trimmed, or why it is refused.
pub fn normalize_title(raw: &str) -> Result<String, TitleRejection> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(TitleRejection::Empty);
    }
    if text.chars().any(char::is_control) {
        return Err(TitleRejection::ControlCharacter);
    }
    if let Some(c) = directional_formatting(text) {
        return Err(TitleRejection::DirectionalFormatting { code: c as u32 });
    }
    let chars = text.chars().count();
    if chars > MAX_TITLE_CHARS {
        return Err(TitleRejection::TooLong { chars });
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launch prompt is a command-line argument, so one starting with `-`
    /// is refused as one an agent could read as an option. A message is typed
    /// into a running agent's composer, where a leading dash is just text.
    #[test]
    fn a_prompt_may_not_start_with_a_dash() {
        for raw in ["--dangerously-skip-permissions", "  -p hi", "-"] {
            assert_eq!(
                normalize_prompt(raw),
                Err(PromptRejection::LeadingDash),
                "{raw:?}"
            );
        }
        assert_eq!(normalize_message("- item one").unwrap(), "- item one");
        assert_eq!(
            normalize_prompt("fix it:\n- a\n- b").unwrap(),
            "fix it:\n- a\n- b"
        );
        assert_eq!(
            normalize_prompt("/clear"),
            Err(PromptRejection::Message(MessageRejection::InputMode {
                prefix: '/'
            }))
        );
        assert!(
            PromptRejection::LeadingDash
                .to_string()
                .contains("command-line option")
        );
        // A message rule's refusal reads as the message rule's.
        assert_eq!(
            PromptRejection::Message(MessageRejection::Empty).to_string(),
            MessageRejection::Empty.to_string()
        );
    }

    #[test]
    fn a_plain_title_passes_trimmed() {
        assert_eq!(normalize_title("  Login fix ").unwrap(), "Login fix");
    }

    /// A title is one line of display text: no control character at all (a
    /// newline included), no bidi control, and at most [`MAX_TITLE_CHARS`].
    #[test]
    fn titles_refuse_controls_bidi_and_length() {
        for raw in ["two\nlines", "tab\there", "bell\x07", "esc\x1b[2J"] {
            assert_eq!(
                normalize_title(raw),
                Err(TitleRejection::ControlCharacter),
                "{raw:?}"
            );
        }
        assert_eq!(
            normalize_title("evil\u{202E}txt.exe"),
            Err(TitleRejection::DirectionalFormatting { code: 0x202E })
        );
        assert_eq!(normalize_title("   "), Err(TitleRejection::Empty));
        let at_cap = "é".repeat(MAX_TITLE_CHARS);
        assert_eq!(normalize_title(&at_cap).unwrap(), at_cap);
        let over = "a".repeat(MAX_TITLE_CHARS + 1);
        assert_eq!(
            normalize_title(&over),
            Err(TitleRejection::TooLong {
                chars: MAX_TITLE_CHARS + 1
            })
        );
        assert!(
            TitleRejection::TooLong { chars: 150 }
                .to_string()
                .contains("150 characters; the limit is 100"),
        );
    }
}
