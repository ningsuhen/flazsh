//! Count-only retained utility transport. No paint/ledger policy, raw command
//! text, blocking calls, or idle timer.
const std = @import("std");
const c = @import("c");
const f = @import("flazsh.zig");

const Field = f.Field;
const EVENTS: usize = 64;
const BYTES: usize = 65536;
const ID_MAX: u64 = std.math.maxInt(i64);

const Event = extern struct {
    next: ?*Event,
    id: u64,
    editor: u64,
    prompt: u64,
    values: [13]u64,
    episode: bool,
    executed: bool,
};
pub const State = struct {
    head: ?*Event = null,
    tail: ?*Event = null,
    count: usize = 0,
    bytes: usize = 0,
    sequence: u64 = 0,
    dropped: u64 = 0,
    request: u64 = 0,
    pending_since: u64 = 0,
    retry_at: u64 = 0,
    capability: i8 = 0,
    pending: bool = false,
    timer: bool = false,
};
pub var state: State = .{};

pub fn parameters() void {
    f.seti("_FLAZSH_UTILITY_SEQUENCE", state.sequence);
    f.seti("_FLAZSH_UTILITY_DROPPED", state.dropped);
    f.seti("_FLAZSH_UTILITY_PENDING", state.count);
    f.seti("_FLAZSH_UTILITY_BYTES", state.bytes);
    f.seti("_FLAZSH_UTILITY_TIMER", state.timer);
}
fn tick() callconv(.c) void {
    c.deltimedfn(tick);
    state.timer = false;
    if (f.client.owner == c.getpid()) {
        f.seti("_FLAZSH_UTILITY_TIMER", 0);
        f.timerPump();
    }
}
pub fn schedule() void {
    const needed = !f.client.flushing and f.client.owner == c.getpid() and state.head != null and state.capability != -1;
    if (needed == state.timer) return;
    if (needed and !state.timer) {
        c.addtimedfn(tick, c.time(null) + 1);
        state.timer = true;
    } else if (!needed and state.timer) {
        c.deltimedfn(tick);
        state.timer = false;
    }
    parameters();
}
fn number(text: [*c]const u8, maximum: u64, positive: bool) ?u64 {
    const len = c.strnlen(text, 21);
    if (len == 0 or len > 20 or (len > 1 and text[0] == '0')) return null;
    const v = f.decimal(f.fld(text[0..len])) orelse return null;
    if (v > maximum or (positive and v == 0)) return null;
    return v;
}
fn invalid() c_int {
    f.setsLit("_FLAZSH_UTILITY_ERROR", "invalid utility counts; expected canonical bounded integers and consistent episode counts");
    return 1;
}
pub fn enqueue(episode: bool, args: [*c][*c]u8) c_int {
    if (f.client.owner != c.getpid()) return 1;
    var count: usize = 0;
    while (count < 14 and args[count] != null) count += 1;
    var values: [13]u64 = @splat(0);
    var executed = false;
    if ((!episode and count != 0) or (episode and count != 13)) return invalid();
    if (episode) {
        const u32max: u64 = std.math.maxInt(u32);
        const maxima = [13]u64{ ID_MAX, ID_MAX, std.math.maxInt(u64), std.math.maxInt(u64), std.math.maxInt(u64), u32max, u32max, ID_MAX, u32max, u32max, u32max, u32max, ID_MAX };
        for (0..13) |i| {
            if (i == 12 and args[i][0] == 0) continue;
            values[i] = number(args[i], maxima[i], i < 2 or i == 12) orelse return invalid();
        }
        executed = args[12][0] != 0;
        if (values[6] <= values[5] or values[8] > values[6] - values[5] or values[9] > values[8] or
            ((values[8] == 0) != (values[10] == 0)) or (values[8] == 0 and values[11] != 0) or (!executed and values[9] != 0)) return invalid();
    }
    if (state.sequence >= ID_MAX) {
        f.setsLit("_FLAZSH_UTILITY_ERROR", "utility event ID space exhausted; event not queued");
        return 1;
    }
    // Reserve once even if overflow drops this event. Retry never mints IDs.
    state.sequence += 1;
    const id = state.sequence;
    f.seti("_FLAZSH_UTILITY_LAST_EVENT", id);
    if (state.count == EVENTS or @sizeOf(Event) > BYTES - state.bytes) {
        if (state.dropped < ID_MAX) state.dropped += 1;
        f.setsLit("_FLAZSH_UTILITY_ERROR", "utility retention full; count-only event dropped");
        parameters();
        return 1;
    }
    const event: *Event = @ptrCast(@alignCast(c.zalloc(@sizeOf(Event)).?));
    event.* = .{ .next = null, .id = id, .editor = f.client.edit_generation, .prompt = f.client.prompt_generation, .values = values, .episode = episode, .executed = executed };
    if (state.tail) |t| t.next = event else state.head = event;
    state.tail = event;
    state.count += 1;
    state.bytes += @sizeOf(Event);
    parameters();
    f.pump();
    return 0;
}
pub fn send() void {
    if (f.client.owner != c.getpid() or state.head == null or state.capability != 1 or f.client.fd < 0 or f.client.connecting or f.nowMs() < state.retry_at) return;
    if (state.pending and f.nowMs() -| state.pending_since < (if (f.client.flushing) @as(u64, 175) else 2000)) return;
    const event = state.head.?;
    var eb: [32]u8 = undefined;
    var pb: [32]u8 = undefined;
    var nb: [14][32]u8 = undefined;
    var fields: [18]Field = undefined;
    fields[0] = f.token();
    fields[1] = f.fld("0");
    fields[2] = f.num(&eb, event.editor);
    fields[3] = f.num(&pb, event.prompt);
    fields[4] = f.num(&nb[0], event.id);
    if (event.episode) for (0..13) |i| {
        const n = f.num(&nb[i + 1], event.values[i]);
        fields[i + 5] = if (i == 12 and !event.executed) f.fld("") else n;
    };
    const op: [:0]const u8 = if (event.episode) "UTILITY_EPISODE" else "UTILITY_ELIGIBLE";
    if (f.queueFrame(op, fields[0 .. if (event.episode) 18 else 5])) {
        state.pending = true;
        state.pending_since = f.nowMs();
        state.request = f.client.request;
    }
}
pub fn received(reqid: u64, op: [:0]const u8, fields: []const Field) void {
    if (f.client.owner != c.getpid()) return;
    const count = fields.len;
    const is_token = count >= 1 and fields[0].len == 32 and f.eql(fields[0], f.client.token[0..32]);
    if (std.mem.eql(u8, op, "HELLO_ACK") and reqid == f.client.hello_request and count >= 7 and is_token) {
        state.capability = if (f.capability(fields[5], "hist")) 1 else -1;
        if (state.capability < 0 and state.head != null) f.setsLit("_FLAZSH_UTILITY_ERROR", "writable history unavailable; utility events retained without retries");
        schedule();
        return;
    }
    if (!state.pending or state.head == null or reqid != state.request) return;
    if (std.mem.eql(u8, op, "ERROR")) {
        state.pending = false;
        state.retry_at = f.nowMs() + 1000;
        if (count != 0) f.setsMeta("_FLAZSH_UTILITY_ERROR", f.bytes(fields[count - 1])) else f.setsLit("_FLAZSH_UTILITY_ERROR", "utility persistence failed; retained for retry");
        return;
    }
    const head = state.head.?;
    if (!std.mem.eql(u8, op, "UTILITY_RECORDED") or count != 5 or !is_token) return;
    const sequence = f.decimal(fields[1]) orelse return;
    if (sequence != 0) return;
    const editor = f.decimal(fields[2]) orelse return;
    if (editor != head.editor) return;
    const prompt = f.decimal(fields[3]) orelse return;
    if (prompt != head.prompt) return;
    const event = f.decimal(fields[4]) orelse return;
    if (event != head.id) return;
    state.head = head.next;
    if (state.head == null) state.tail = null;
    state.count -= 1;
    state.bytes -= @sizeOf(Event);
    c.zfree(@ptrCast(head), @sizeOf(Event));
    state.pending = false;
    state.retry_at = 0;
    f.seti("_FLAZSH_UTILITY_RECORDED", event);
    f.setsLit("_FLAZSH_UTILITY_ERROR", "");
    parameters();
    schedule();
}
pub fn disconnect() void {
    state.capability = 0;
    state.pending = false;
    state.retry_at = 0;
}
pub fn boot() void {
    f.seti("_FLAZSH_UTILITY_SUPPORTED", 1);
    const sequence = f.geti("_FLAZSH_UTILITY_SEQUENCE");
    const dropped = f.geti("_FLAZSH_UTILITY_DROPPED");
    state.sequence = if (sequence > 0) @intCast(sequence) else 0;
    state.dropped = if (dropped > 0) @intCast(dropped) else 0;
    parameters();
}
/// True when cleanup must be refused.
pub fn cleanup() bool {
    if (state.head != null) {
        c.zwarnnam("flazsh", "utility events are not acknowledged; refusing to discard retained counts");
        return true;
    }
    if (state.timer) {
        c.deltimedfn(tick);
        state.timer = false;
    }
    return false;
}
