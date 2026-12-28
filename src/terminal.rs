use std::borrow::Cow;
use std::env;
use std::io::{self, IsTerminal};

use anstyle::{AnsiColor, Style};
use terminal_size::{Height, Width, terminal_size_of};
use unicode_width::UnicodeWidthStr;

pub(crate) struct Terminal {
    pub(crate) out: Stream,
    pub(crate) err: Stream,
}

#[derive(Clone, Copy)]
pub(crate) struct Stream {
    pub(crate) rich: bool,
    pub(crate) color: bool,
    width: usize,
}

impl Terminal {
    pub(crate) fn new(no_color: bool) -> Self {
        let accessible = env::var_os("TRIX_ACCESSIBLE").is_some_and(|value| value == "1");
        let plain = accessible || env::var_os("TERM").is_some_and(|term| term == "dumb");
        let forced = if no_color || env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
            Some(false)
        } else {
            env::var_os("FORCE_COLOR").map(|value| value != "0")
        };
        let fallback = env::var("COLUMNS")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|width| *width > 0)
            .unwrap_or(80);
        let stream = |tty: bool, size: Option<(Width, Height)>| {
            let rich = tty && !plain;
            Stream {
                rich,
                color: forced.unwrap_or(rich),
                width: usize::from(match size {
                    Some((Width(width), _)) if width > 0 => width,
                    _ => fallback,
                }),
            }
        };
        let out = io::stdout();
        let err = io::stderr();
        Self {
            out: stream(out.is_terminal(), terminal_size_of(out)),
            err: stream(err.is_terminal(), terminal_size_of(err)),
        }
    }
}

impl Stream {
    fn gutter(&self) -> &'static str {
        if self.rich { "  " } else { "" }
    }

    fn style(&self, style: Style) -> Style {
        if self.color && self.rich {
            style
        } else {
            Style::new()
        }
    }

    pub(crate) fn row(&self, label: &str, value: &str) -> String {
        const LABEL_WIDTH: usize = 16;
        let label = sanitized(label);
        let value = sanitized(value);
        let gutter = self.gutter();
        let mut line = format!("{gutter}{label}");
        if !value.is_empty() {
            let padding = LABEL_WIDTH.saturating_sub(label.width());
            if padding == 0 || gutter.len() + LABEL_WIDTH + value.width() > self.width {
                line.push_str("\n    ");
            } else {
                line.extend(std::iter::repeat_n(' ', padding));
            }
            line.push_str(&value);
        }
        line
    }

    pub(crate) fn success(&self, verb: &str, value: &str) -> String {
        let verb = sanitized(verb);
        let value = sanitized(value);
        let green = self.style(AnsiColor::Green.on_default());
        let bold = self.style(Style::new().bold());
        let mark = if self.rich { "✓ " } else { "" };
        let mut line = format!("{green}{mark}{green:#}{bold}{verb}{bold:#}");
        if !value.is_empty() {
            if self.gutter().len() + verb.width() + 1 + value.width() > self.width {
                line.push('\n');
                line.push_str(self.gutter());
            } else {
                line.push(' ');
            }
            line.push_str(&value);
        }
        line
    }

    pub(crate) fn warning(&self, text: &str) -> String {
        self.notice("!", "Warning:", AnsiColor::Yellow, text)
    }

    pub(crate) fn error(&self, text: &str) -> String {
        self.notice("✗", "Error:", AnsiColor::Red, text)
    }

    fn notice(&self, glyph: &str, word: &str, color: AnsiColor, text: &str) -> String {
        let mark = if self.rich { glyph } else { word };
        // Forced color in plain presentation applies only to these two prefixes.
        let style = if self.color {
            color.on_default()
        } else {
            Style::new()
        };
        let prefix = format!("{style}{mark}{style:#} ");
        self.prose(prefix, mark.width() + 1, text)
    }

    pub(crate) fn prompt(&self, text: &str) -> String {
        let prefix = if self.rich { "? " } else { "" };
        self.prose(prefix.to_owned(), prefix.len(), text)
    }

    pub(crate) fn progress(&self, text: &str) -> String {
        self.prose(self.gutter().to_owned(), self.gutter().len(), text)
    }

    fn prose(&self, mut line: String, mut column: usize, text: &str) -> String {
        let text = sanitized(text);
        let mut space = false;
        for word in text.split_whitespace() {
            let width = word.width();
            if column + usize::from(space) + width > self.width && (space || column > 2) {
                if !space {
                    line.pop();
                }
                line.push('\n');
                line.push_str(self.gutter());
                column = self.gutter().len();
            } else if space {
                line.push(' ');
                column += 1;
            }
            line.push_str(word);
            column += width;
            space = true;
        }
        line
    }

    pub(crate) fn command(&self, command: &str) -> String {
        let style = self.style(AnsiColor::Cyan.on_default());
        let command = sanitized(command);
        format!("    {style}{command}{style:#}")
    }

    pub(crate) fn heading(&self, text: &str) -> String {
        let style = self.style(AnsiColor::Magenta.on_default().bold());
        let text = sanitized(text);
        format!("{style}{text}{style:#}")
    }
}

pub(crate) fn clean(text: &str) -> String {
    sanitized(text).into_owned()
}

fn unsafe_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn sanitized(text: &str) -> Cow<'_, str> {
    let Some(start) = text.find(unsafe_char) else {
        return Cow::Borrowed(text);
    };
    let mut output = String::with_capacity(text.len());
    output.push_str(&text[..start]);
    let mut chars = text[start..].chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => skip_csi(&mut chars),
                Some(']' | 'P' | '^' | '_' | 'X') => skip_string(&mut chars),
                _ => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{9d}' | '\u{90}' | '\u{9e}' | '\u{9f}' | '\u{98}' => skip_string(&mut chars),
            '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => output.push(' '),
            ch if unsafe_char(ch) => {}
            ch => output.push(ch),
        }
    }
    Cow::Owned(output)
}

fn skip_csi(chars: &mut std::str::Chars<'_>) {
    chars.find(|ch| ('@'..='~').contains(ch));
}

fn skip_string(chars: &mut std::str::Chars<'_>) {
    let mut escaped = false;
    for ch in chars {
        if matches!(ch, '\x07' | '\u{9c}') || (escaped && ch == '\\') {
            break;
        }
        escaped = ch == '\x1b';
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NARROW: Stream = Stream {
        rich: true,
        color: false,
        width: 40,
    };

    #[test]
    fn rows_use_display_columns_and_keep_paths_intact() {
        let path = "/some directory/with a very long name";
        let wide = Stream {
            width: 80,
            ..NARROW
        };
        assert_eq!(wide.row("主机", path), format!("  主机            {path}"));
        assert_eq!(NARROW.row("主机", path), format!("  主机\n    {path}"));
        assert_eq!(
            NARROW.row("Host", "界界界界界界界界界界界"),
            "  Host            界界界界界界界界界界界"
        );
    }

    #[test]
    fn prose_wraps_but_commands_do_not() {
        assert_eq!(
            NARROW.warning("Review changes before continuing with activation."),
            "! Review changes before continuing with\n  activation."
        );
        let command = "trix switch --host example --source '/some directory'";
        assert_eq!(NARROW.command(command), format!("    {command}"));
        let plain = Stream {
            rich: false,
            ..NARROW
        };
        assert_eq!(plain.success("Updated", "host"), "Updated host");
        assert_eq!(plain.error("not found"), "Error: not found");
    }

    #[test]
    fn controls_cannot_restyle_or_replace_output() {
        assert_eq!(clean("\x1b[31mred\x1b[0m\rnext\x08\x7f"), "red next");
        assert_eq!(clean("\x1b]8;;url\x1b\\link\x1b]8;;\x07"), "link");
        assert_eq!(clean("a\u{9b}2Jb\u{9d}title\u{9c}c\u{202e}"), "abc");
        assert_eq!(NARROW.progress("safe\x1b]unfinished"), "  safe");
    }
}
