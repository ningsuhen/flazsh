//! Byte-level helpers: tokens, typo distance, the closest names, safe text.

/// A whitespace-separated word and where it starts in the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    /// The word's bytes.
    pub text: &'a [u8],
    /// Byte offset of the word in the command.
    pub start: usize,
}

/// Split a command into whitespace-separated words.
pub fn tokens(command: &[u8]) -> impl Iterator<Item = Token<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        while at < command.len() && command[at].is_ascii_whitespace() {
            at += 1;
        }
        let start = at;
        while at < command.len() && !command[at].is_ascii_whitespace() {
            at += 1;
        }
        (start < at).then(|| Token {
            text: &command[start..at],
            start,
        })
    })
}

/// The command without leading and trailing ASCII whitespace.
pub fn trim(command: &[u8]) -> &[u8] {
    command.trim_ascii()
}

/// One plain command: no pipeline, list, substitution or leading assignment, so
/// its first word is the program and a single word can be replaced in place.
pub fn simple(command: &[u8]) -> bool {
    let Some(first) = tokens(command).next() else {
        return false;
    };
    !first.text.contains(&b'=')
        && !matches!(first.text[0], b'(' | b'{' | b'!' | b'#' | b'"' | b'\'')
        && !command
            .iter()
            .any(|byte| matches!(byte, b'|' | b';' | b'&' | b'`' | b'\n'))
        && memmem(command, b"$(").is_none()
}

/// A precommand: what it takes before the command it runs. See the wrapper table in
/// the failure-hints notes (`wrappers.md`); the module gate reads the same rule.
struct Wrapper {
    name: &'static str,
    /// Short options that take a value (the next word, or attached to the cluster).
    value_short: &'static [u8],
    flag_short: &'static [u8],
    value_long: &'static [&'static str],
    flag_long: &'static [&'static str],
    /// Words between its options and the command (`timeout`'s duration).
    positionals: usize,
    /// `nice -5`.
    number: bool,
}

const fn wrapper(name: &'static str) -> Wrapper {
    Wrapper {
        name,
        value_short: b"",
        flag_short: b"",
        value_long: &[],
        flag_long: &[],
        positionals: 0,
        number: false,
    }
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        value_short: b"ughpCDrtUT",
        flag_short: b"EHnSbiskKAPBN",
        value_long: &[
            "user",
            "group",
            "host",
            "prompt",
            "close-from",
            "chdir",
            "role",
            "type",
            "other-user",
            "command-timeout",
        ],
        flag_long: &[
            "preserve-env",
            "login",
            "shell",
            "non-interactive",
            "stdin",
            "background",
            "askpass",
            "set-home",
        ],
        ..wrapper("sudo")
    },
    Wrapper {
        value_short: b"uC",
        flag_short: b"nsL",
        ..wrapper("doas")
    },
    Wrapper {
        value_short: b"uC",
        flag_short: b"i0v",
        value_long: &["unset", "chdir"],
        flag_long: &["ignore-environment", "null", "debug"],
        ..wrapper("env")
    },
    Wrapper {
        value_short: b"n",
        value_long: &["adjustment"],
        number: true,
        ..wrapper("nice")
    },
    Wrapper {
        value_short: b"sk",
        flag_short: b"v",
        value_long: &["signal", "kill-after"],
        flag_long: &["preserve-status", "foreground", "verbose"],
        positionals: 1,
        ..wrapper("timeout")
    },
    Wrapper {
        flag_short: b"p",
        ..wrapper("time")
    },
    Wrapper {
        value_short: b"a",
        flag_short: b"cl",
        ..wrapper("exec")
    },
    wrapper("command"),
    wrapper("builtin"),
    wrapper("noglob"),
    wrapper("nocorrect"),
    wrapper("nohup"),
    wrapper("-"),
];

/// A wrapper may hide another one this deep, no more.
const MAX_WRAPPERS: usize = 4;

fn assignment(word: &[u8]) -> bool {
    word.iter()
        .position(|byte| *byte == b'=')
        .is_some_and(|at| {
            at > 0
                && (word[0].is_ascii_alphabetic() || word[0] == b'_')
                && word[..at]
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        })
}

/// The word after a wrapper's options and positionals: the command it runs, or
/// `None` when the rule says to judge nothing (an option the table lacks, a cluster
/// whose value is not first, nothing after the wrapper).
fn after_options<'a>(
    wrapper: &Wrapper,
    words: &mut impl Iterator<Item = Token<'a>>,
) -> Option<Token<'a>> {
    let (mut positionals, mut ended) = (wrapper.positionals, false);
    loop {
        let word = words.next()?;
        let text = word.text;
        if !ended && text == b"--" {
            ended = true;
        } else if !ended && text.len() > 1 && text[0] == b'-' {
            if text[1] == b'-' {
                let (name, attached) = match text[2..].iter().position(|byte| *byte == b'=') {
                    Some(at) => (&text[2..2 + at], true),
                    None => (&text[2..], false),
                };
                let listed = |list: &[&str]| list.iter().any(|item| item.as_bytes() == name);
                if listed(wrapper.value_long) {
                    if !attached {
                        words.next()?;
                    }
                } else if !listed(wrapper.flag_long) || (attached && name != b"preserve-env") {
                    return None;
                }
            } else {
                for (at, option) in text[1..].iter().enumerate() {
                    if wrapper.value_short.contains(option) {
                        if at > 0 {
                            return None;
                        }
                        if text.len() == 2 {
                            words.next()?;
                        }
                        break;
                    } else if wrapper.number && text[1..].iter().all(u8::is_ascii_digit) {
                        break;
                    } else if !wrapper.flag_short.contains(option) {
                        return None;
                    }
                }
            }
        } else if positionals > 0 {
            positionals -= 1;
        } else {
            return Some(word);
        }
    }
}

/// A program a wrapper runs is a plain name or path: no expansion, no quote.
fn plain_program(word: &[u8]) -> bool {
    !word.is_empty()
        && !matches!(word[0], b'(' | b'{' | b'!' | b'#')
        && !word
            .iter()
            .any(|byte| matches!(byte, b'$' | b'`' | b'*' | b'?' | b'[' | b'"' | b'\''))
}

/// The program a command really runs, past assignments and precommands (`sudo -u root
/// gti` runs `gti`), as its word with its offset. The words after it are its
/// arguments. A command with no wrapper runs its first word. `None` when nothing can
/// be judged: an option the table lacks, no command after a wrapper, an expansion.
pub fn real_program<'a>(words: impl Iterator<Item = Token<'a>>) -> Option<Token<'a>> {
    real_program_via(words).map(|(program, _)| program)
}

/// These precommands `exec` a file: they cannot run an alias, a function or a builtin.
/// (`command`, `builtin`, `noglob`, `nocorrect`, `time` and `-` are zsh's own.)
const EXECS: &[&str] = &["sudo", "doas", "env", "nice", "timeout", "nohup", "exec"];

/// `real_program`, and whether it runs through a precommand that only runs files.
pub fn real_program_via<'a>(
    mut words: impl Iterator<Item = Token<'a>>,
) -> Option<(Token<'a>, bool)> {
    let mut word = words.next()?;
    let (mut indirect, mut wrappers, mut files_only) = (false, 0, false);
    loop {
        while assignment(word.text) {
            indirect = true;
            word = words.next()?;
        }
        let Some(wrapper) = WRAPPERS
            .iter()
            .find(|wrapper| wrapper.name.as_bytes() == word.text)
        else {
            return (!indirect || plain_program(word.text)).then_some((word, files_only));
        };
        files_only |= EXECS.iter().any(|name| name.as_bytes() == word.text);
        wrappers += 1;
        if wrappers > MAX_WRAPPERS {
            return None;
        }
        indirect = true;
        word = after_options(wrapper, &mut words)?;
    }
}

/// `real_program` of a part's words: its index among them.
pub fn program_at(words: &[Token<'_>]) -> Option<usize> {
    let found = real_program(words.iter().copied())?;
    words.iter().position(|word| word.start == found.start)
}

/// A word the filesystem and git rungs may read as a literal name.
pub fn literal(word: &[u8]) -> bool {
    !word.is_empty()
        && word[0] != b'-'
        && word.iter().all(|byte| {
            !byte.is_ascii_control()
                && !matches!(
                    byte,
                    b'\''
                        | b'"'
                        | b'\\'
                        | b'$'
                        | b'*'
                        | b'?'
                        | b'['
                        | b']'
                        | b'{'
                        | b'}'
                        | b'~'
                        | b'<'
                        | b'>'
                        | b'='
                )
        })
}

/// What joins a part of a list to its neighbour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    /// No neighbour: the start or end of the command.
    Edge,
    /// `&&` or `;`: the next part runs after this one.
    Then,
    /// `||`: the next part runs only if this one failed.
    Or,
    /// `|`: this part's status is not `$?`, unless it is the last.
    Pipe,
}

/// One command of a list (`a && b ; c | d`): its bytes in the whole command, and
/// how it joins the part before and the part after.
#[derive(Debug, Clone, Copy)]
pub struct Part {
    /// Byte offset where the part starts in the whole command.
    pub from: usize,
    /// Byte offset just past the part's end.
    pub to: usize,
    /// How the part joins the one before it.
    pub before: Join,
    /// How the part joins the one after it.
    pub after: Join,
}

impl Part {
    /// Its words, with offsets in the whole command so one can be spliced in place.
    pub fn words<'c>(&self, command: &'c [u8]) -> Vec<Token<'c>> {
        tokens(&command[self.from..self.to])
            .map(|word| Token {
                text: word.text,
                start: self.from + word.start,
            })
            .collect()
    }

    /// Only a part whose status can be the list's answers: not the head of a
    /// pipe, and not either side of `||`.
    pub fn answers(&self) -> bool {
        matches!(self.after, Join::Edge | Join::Then) && self.before != Join::Or
    }
}

/// The parts of a list. A command with no operator has one part.
pub fn parts(command: &[u8]) -> Vec<Part> {
    let mut found = Vec::new();
    let (mut start, mut at, mut before) = (0, 0, Join::Edge);
    while at < command.len() {
        let (width, join) = match &command[at..] {
            [b'&', b'&', ..] => (2, Join::Then),
            [b';', ..] => (1, Join::Then),
            [b'|', b'|', ..] => (2, Join::Or),
            [b'|', ..] => (1, Join::Pipe),
            _ => {
                at += 1;
                continue;
            }
        };
        found.push(Part {
            from: start,
            to: at,
            before,
            after: join,
        });
        at += width;
        start = at;
        before = join;
    }
    found.push(Part {
        from: start,
        to: command.len(),
        before,
        after: Join::Edge,
    });
    found
}

/// A word the rewrite rung may learn: plain characters, which may be a flag
/// (leading dashes), but never a quote, `$`, a glob or a redirect.
pub fn plain_word(word: &[u8]) -> bool {
    literal(
        word.strip_prefix(b"--")
            .or_else(|| word.strip_prefix(b"-"))
            .unwrap_or(word),
    ) && !word.is_empty()
}

/// Byte offset of the first occurrence of `needle` in `haystack`, if any.
pub fn memmem(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// `command` with the bytes of one token replaced.
pub fn splice(command: &[u8], token: Token<'_>, with: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(command.len() + with.len());
    out.extend_from_slice(&command[..token.start]);
    out.extend_from_slice(with);
    out.extend_from_slice(&command[token.start + token.text.len()..]);
    out
}

/// Words longer than this are never typo candidates.
pub const MAX_WORD: usize = 64;

/// How many edits still count as a typo of a word this long.
pub fn tolerance(length: usize) -> usize {
    match length {
        0..=1 => 0,
        2..=4 => 1,
        _ => 2,
    }
}

/// Optimal-string-alignment distance (a swap of neighbours is one edit), or
/// `None` once it must exceed `limit`. No allocation: rows live on the stack.
pub fn distance(a: &[u8], b: &[u8], limit: usize) -> Option<usize> {
    if a.len() > MAX_WORD || b.len() > MAX_WORD || a.len().abs_diff(b.len()) > limit {
        return None;
    }
    let mut rows = [[0u8; MAX_WORD + 1]; 3];
    for (column, cell) in rows[0].iter_mut().enumerate().take(b.len() + 1) {
        *cell = column as u8;
    }
    for i in 1..=a.len() {
        let (current, previous, before) = (i % 3, (i + 2) % 3, (i + 1) % 3);
        rows[current][0] = i as u8;
        let mut best = rows[current][0];
        for j in 1..=b.len() {
            let cost = u8::from(a[i - 1] != b[j - 1]);
            let mut value = (rows[previous][j] + 1)
                .min(rows[current][j - 1] + 1)
                .min(rows[previous][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = value.min(rows[before][j - 2] + 1);
            }
            rows[current][j] = value;
            best = best.min(value);
        }
        if best as usize > limit {
            return None;
        }
    }
    let found = rows[a.len() % 3][b.len()] as usize;
    (found <= limit).then_some(found)
}

/// The best few typo matches for a word: fewest edits first, then the heaviest.
#[derive(Debug)]
pub struct Closest<'a> {
    word: &'a [u8],
    limit: usize,
    best: Vec<(usize, u32, Vec<u8>)>,
}

/// Most typo candidates kept.
pub const MAX_CANDIDATES: usize = 3;

impl<'a> Closest<'a> {
    /// Start a search for names close to `word`; the edit tolerance follows the word's length.
    pub fn new(word: &'a [u8]) -> Self {
        Self {
            word,
            limit: tolerance(word.len()),
            best: Vec::with_capacity(MAX_CANDIDATES + 1),
        }
    }

    /// Offer a name; `weight` breaks ties (how often it worked).
    pub fn offer(&mut self, name: &[u8], weight: u32) {
        if self.limit == 0 || name == self.word {
            return;
        }
        let Some(edits) = distance(self.word, name, self.limit) else {
            return;
        };
        if let Some(seen) = self.best.iter_mut().find(|(_, _, old)| old == name) {
            seen.1 = seen.1.max(weight);
        } else {
            self.best.push((edits, weight, name.to_vec()));
        }
        self.best
            .sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        self.best.truncate(MAX_CANDIDATES);
    }

    /// Whether no name is close enough.
    pub fn is_empty(&self) -> bool {
        self.best.is_empty()
    }

    /// The one name that clearly is the word's typo, or nothing. It must be the
    /// only name at its distance or, where another is as close, use at least
    /// twice as often (and at least once) as that other one. A wrong hint is
    /// worse than none, so a tie is no answer.
    pub fn decisive(self) -> Option<Vec<u8>> {
        let mut best = self.best.into_iter();
        let (edits, weight, name) = best.next()?;
        match best.next() {
            Some((other_edits, other_weight, _))
                if other_edits == edits && (weight == 0 || weight < 2 * other_weight) =>
            {
                None
            }
            _ => Some(name),
        }
    }
}

/// Text as it may appear in a log line or a message: lossy UTF-8, one line.
pub fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_keep_their_offsets_and_splice_replaces_one() {
        let command = b"  git   stauts -s ";
        let all: Vec<_> = tokens(command).collect();
        assert_eq!(all.len(), 3);
        assert_eq!((all[1].text, all[1].start), (b"stauts".as_slice(), 8));
        assert_eq!(splice(command, all[1], b"status"), b"  git   status -s ");
    }

    #[test]
    fn distance_counts_a_swap_once_and_stops_past_the_limit() {
        assert_eq!(distance(b"gti", b"git", 1), Some(1));
        assert_eq!(distance(b"ab", b"ba", 1), Some(1));
        assert_eq!(distance(b"kitten", b"sitting", 3), Some(3));
        assert_eq!(distance(b"kitten", b"sitting", 2), None);
        assert_eq!(distance(b"same", b"same", 0), Some(0));
        assert_eq!(distance(&[b'a'; 65], b"a", 64), None);
    }

    #[test]
    fn closest_ranks_by_edits_then_weight_and_keeps_three() {
        let mut closest = Closest::new(b"stats");
        for (name, weight) in [
            ("status", 50),
            ("stash", 9),
            ("stage", 1),
            ("start", 3),
            ("log", 90),
        ] {
            closest.offer(name.as_bytes(), weight);
        }
        assert_eq!(closest.decisive(), Some(b"status".to_vec()));
        let mut short = Closest::new(b"k");
        short.offer(b"ls", 9);
        assert!(short.is_empty());
    }

    #[test]
    fn a_tie_at_the_best_distance_is_no_answer() {
        let mut tie = Closest::new(b"gerp");
        tie.offer(b"grep", 1);
        tie.offer(b"gelp", 1);
        assert_eq!(tie.decisive(), None);
        let mut lead = Closest::new(b"gerp");
        lead.offer(b"grep", 9);
        lead.offer(b"gelp", 4);
        assert_eq!(lead.decisive(), Some(b"grep".to_vec()));
        let mut unused = Closest::new(b"gerp");
        unused.offer(b"grep", 0);
        unused.offer(b"gelp", 0);
        assert_eq!(unused.decisive(), None);
        let mut far = Closest::new(b"gerp");
        far.offer(b"grep", 0);
        far.offer(b"gelpx", 9);
        assert_eq!(far.decisive(), Some(b"grep".to_vec()));
    }

    #[test]
    fn only_one_plain_command_is_simple() {
        assert!(simple(b"git push --force"));
        assert!(simple(b"echo \"a b\" > out.txt"));
        for complex in [
            "cat x | grep y",
            "a; b",
            "a && b",
            "FOO=1 make",
            "echo $(date)",
            "(cd x)",
            "",
        ] {
            assert!(!simple(complex.as_bytes()), "{complex}");
        }
    }

    fn program_of(command: &str) -> Option<String> {
        real_program(tokens(command.as_bytes()))
            .map(|word| String::from_utf8(word.text.to_vec()).unwrap())
    }

    #[test]
    fn the_wrapper_table_finds_the_program_a_precommand_runs() {
        for (command, program) in [
            ("sudo -u root gti", Some("gti")),
            ("sudo -E -u root git status", Some("git")),
            ("sudo --user=root gti", Some("gti")),
            ("sudo -uroot gti", Some("gti")),
            ("sudo env FOO=1 nice -n 5 gti", Some("gti")),
            ("timeout 5 gti", Some("gti")),
            ("timeout -s KILL 5s gti", Some("gti")),
            ("sudo -l", None),
            ("sudo -Q gti", None),
            ("sudo -Eu root gti", None),
            ("xargs gti", Some("xargs")),
            ("env", None),
            // The same rule, past what the table lists.
            ("git status", Some("git")),
            ("sudo", None),
            ("sudo -u", None),
            ("sudo -- gti", Some("gti")),
            ("sudo -EH gti", Some("gti")),
            ("sudo --preserve-env gti", Some("gti")),
            ("sudo --preserve-env=PATH gti", Some("gti")),
            ("sudo --login=x gti", None),
            ("sudo --edit gti", None),
            ("sudo -v", None),
            ("sudo -e file", None),
            ("env -u FOO BAR=1 gti", Some("gti")),
            ("env -S 'a b' gti", None),
            ("nice -5 gti", Some("gti")),
            ("nice -n5 gti", Some("gti")),
            ("time -p gti", Some("gti")),
            ("exec -a name gti", Some("gti")),
            ("doas -u root gti", Some("gti")),
            ("command gti", Some("gti")),
            ("command -v gti", None),
            ("nohup noglob gti", Some("gti")),
            ("sudo $EDITOR x", None),
            ("sudo `which gti`", None),
            ("sudo ./*.sh", None),
            ("sudo 'gti' x", None),
            ("sudo env nice time command nohup gti", None),
            ("sudo env nice time command gti", None),
            ("sudo env nice time gti", Some("gti")),
            ("timeout", None),
            ("timeout 5", None),
        ] {
            assert_eq!(program_of(command).as_deref(), program, "{command}");
        }
    }

    #[test]
    fn the_program_comes_with_its_offset_in_the_command() {
        let words: Vec<Token<'_>> = tokens(b"sudo -u root gti x").collect();
        let at = program_at(&words).unwrap();
        assert_eq!((at, words[at].start), (3, 13));
        assert_eq!(program_at(&words[..2]), None);
    }
}
