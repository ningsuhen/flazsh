//! A Ctrl-C that lands while zle runs one of our handlers only sets zsh's interrupt flag. zle goes
//! back into poll without looking at it, so the line is given up at the next key, and that key is
//! lost. zle does look when poll fails. So when one of our handlers is called, we leave zsh a timed
//! function, which zsh calls after the handler and its repaint and before the next poll; if the flag
//! is set by then, a short-lived thread signals the shell with SIGURG, which means nothing else to
//! it, until zsh has dealt with the interrupt.
//!
//! The handler cannot ask for this itself. An interrupt that arrives as poll returns makes zsh skip
//! the whole handler body, and an `always` block discards one that arrives while it runs. zsh runs a
//! module's function wrapper around every call, body skipped or not.
const std = @import("std");
const c = @import("c");

var releaser: c.pthread_t = undefined;
var shell: c.pthread_t = undefined;
/// The process that started `releaser`; a fork has no such thread to join.
var owner: c.pid_t = 0;
var finished = std.atomic.Value(bool).init(true);
var stop = std.atomic.Value(bool).init(false);
var previous: c.struct_sigaction = undefined;
/// Our timed function is on zsh's list.
var queued = false;

fn interruptPoll(_: c_int) callconv(.c) void {}

fn held() bool {
    return @atomicLoad(c_int, &c.errflag, .monotonic) & c.ERRFLAG_INT != 0;
}

/// Two seconds bounds the signalling if zsh never clears the flag.
fn run(_: ?*anyopaque) callconv(.c) ?*anyopaque {
    const pause: c.struct_timespec = .{ .tv_sec = 0, .tv_nsec = std.time.ns_per_ms };
    var ticks: u32 = 0;
    while (ticks < 2000 and !stop.load(.acquire)) : (ticks += 1) {
        _ = c.nanosleep(&pause, null);
        if (!held()) break;
        _ = c.pthread_kill(shell, c.SIGURG);
    }
    _ = c.sigaction(c.SIGURG, &previous, null);
    finished.store(true, .release);
    return null;
}

fn release() void {
    if (owner == c.getpid()) {
        if (!finished.load(.acquire)) return;
        _ = c.pthread_join(releaser, null);
    }
    owner = 0;
    shell = c.pthread_self();
    if (c.sigaction(c.SIGURG, null, &previous) != 0) return;
    _ = c.signal(c.SIGURG, interruptPoll);
    finished.store(false, .release);
    stop.store(false, .release);
    // The thread takes no signals of its own: zsh's handlers must keep running on the shell's.
    var all: c.sigset_t = undefined;
    var mask: c.sigset_t = undefined;
    _ = c.sigfillset(&all);
    _ = c.pthread_sigmask(c.SIG_SETMASK, &all, &mask);
    if (c.pthread_create(&releaser, null, run, null) == 0) {
        owner = c.getpid();
    } else {
        _ = c.sigaction(c.SIGURG, &previous, null);
        finished.store(true, .release);
    }
    _ = c.pthread_sigmask(c.SIG_SETMASK, &mask, null);
}

/// For where no handler is about to return to zle's loop, or the check below has run.
pub fn releaseIfHeld() void {
    if (held()) release();
}

fn check() callconv(.c) void {
    c.deltimedfn(check);
    queued = false;
    releaseIfHeld();
}

/// zsh looks only at the head of its timed list, and `addtimedfn` never puts an entry there ahead
/// of another, so a list with entries gets ours linked in first.
fn checkAfterHandler() void {
    if (queued) return;
    if (c.timedfns == null or c.timedfns.*.list.first == null) {
        c.addtimedfn(check, 0);
    } else {
        const memory = c.zalloc(@sizeOf(c.struct_timedfn)) orelse return;
        const entry: *c.struct_timedfn = @ptrCast(@alignCast(memory));
        entry.* = .{ .func = check, .when = 0 };
        _ = c.zinsertlinknode(c.timedfns, &c.timedfns.*.node, entry);
    }
    queued = true;
}

/// Runs around every shell function call. 1 tells zsh to carry on with the function.
fn aroundFunction(_: c.Eprog, _: c.FuncWrap, name: [*c]u8) callconv(.c) c_int {
    const called = std.mem.span(name);
    if (std.mem.eql(u8, called, "_flazsh_fd") or std.mem.eql(u8, called, "_flazsh_wake")) checkAfterHandler();
    return 1;
}

var wrapper: c.struct_funcwrap = .{ .next = null, .flags = 0, .handler = aroundFunction, .module = null };

pub fn load(module: c.Module) void {
    _ = c.addwrapper(module, &wrapper);
}

/// The wrapper, the timed function and the thread are this module's code, so all go before it does.
pub fn unload(module: c.Module) void {
    _ = c.deletewrapper(module, &wrapper);
    if (queued) c.deltimedfn(check);
    queued = false;
    if (owner != c.getpid()) return;
    stop.store(true, .release);
    _ = c.pthread_join(releaser, null);
    owner = 0;
}
