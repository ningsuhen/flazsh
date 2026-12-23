//! Whether a suggested command line is shown. A line is hidden only on evidence
//! of a typo: a plain command name or path that this shell cannot run now.
//! Anything the rules cannot judge passes (shown, as before the gate): syntax
//! not parsed here, quoted assignments with spaces, non-ASCII names, and lines
//! over `MAX_LINE` bytes. Exit status is never consulted: a good command can
//! exit nonzero, and a typo can exit zero.
//!
//! Pure parsing: the zsh tables and PATH are reached through `Names`, so the
//! rules are tested without zsh.

const std = @import("std");

/// Longest line judged. Longer lines pass unjudged.
pub const MAX_LINE = 1024;

/// Lookups into the live shell. `known` answers for a plain name: alias,
/// function, builtin, reserved word, a hashed command, or a command on PATH.
/// `executable` answers for a path, already expanded: an existing, executable
/// regular file.
pub const Names = struct {
    known: *const fn (name: []const u8) bool,
    executable: *const fn (path: []const u8) bool,
    /// `$HOME`, for `~/x`.
    home: ?[]const u8,
};

/// A command that runs another. `valued` options take a value (the next word,
/// or attached); `plain` options take none. Any other option is not judged.
/// `positionals` are words before the program that are not options (`timeout`'s
/// duration). `digits`: `-NUM` is an option (`nice`). `assigns`: `NAME=value`
/// words before the program are skipped (`env`, `sudo`).
const Wrapper = struct {
    name: []const u8,
    valued: []const []const u8 = &.{},
    plain: []const []const u8 = &.{},
    positionals: u8 = 0,
    digits: bool = false,
    assigns: bool = false,
};

/// Wrappers followed before the program is judged; a deeper chain passes.
const MAX_WRAPPERS = 4;

const WRAPPERS = [_]Wrapper{
    .{
        .name = "sudo",
        .valued = &.{ "u", "g", "h", "p", "C", "D", "r", "t", "U", "T", "user", "group", "host", "prompt", "close-from", "chdir", "role", "type", "other-user", "command-timeout" },
        .plain = &.{ "E", "H", "n", "S", "b", "i", "s", "k", "K", "A", "P", "B", "N", "preserve-env", "login", "shell", "non-interactive", "stdin", "background", "askpass", "set-home" },
        .assigns = true,
    },
    .{ .name = "doas", .valued = &.{ "u", "C" }, .plain = &.{ "n", "s", "L" } },
    .{ .name = "env", .valued = &.{ "u", "C", "unset", "chdir" }, .plain = &.{ "i", "0", "v", "ignore-environment", "null", "debug" }, .assigns = true },
    .{ .name = "nice", .valued = &.{ "n", "adjustment" }, .digits = true },
    .{ .name = "timeout", .valued = &.{ "s", "k", "signal", "kill-after" }, .plain = &.{ "preserve-status", "foreground", "v", "verbose" }, .positionals = 1 },
    .{ .name = "time", .plain = &.{"p"} },
    .{ .name = "exec", .valued = &.{"a"}, .plain = &.{ "c", "l" } },
    .{ .name = "command" },
    .{ .name = "builtin" },
    .{ .name = "noglob" },
    .{ .name = "nocorrect" },
    .{ .name = "nohup" },
    .{ .name = "-" },
};

fn quoted(byte: u8) bool {
    return byte == '"' or byte == '\'';
}

fn hasQuote(text: []const u8) bool {
    for (text) |byte| if (quoted(byte)) return true;
    return false;
}

fn space(byte: u8) bool {
    return byte == ' ' or byte == '\t';
}

/// Bytes that can make up a command name or a path. Everything else (quotes,
/// expansions, globs, `(`, `{`, `!`, redirections, non-ASCII) is not judged.
fn plainName(word: []const u8) bool {
    if (word.len == 0) return false;
    for (word) |byte| {
        const ok = std.ascii.isAlphanumeric(byte) or std.mem.indexOfScalar(u8, "_-.+/:@,%~", byte) != null;
        if (!ok) return false;
    }
    return true;
}

/// A plain word that can be a command: a name, not a flag.
fn plainCommand(word: []const u8) bool {
    return plainName(word) and word[0] != '-';
}

/// `NAME=value`: a name, then `=`. Such a word is not the command.
fn assignment(word: []const u8) bool {
    const at = std.mem.indexOfScalar(u8, word, '=') orelse return false;
    if (at == 0) return false;
    if (!(std.ascii.isAlphabetic(word[0]) or word[0] == '_')) return false;
    for (word[0..at]) |byte| {
        if (!(std.ascii.isAlphanumeric(byte) or byte == '_')) return false;
    }
    return true;
}

/// A word that names something. Only a plain name or path is judged; any
/// other word passes, since the gate cannot tell what the shell would run.
fn wordResolves(word: []const u8, names: Names) bool {
    if (word.len == 0) return true;
    if (quoted(word[0])) return quotedResolves(word, names);
    if (!plainCommand(word)) return true;
    if (word[0] == '~' and !(word.len >= 2 and word[1] == '/')) return true;
    if (std.mem.indexOfScalar(u8, word, '/') != null) return pathResolves(word, names);
    return names.known(word);
}

/// `"name"` or `"name` at the head: judged by the name inside, when it is plain.
fn quotedResolves(word: []const u8, names: Names) bool {
    var inner = word[1..];
    if (inner.len > 0 and quoted(inner[inner.len - 1])) inner = inner[0 .. inner.len - 1];
    if (!plainName(inner)) return true;
    return wordResolves(inner, names);
}

/// `~/x` expands to `$HOME/x`; any other path is checked as it is.
fn pathResolves(word: []const u8, names: Names) bool {
    if (word.len >= 2 and word[0] == '~' and word[1] == '/') {
        const home = names.home orelse return false;
        var buffer: [1024]u8 = undefined;
        if (home.len + word.len - 1 > buffer.len) return true;
        @memcpy(buffer[0..home.len], home);
        @memcpy(buffer[home.len..][0 .. word.len - 1], word[1..]);
        return names.executable(buffer[0 .. home.len + word.len - 1]);
    }
    return names.executable(word);
}

/// The whitespace-separated words of one simple command, in order.
const Words = struct {
    text: []const u8,
    at: usize = 0,

    fn next(self: *Words) ?[]const u8 {
        while (self.at < self.text.len and space(self.text[self.at])) self.at += 1;
        if (self.at == self.text.len) return null;
        const start = self.at;
        while (self.at < self.text.len and !space(self.text[self.at])) self.at += 1;
        return self.text[start..self.at];
    }

    fn skip(self: *Words) bool {
        return self.next() != null;
    }
};

/// The first word that is not an assignment.
fn firstWord(words: *Words) ?[]const u8 {
    while (words.next()) |word| {
        if (!assignment(word)) return word;
    }
    return null;
}

fn wrapper(word: []const u8) ?Wrapper {
    for (WRAPPERS) |spec| {
        if (std.mem.eql(u8, word, spec.name)) return spec;
    }
    return null;
}

fn contains(list: []const []const u8, name: []const u8) bool {
    for (list) |entry| {
        if (std.mem.eql(u8, entry, name)) return true;
    }
    return false;
}

fn allDigits(text: []const u8) bool {
    if (text.len == 0) return false;
    for (text) |byte| {
        if (!std.ascii.isDigit(byte)) return false;
    }
    return true;
}

/// One option word of a wrapper, taking its value from `words` when it has
/// one. False when the option is not in the table: nothing is judged.
fn option(spec: Wrapper, word: []const u8, words: *Words) bool {
    if (word[1] == '-') {
        const body = word[2..];
        const eq = std.mem.indexOfScalar(u8, body, '=');
        const name = if (eq) |at| body[0..at] else body;
        if (contains(spec.plain, name)) return true;
        if (contains(spec.valued, name)) return eq != null or words.skip();
        return false;
    }
    if (spec.digits and allDigits(word[1..])) return true;
    var at: usize = 1;
    while (at < word.len) : (at += 1) {
        const letter = word[at..][0..1];
        if (contains(spec.valued, letter)) {
            // A value on a later letter of a cluster (`-Eu root`) is not judged.
            if (at != 1) return false;
            return word.len > 2 or words.skip();
        }
        if (!contains(spec.plain, letter)) return false;
    }
    return true;
}

/// The program a wrapper runs: its options, option values and positionals are
/// skipped. Null when there is no word to judge.
fn wrapped(spec: Wrapper, words: *Words) ?[]const u8 {
    var positionals = spec.positionals;
    while (words.next()) |word| {
        if (std.mem.eql(u8, word, "--")) return words.next();
        if (word.len > 1 and word[0] == '-') {
            if (!option(spec, word, words)) return null;
            continue;
        }
        if (spec.assigns and assignment(word)) continue;
        if (positionals > 0) {
            positionals -= 1;
            continue;
        }
        return word;
    }
    return null;
}

/// The head of one simple command must resolve. Wrappers are followed to the
/// program they run; a program that cannot be judged passes.
fn commandResolves(part: []const u8, names: Names) bool {
    var words = Words{ .text = part };
    var word = firstWord(&words) orelse return true;
    var depth: usize = 0;
    while (wrapper(word)) |spec| {
        depth += 1;
        if (depth > MAX_WRAPPERS) return true;
        word = wrapped(spec, &words) orelse return true;
    }
    return wordResolves(word, names);
}

/// The operator (`&&`, `||`, `;`, `|`) at `at`, and its width; 0 if none.
fn operator(line: []const u8, at: usize) usize {
    if (at + 1 < line.len and ((line[at] == '&' and line[at + 1] == '&') or (line[at] == '|' and line[at + 1] == '|'))) return 2;
    if (line[at] == ';' or line[at] == '|') return 1;
    return 0;
}

/// Every part of a list (`a && b ; c | d`) must resolve.
fn listResolves(line: []const u8, names: Names) bool {
    var start: usize = 0;
    var at: usize = 0;
    while (at < line.len) {
        const width = operator(line, at);
        if (width == 0) {
            at += 1;
            continue;
        }
        if (!commandResolves(line[start..at], names)) return false;
        at += width;
        start = at;
    }
    return commandResolves(line[start..], names);
}

/// True unless the line is a suggestion this shell cannot run. Without quotes
/// every part of a list is judged; with quotes only the first head is, since the
/// parts cannot be split reliably.
pub fn resolves(line: []const u8, names: Names) bool {
    if (!hasQuote(line)) return listResolves(line, names);
    var words = Words{ .text = line };
    const word = firstWord(&words) orelse return true;
    return wordResolves(word, names);
}

/// Whether the suggestion `suffix` after BUFFER `prefix` may be shown. Lines over
/// `MAX_LINE` bytes pass unjudged.
pub fn allowed(prefix: []const u8, suffix: []const u8, names: Names) bool {
    if (prefix.len + suffix.len > MAX_LINE) return true;
    var line: [MAX_LINE]u8 = undefined;
    @memcpy(line[0..prefix.len], prefix);
    @memcpy(line[prefix.len..][0..suffix.len], suffix);
    return resolves(line[0 .. prefix.len + suffix.len], names);
}

// ---------------------------------------------------------------- tests

fn known(name: []const u8) bool {
    const table = [_][]const u8{ "exit", "git", "source", "sudo", "env", "cd", "xargs" };
    for (table) |entry| {
        if (std.mem.eql(u8, name, entry)) return true;
    }
    return std.mem.eql(u8, name, "exitr-alias");
}

fn executable(path: []const u8) bool {
    return std.mem.eql(u8, path, "/tmp/exe-ok") or std.mem.eql(u8, path, "/data/user/bin/tool");
}

fn stub(home: ?[]const u8) Names {
    return .{ .known = known, .executable = executable, .home = home };
}

test "a name that resolves nowhere is hidden, and a resolving one is shown" {
    const names = stub(null);
    try std.testing.expect(!resolves("exitr", names));
    try std.testing.expect(resolves("exit", names));
    try std.testing.expect(resolves("git status", names));
}

test "a name becomes resolvable when an alias, function or builtin names it" {
    // `known` stands in for the live tables: the alias `exitr-alias` is one of them.
    try std.testing.expect(resolves("exitr-alias", stub(null)));
}

test "a path resolves only when it is an existing executable" {
    const names = stub(null);
    try std.testing.expect(resolves("/tmp/exe-ok --flag", names));
    try std.testing.expect(!resolves("/tmp/missing --flag", names));
    try std.testing.expect(!resolves("./x", names));
}

test "a home path expands to HOME" {
    const names = stub("/data/user");
    try std.testing.expect(resolves("~/bin/tool run", names));
    try std.testing.expect(!resolves("~/bin/gone", names));
    try std.testing.expect(!resolves("~/bin/tool", stub(null)));
}

test "an assignment is skipped and the command after it is the head" {
    const names = stub(null);
    try std.testing.expect(resolves("FOO=1 git status", names));
    try std.testing.expect(!resolves("FOO=1 gti status", names));
    try std.testing.expect(resolves("FOO=1", names));
}

test "every part of a list must resolve when there are no quotes" {
    const names = stub(null);
    try std.testing.expect(!resolves("cd /tmp && gti status", names));
    try std.testing.expect(resolves("cd /tmp && git status", names));
    try std.testing.expect(!resolves("git status | exitr", names));
    try std.testing.expect(!resolves("git status; exitr", names));
    try std.testing.expect(!resolves("git status || exitr", names));
}

test "a wrapper resolves itself and the program it runs is checked" {
    const names = stub(null);
    try std.testing.expect(!resolves("sudo gti", names));
    try std.testing.expect(resolves("sudo git", names));
    try std.testing.expect(resolves("sudo -E -u root git status", names));
    try std.testing.expect(!resolves("sudo -u root gti", names));
    try std.testing.expect(!resolves("sudo --user=root gti", names));
    try std.testing.expect(!resolves("sudo -uroot gti", names));
    try std.testing.expect(!resolves("sudo env FOO=1 nice -n 5 gti", names));
    try std.testing.expect(!resolves("timeout 5 gti", names));
    try std.testing.expect(!resolves("timeout -s KILL 5s gti", names));
    try std.testing.expect(!resolves("sudo nice -5 gti", names));
    try std.testing.expect(resolves("xargs git", names));
    try std.testing.expect(resolves("xargs gti", names));
    try std.testing.expect(resolves("env", names));
}

test "a wrapper line the table cannot judge passes" {
    const names = stub(null);
    try std.testing.expect(resolves("sudo -l", names));
    try std.testing.expect(resolves("sudo -Q gti", names));
    try std.testing.expect(resolves("sudo -Eu root gti", names));
    try std.testing.expect(resolves("sudo env -S gti", names));
    try std.testing.expect(resolves("sudo $X gti", names));
    try std.testing.expect(resolves("sudo env nice timeout 1 time gti", names));
}

test "a wrapper chain is followed up to MAX_WRAPPERS" {
    const names = stub(null);
    try std.testing.expect(!resolves("sudo env nice timeout 1 gti", names));
}

test "a quoted head is judged by the name inside the quotes" {
    const names = stub(null);
    // A whole quoted command whose first word is unknown: a typo's evidence.
    try std.testing.expect(!resolves("\"qux work\"", names));
    try std.testing.expect(!resolves("\"nope\"", names));
    // The name inside is known, so the quoting is not evidence of a typo.
    try std.testing.expect(resolves("\"git\" status", names));
    try std.testing.expect(resolves("\"git status\"", names));
    try std.testing.expect(resolves("git commit -m 'a b'", names));
}

test "a head with an expansion passes, since it cannot be resolved here" {
    const names = stub(null);
    try std.testing.expect(resolves("$EDITOR file", names));
    try std.testing.expect(resolves("`which x` file", names));
    try std.testing.expect(resolves("*.sh", names));
}

test "syntax the gate does not parse passes" {
    const names = stub(null);
    try std.testing.expect(resolves("(cd x", names));
    try std.testing.expect(resolves("{ x", names));
    try std.testing.expect(resolves("!x", names));
    try std.testing.expect(resolves("[[ -f x ]]", names));
    try std.testing.expect(resolves(">out cmd", names));
    try std.testing.expect(resolves("2>&1 cmd", names));
    try std.testing.expect(resolves("-x run", names));
    try std.testing.expect(resolves("~bob/x", names));
}

test "a quoted assignment with spaces passes, since its head is not a plain name" {
    const names = stub(null);
    try std.testing.expect(resolves("FOO=\"a b\" gti status", names));
    try std.testing.expect(resolves("FOO=\"a b\" git status", names));
}

test "a non-ASCII name passes" {
    const names = stub(null);
    try std.testing.expect(resolves("caf\u{e9} status", names));
    try std.testing.expect(resolves("\u{fc}nknown run", names));
}

test "a line over the limit passes unjudged, and a short one is still judged" {
    const names = stub(null);
    var long: [MAX_LINE]u8 = undefined;
    @memset(&long, 'a');
    try std.testing.expect(allowed("gti ", &long, names));
    try std.testing.expect(!allowed("gti", " status", names));
    try std.testing.expect(allowed("git", " status", names));
}
