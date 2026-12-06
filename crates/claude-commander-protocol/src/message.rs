//! The rules for text a remote caller hands an agent on someone's behalf: a
//! message typed into a session (core's `CommanderService::send_message`,
//! `POST /api/sessions/{id}/message`). The MCP `create_session` tool holds
//! its launch prompt to the same rules, and adds its own (the server's
//! `mcp::input`).
//!
//! A wire contract, so it lives here: the server enforces it, and a remote
//! client checks it before sending, with one definition between them (the
//! precedent is [`crate::paste`]).
//!
//! The message is text, never keystrokes: a control character (an escape, a
//! Ctrl-C, a backspace) would let the sender drive the agent's TUI rather than
//! talk to it, so one is refused. Newlines and tabs are text, and survive —
//! delivery types a multi-line message as one bracketed paste, so a newline
//! inside it is a line break rather than an early submit.
//!
//! Nor may it switch the agent's input mode. In Claude Code a prompt starting
//! with `!` runs the rest as a shell command (bash mode, with no permission
//! prompt) and one starting with `/` runs a slash command, so a message whose
//! first character is either is refused. Only the first line counts: a
//! multi-line message is only ever delivered as one bracketed paste, and a
//! pane that has not asked for bracketed paste is refused one (core's
//! `SessionError::PasteNotAccepted`), so a later line never reaches the agent
//! as an input of its own — and a line that is just `/etc/hosts` is text. A
//! line starting with an invisible character (a byte-order mark, a zero-width
//! space), which trimming would leave in front of a `!`, is refused on any
//! line. A bare number is still a message, so a pending numbered prompt can
//! be answered.
//!
//! Finally, the characters that make text display differently from how it
//! reads are refused: the bidi embeddings, overrides and isolates
//! (U+202A–U+202E, U+2066–U+2069), which can make a shown message say
//! something other than what the agent receives, and U+2028/U+2029, which are
//! line breaks to some readers and not to others. Other format characters,
//! the zero-width joiner among them, stay: emoji are built from them.

/// The longest message accepted, in characters.
///
/// Generous for anything spoken or typed as an instruction, and small enough
/// that the message fits in one tmux command: tmux sends a command's arguments
/// to its server as a single imsg, capped at `MAX_IMSGSIZE` (16384 bytes,
/// tmux 3.7c `tmux.h`), and 2000 characters is at most 8000 bytes of UTF-8.
pub const MAX_MESSAGE_CHARS: usize = 2000;

/// Why a message was refused. Its `Display` is a sentence to say back to the
/// sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRejection {
    /// Nothing but whitespace.
    Empty,
    /// Over [`MAX_MESSAGE_CHARS`]; `chars` is how long it was.
    TooLong { chars: usize },
    /// A control character other than newline or tab.
    ControlCharacter,
    /// The message starts with `!` (a shell command in Claude Code) or `/` (a
    /// slash command); `prefix` is which.
    InputMode { prefix: char },
    /// A line starts with an invisible character (see [`is_invisible`]);
    /// `code` is its code point, and `line` which line (from 1).
    InvisibleStart { code: u32, line: usize },
    /// A bidi control or Unicode line/paragraph separator; `code` is the first
    /// one's code point.
    DirectionalFormatting { code: u32 },
}

impl std::fmt::Display for MessageRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("The message is empty."),
            Self::TooLong { chars } => write!(
                f,
                "The message is too long ({chars} characters; the limit is {MAX_MESSAGE_CHARS})."
            ),
            Self::ControlCharacter => f.write_str(
                "The message contains a control character. Send plain text: newlines and tabs are fine, key presses are not.",
            ),
            Self::InputMode { prefix } => {
                let what = if *prefix == '!' {
                    "a shell command"
                } else {
                    "a slash command"
                };
                write!(
                    f,
                    "The message starts with \"{prefix}\", which the agent would run as {what}. Reword it so it starts with a word."
                )
            }
            Self::InvisibleStart { code, line } => write!(
                f,
                "{} with U+{code:04X}, an invisible character. Send it without one.",
                line_starts(*line)
            ),
            Self::DirectionalFormatting { code } => write!(f, "The message {}", directional(*code)),
        }
    }
}

impl std::error::Error for MessageRejection {}

/// "The message starts", or for a later line "Line 3 of the message starts".
fn line_starts(line: usize) -> String {
    if line <= 1 {
        "The message starts".to_string()
    } else {
        format!("Line {line} of the message starts")
    }
}

/// The rest of the sentence refusing the character `code` (one
/// [`directional_formatting`] found), after "The message" — or "The title",
/// for a caller's own text rules.
pub fn directional(code: u32) -> String {
    format!(
        "contains U+{code:04X}, an invisible character that changes how text is displayed. Send it without one."
    )
}

/// The first bidi embedding, override or isolate, or Unicode line or
/// paragraph separator, in `text`. Public so a caller's own text rules (the
/// MCP session title) refuse the same set.
pub fn directional_formatting(text: &str) -> Option<char> {
    text.chars().find(|c| {
        matches!(
            c,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}'
        )
    })
}

/// Whether `c` is invisible: a default-ignorable code point (Unicode's
/// `Default_Ignorable_Code_Point` property, `DerivedCoreProperties.txt`: the
/// soft hyphen, zero-width space and joiners, word joiner, variation
/// selectors, the byte-order mark, tag characters, …) or one of the other
/// format (`Cf`) characters, such as the Arabic number signs. Trimming leaves
/// these in place — none is whitespace — so one at the start of a line would
/// hide what follows it from the `!`/`/` rule.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
            // Format characters that are not default-ignorable.
            | '\u{0600}'..='\u{0605}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
    )
}

/// The text to type for `raw`, or why it is refused.
///
/// Line endings are normalised to `\n` (a `\r` is Enter to a terminal, and
/// would submit half the message), and surrounding whitespace is trimmed, so
/// a trailing newline does not add a blank line before the submit.
pub fn normalize_message(raw: &str) -> Result<String, MessageRejection> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    if text.is_empty() {
        return Err(MessageRejection::Empty);
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(MessageRejection::ControlCharacter);
    }
    if let Some(c) = directional_formatting(text) {
        return Err(MessageRejection::DirectionalFormatting { code: c as u32 });
    }
    for (i, line) in text.lines().enumerate() {
        if let Some(first) = line.trim_start().chars().next()
            && is_invisible(first)
        {
            return Err(MessageRejection::InvisibleStart {
                code: first as u32,
                line: i + 1,
            });
        }
    }
    // Only the first line: a multi-line message is delivered as one bracketed
    // paste, so a later line is never an input of its own.
    if let Some(prefix @ ('!' | '/')) = text.chars().next() {
        return Err(MessageRejection::InputMode { prefix });
    }
    let chars = text.chars().count();
    if chars > MAX_MESSAGE_CHARS {
        return Err(MessageRejection::TooLong { chars });
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_passes_trimmed() {
        assert_eq!(
            normalize_message("  check on the hung tmux \n").unwrap(),
            "check on the hung tmux"
        );
    }

    #[test]
    fn line_endings_become_newlines_and_survive() {
        assert_eq!(
            normalize_message("one\r\ntwo\rthree\n\tfour").unwrap(),
            "one\ntwo\nthree\n\tfour"
        );
    }

    #[test]
    fn empty_and_blank_messages_are_refused() {
        for raw in ["", "   ", "\n\r\n\t"] {
            assert_eq!(
                normalize_message(raw),
                Err(MessageRejection::Empty),
                "{raw:?}"
            );
        }
    }

    /// Escape sequences, Ctrl-C, backspace, DEL and C1 controls are key
    /// presses, not text.
    #[test]
    fn control_characters_are_refused() {
        for raw in ["stop\x03", "\x1b[A up", "oops\x08", "del\x7f", "c1\u{9b}2J"] {
            assert_eq!(
                normalize_message(raw),
                Err(MessageRejection::ControlCharacter),
                "{raw:?}"
            );
        }
    }

    /// `!` runs a shell command in Claude Code (bash mode, no permission
    /// prompt) and `/` a slash command, so a message may not start with
    /// either — after trimming, which is what the agent would see first.
    #[test]
    fn a_leading_bang_or_slash_is_refused() {
        for (raw, prefix) in [
            ("!rm -rf target", '!'),
            ("  \n!ls", '!'),
            ("/compact", '/'),
            (" /clear now", '/'),
        ] {
            assert_eq!(
                normalize_message(raw),
                Err(MessageRejection::InputMode { prefix }),
                "{raw:?}"
            );
        }
        let bang = MessageRejection::InputMode { prefix: '!' }.to_string();
        assert!(bang.contains("shell command"), "{bang}");
        assert!(bang.starts_with("The message starts with"), "{bang}");
        let slash = MessageRejection::InputMode { prefix: '/' }.to_string();
        assert!(slash.contains("slash command"), "{slash}");
    }

    /// Only the first line can switch the input mode: a multi-line message is
    /// only ever delivered as one bracketed paste (a pane that takes none is
    /// refused), so a later line never reaches the agent as an input of its
    /// own, and one that is just a path or a slash is text.
    #[test]
    fn a_bang_or_slash_starting_a_later_line_passes() {
        for raw in [
            "look at this\n!rm -rf target",
            "one\ntwo\n  /clear",
            "edit\n/etc/hosts",
            "a\n\t!ls",
        ] {
            assert_eq!(normalize_message(raw).unwrap(), raw);
        }
        assert_eq!(
            normalize_message("/etc/hosts\nis wrong"),
            Err(MessageRejection::InputMode { prefix: '/' })
        );
    }

    /// Trimming leaves an invisible character in place (U+FEFF and U+200B are
    /// not whitespace), so `"\u{FEFF}!ls"` would otherwise pass the `!` rule
    /// with a `!` that is, to anything that drops the invisible character,
    /// first. One starting any line is refused; inside a line it is text.
    #[test]
    fn an_invisible_character_starting_a_line_is_refused() {
        for (raw, code, line) in [
            ("\u{FEFF}!ls", 0xFEFF, 1),
            ("  \u{200B}/compact", 0x200B, 1),
            ("\u{200D}hello", 0x200D, 1),
            ("\u{2060}x", 0x2060, 1),
            ("\u{00AD}x", 0xAD, 1),
            ("\u{E0020}x", 0xE0020, 1),
            ("fine\n\u{FEFF}!ls", 0xFEFF, 2),
        ] {
            assert_eq!(
                normalize_message(raw),
                Err(MessageRejection::InvisibleStart { code, line }),
                "{raw:?}"
            );
        }
        assert_eq!(normalize_message("a\u{200B}b").unwrap(), "a\u{200B}b");
        let said = MessageRejection::InvisibleStart {
            code: 0xFEFF,
            line: 1,
        }
        .to_string();
        assert!(said.contains("U+FEFF"), "{said}");
    }

    /// Only a line's first character counts: `!` or `/` later in a line is
    /// ordinary text, and a bare number still answers a pending prompt.
    #[test]
    fn bang_slash_and_digits_elsewhere_pass() {
        for raw in ["1", "2", "use the /tmp dir", "wow!", "a/b", "don't! /stop"] {
            assert_eq!(normalize_message(raw).unwrap(), raw);
        }
    }

    /// Bidi overrides and isolates reorder what is displayed without changing
    /// what is read, and U+2028/U+2029 are line breaks to some readers and not
    /// others; all are refused. A ZWJ, which emoji need, is left alone.
    #[test]
    fn bidi_controls_and_unicode_line_separators_are_refused() {
        for c in ('\u{202A}'..='\u{202E}')
            .chain('\u{2066}'..='\u{2069}')
            .chain(['\u{2028}', '\u{2029}'])
        {
            let raw = format!("fix {c}the bug");
            assert_eq!(
                normalize_message(&raw),
                Err(MessageRejection::DirectionalFormatting { code: c as u32 }),
                "U+{:04X}",
                c as u32
            );
        }
        let family = "the \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} emoji";
        assert_eq!(normalize_message(family).unwrap(), family);
        assert!(
            MessageRejection::DirectionalFormatting { code: 0x202E }
                .to_string()
                .contains("U+202E"),
        );
    }

    /// The cap counts characters, not bytes, so non-ASCII text gets the same
    /// allowance.
    #[test]
    fn the_length_cap_counts_characters() {
        let at_cap = "é".repeat(MAX_MESSAGE_CHARS);
        assert_eq!(normalize_message(&at_cap).unwrap(), at_cap);
        let over = "a".repeat(MAX_MESSAGE_CHARS + 1);
        assert_eq!(
            normalize_message(&over),
            Err(MessageRejection::TooLong {
                chars: MAX_MESSAGE_CHARS + 1
            })
        );
        assert!(
            MessageRejection::TooLong { chars: 2500 }
                .to_string()
                .contains("2500 characters; the limit is 2000"),
        );
    }
}
