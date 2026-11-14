//! Pure text edits that switch off the plugins flazsh replaces. Line endings and
//! every untouched byte are preserved; the original is restored from a backup.
use flazsh_cutover::detect::REPLACED_BY_FLAZSH;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub text: String,
    /// 1-based lines changed.
    pub changed: Vec<usize>,
    /// 1-based lines that name a replaced plugin but sit inside a multi-line
    /// statement, where a mechanical edit could break the syntax.
    pub manual: Vec<usize>,
}

const MARK: &str = "flazsh-retired:";

fn names_replaced(text: &str) -> bool {
    REPLACED_BY_FLAZSH.iter().any(|name| text.contains(name))
}

/// Drop replaced plugin names from one line of a `plugins=( ... )` array.
fn filter_array_line(body: &str) -> String {
    let (code, comment) = match body.find(" #") {
        Some(at) => body.split_at(at),
        None => (body, ""),
    };
    let kept: Vec<String> = code
        .split(' ')
        .map(|segment| {
            let head = segment.len() - segment.trim_start_matches(['(']).len();
            let (head, rest) = segment.split_at(head);
            let (head, rest) = match rest.strip_prefix("plugins=(") {
                Some(after) => (format!("{head}plugins=("), after),
                None => (head.to_owned(), rest),
            };
            let core = rest.trim_end_matches(')');
            let tail = &rest[core.len()..];
            if REPLACED_BY_FLAZSH.contains(&core) {
                format!("{head}{tail}")
            } else {
                segment.to_owned()
            }
        })
        .collect();
    format!("{}{comment}", kept.join(" "))
}

/// Switch off replaced plugins in `text`. `shell` selects the comment form:
/// a `:` no-op keeps `if`/`then` blocks valid; plugin lists use a plain `#`.
pub fn retire(text: &str, shell: bool) -> Edit {
    let mut edit = Edit::default();
    let (mut in_array, mut continued) = (false, false);
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let trimmed = body.trim_start();
        let ends_open = body.trim_end().ends_with('\\');
        if shell && !in_array && trimmed.starts_with("plugins=(") {
            in_array = true;
        }
        let mut out = body.to_owned();
        if in_array {
            let filtered = filter_array_line(body);
            if filtered != body {
                edit.changed.push(index + 1);
            }
            out = filtered;
            in_array = !body.split(" #").next().unwrap_or("").contains(')');
        } else if !trimmed.starts_with('#') && names_replaced(body) {
            if continued || ends_open {
                edit.manual.push(index + 1);
            } else {
                out = format!("{}# {MARK} {body}", if shell { ": " } else { "" });
                edit.changed.push(index + 1);
            }
        }
        continued = ends_open;
        edit.text.push_str(&out);
        edit.text.push_str(newline);
    }
    edit
}
