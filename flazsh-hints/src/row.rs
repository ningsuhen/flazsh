//! The help row, as zsh prompt text: `help: <message>   Ctrl+Space apply | 1/3   source: <label>`.
//! Colors come from the terminal theme (docs/tui-style.md): bold blue `help:`,
//! faint key hint and label, nothing else painted.

const KEY: &str = "Ctrl+Space apply";
const GAP: &str = "   ";
/// Names the trailing label, so `rule` or `your history` does not read as a stray word.
const SOURCE: &str = "source: ";
const FAINT: &str = "%{\x1b[2m%}";
const PLAIN: &str = "%{\x1b[22m%}";
const NARROWEST: usize = 20;

/// Everything needed to render one hint row under the prompt.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    /// The help text after `help:`.
    pub message: &'a str,
    /// The source label, such as `your history`.
    pub label: &'a str,
    /// Name the apply key. Off for a text-only hint, and once the user knows it.
    pub key: bool,
    /// The candidate on show, from 1, of `count`.
    pub index: usize,
    /// Candidates in the hint.
    pub count: usize,
    /// Terminal width in columns the row must fit.
    pub columns: usize,
}

/// Prompt expansion reads `%`; nothing else in the text may reach the terminal raw.
fn escape(out: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '%' => out.push_str("%%"),
            control if control.is_control() => out.push('?'),
            other => out.push(other),
        }
    }
}

fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.into();
    }
    let mut short: String = text.chars().take(width.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// One line, never wider than the terminal: the key hint goes first, then the
/// `source:` word, then the message is cut. The label always stays.
pub fn render(row: &Row<'_>) -> String {
    let count = if row.count > 1 {
        format!("{}/{}", row.index, row.count)
    } else {
        String::new()
    };
    let keys = match (row.key, count.is_empty()) {
        (true, true) => KEY.to_owned(),
        (true, false) => format!("{KEY} | {count}"),
        (false, _) => count.clone(),
    };
    let columns = row.columns.max(NARROWEST);
    let width = |keys: &str, source: &str| {
        "help: ".len()
            + row.message.chars().count()
            + if keys.is_empty() {
                0
            } else {
                GAP.len() + keys.chars().count()
            }
            + GAP.len()
            + source.len()
            + row.label.chars().count()
    };
    let keys = if width(&keys, SOURCE) <= columns {
        keys
    } else {
        count
    };
    let source = if width(&keys, SOURCE) <= columns {
        SOURCE
    } else {
        ""
    };
    let room = columns.saturating_sub(width(&keys, source) - row.message.chars().count());
    let message = cut(row.message, room.max(8));

    let mut out = String::with_capacity(96 + message.len());
    out.push_str("%B%F{blue}help:%f%b ");
    escape(&mut out, &message);
    out.push_str(GAP);
    out.push_str(FAINT);
    if !keys.is_empty() {
        escape(&mut out, &keys);
        out.push_str(GAP);
    }
    out.push_str(source);
    escape(&mut out, row.label);
    out.push_str(PLAIN);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(message: &str) -> Row<'_> {
        Row {
            message,
            label: "your history",
            key: true,
            index: 1,
            count: 3,
            columns: 120,
        }
    }

    #[test]
    fn golden_rows() {
        let full = row("did you mean git status?");
        assert_eq!(
            render(&full),
            "%B%F{blue}help:%f%b did you mean git status?   %{\x1b[2m%}Ctrl+Space apply | 1/3   source: your history%{\x1b[22m%}"
        );
        assert_eq!(
            render(&Row { count: 1, label: "rule", ..full }),
            "%B%F{blue}help:%f%b did you mean git status?   %{\x1b[2m%}Ctrl+Space apply   source: rule%{\x1b[22m%}"
        );
        // After the fade the key words go; the count stays.
        assert_eq!(
            render(&Row { key: false, index: 2, ..full }),
            "%B%F{blue}help:%f%b did you mean git status?   %{\x1b[2m%}2/3   source: your history%{\x1b[22m%}"
        );
        // A text-only hint has nothing to apply.
        assert_eq!(
            render(&Row {
                key: false,
                count: 1,
                label: "files",
                ..row("did you mean rm -rf build?")
            }),
            "%B%F{blue}help:%f%b did you mean rm -rf build?   %{\x1b[2m%}source: files%{\x1b[22m%}"
        );
    }

    #[test]
    fn percent_and_control_bytes_never_reach_the_prompt_raw() {
        let rendered = render(&Row {
            count: 1,
            ..row("did you mean date +%s\x1b[31m?")
        });
        assert!(rendered.contains("date +%%s?[31m?"));
        assert_eq!(rendered.matches('\x1b').count(), 2);
    }

    #[test]
    fn a_narrow_terminal_drops_the_key_then_cuts_the_message() {
        let wide = row("did you mean git push --set-upstream origin fix?");
        let visible = |rendered: &str| {
            rendered
                .replace("%B%F{blue}", "")
                .replace("%f%b", "")
                .replace(FAINT, "")
                .replace(PLAIN, "")
                .chars()
                .count()
        };
        let medium = render(&Row {
            columns: 76,
            ..wide
        });
        assert!(!medium.contains(KEY) && medium.contains("1/3") && medium.contains("fix?"));
        assert!(visible(&medium) <= 76);
        // The source word goes before the message is cut.
        assert!(!medium.contains(SOURCE));
        assert!(render(&Row {
            columns: 84,
            ..wide
        })
        .contains("1/3   source: your history"));
        let narrow = render(&Row {
            columns: 40,
            ..wide
        });
        assert!(
            narrow.contains('…') && narrow.ends_with(&format!("{FAINT}1/3   your history{PLAIN}"))
        );
        assert!(visible(&narrow) <= 40);
        let tiny = render(&Row { columns: 1, ..wide });
        assert!(tiny.contains("help:") && tiny.contains("your history"));
    }
}
