//! Panic-path tests for the adapter. A separate root keeps the zsh entry points
//! (and their undefined zsh symbols) out of the test binary.
const std = @import("std");
const c = @import("c");
const f = @import("flazsh.zig");
const Field = f.Field;
const fld = f.fld;
const queueFrame = f.queueFrame;
const decodeFrame = f.decodeFrame;
const client = &f.client;
const FRAME_LIMIT = f.FRAME_LIMIT;
const TX_LIMIT = f.TX_LIMIT;
const FIELD_LIMIT = f.FIELD_LIMIT;
const fmtZ = f.fmtZ;
const num = f.num;
fn ok(status: u32) bool {
    return status == c.FLAZSH_CORE_OK;
}

// ---------------------------------------------------------------- tests

fn resetClient() void {
    client.* = .{};
}

test "queueFrame on a full TX buffer fails instead of indexing past the array" {
    resetClient();
    client.txlen = TX_LIMIT;
    client.txsent = 0;
    try std.testing.expect(!queueFrame("PING", &.{fld("0")}));
    client.txlen = TX_LIMIT + 1;
    try std.testing.expect(!queueFrame("PING", &.{}));
    client.txlen = 0;
    client.txsent = 1;
    try std.testing.expect(!queueFrame("PING", &.{}));
    client.txsent = 0;
    client.request = std.math.maxInt(u64);
    try std.testing.expect(!queueFrame("PING", &.{}));
}

test "queueFrame rejects oversized and over-numerous fields without writing past TX" {
    resetClient();
    const big: [FRAME_LIMIT + 1]u8 = @splat('x');
    try std.testing.expect(!queueFrame("PING", &.{fld(&big)}));
    var many: [FIELD_LIMIT + 1]Field = undefined;
    for (&many) |*m| m.* = fld("a");
    try std.testing.expect(!queueFrame("PING", &many));
    try std.testing.expectEqual(@as(usize, 0), client.txlen);
    // Partially-drained TX near the limit still encodes or refuses cleanly.
    client.txlen = TX_LIMIT - 3;
    client.txsent = 0;
    try std.testing.expect(!queueFrame("PING", &.{fld("0")}));
}

fn encodeOne(buf: []u8, op: [:0]const u8, fields: []const Field) usize {
    var written: usize = 0;
    const operation = Field{ .data = op.ptr, .len = op.len };
    std.debug.assert(ok(c.flazsh_core_frame_encode(1, operation, fields.ptr, fields.len, buf.ptr, buf.len, &written)));
    return written;
}

test "decodeFrame: valid, truncated at every byte, garbage, and oversized input" {
    var buf: [256]u8 = undefined;
    const n = encodeOne(&buf, "PONG", &.{ fld("abc"), fld("") });
    var frame = std.mem.zeroes(c.FlazshFrame);
    switch (decodeFrame(buf[0..n], &frame)) {
        .ok => |op| try std.testing.expectEqualStrings("PONG", op),
        else => return error.TestUnexpectedResult,
    }
    try std.testing.expectEqual(@as(usize, 2), frame.field_count);
    for (1..n) |cut| {
        var f2 = std.mem.zeroes(c.FlazshFrame);
        switch (decodeFrame(buf[0..cut], &f2)) {
            .ok => return error.TestUnexpectedResult, // a prefix must never parse as complete
            .need_more, .bad => {},
        }
    }
    // Every single-byte corruption yields a defined result; none may panic.
    for (0..n) |i| {
        var copy = buf;
        copy[i] ^= 0xff;
        var f3 = std.mem.zeroes(c.FlazshFrame);
        switch (decodeFrame(copy[0..n], &f3)) {
            .ok => |op| try std.testing.expect(op.len <= c.FLAZSH_CORE_OP_LIMIT and f3.field_count <= FIELD_LIMIT),
            .need_more, .bad => {},
        }
    }
    // Oversized declared length: either need_more (bounded by RX_LIMIT upstream) or bad.
    const huge = "99999999999999999999:xx,";
    var f4 = std.mem.zeroes(c.FlazshFrame);
    try std.testing.expect(decodeFrame(huge, &f4) != .ok);
}

test "decodeFrame survives pseudo-random garbage" {
    var prng = std.Random.DefaultPrng.init(0x5eed);
    const rnd = prng.random();
    var buf: [512]u8 = undefined;
    for (0..2000) |_| {
        const len = rnd.uintLessThan(usize, buf.len) + 1;
        rnd.bytes(buf[0..len]);
        if (rnd.boolean()) buf[0] = '0' + rnd.uintLessThan(u8, 10);
        var frame = std.mem.zeroes(c.FlazshFrame);
        switch (decodeFrame(buf[0..len], &frame)) {
            .ok => |op| try std.testing.expect(op.len < frame.operation.len),
            .need_more, .bad => {},
        }
    }
}

test "decodeHint: F10 id and F11 fix, nothing for a short, malformed or oversize frame" {
    const base = [_]Field{ fld("tok"), fld("0"), fld("0"), fld("1"), fld(""), fld("row\nprompt"), fld("0"), fld(""), fld(""), fld("") };
    var full: [14]Field = undefined;
    @memcpy(full[0..10], &base);
    full[10] = fld("42");
    full[11] = fld("git status");
    full[12] = fld("1");
    full[13] = fld("3");
    const hint = f.decodeHint(&full);
    try std.testing.expectEqual(@as(u64, 42), hint.id);
    try std.testing.expectEqualStrings("git status", hint.fix);
    // Text-only hint: id kept, empty fix. Pre-hint daemon (10 fields): none.
    full[11] = fld("");
    try std.testing.expectEqual(@as(u64, 42), f.decodeHint(&full).id);
    try std.testing.expectEqual(@as(usize, 0), f.decodeHint(&full).fix.len);
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(full[0..10]).id);
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(full[0..13]).id);
    // Bad id, id 0, control bytes, oversize fix.
    full[11] = fld("ok");
    full[10] = fld("x");
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(&full).id);
    full[10] = fld("0");
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(&full).id);
    full[10] = fld("42");
    full[11] = fld("a\x1bb");
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(&full).id);
    const big: [513]u8 = @splat('x');
    full[11] = fld(&big);
    try std.testing.expectEqual(@as(u64, 0), f.decodeHint(&full).id);
}

test "elapsed-time math saturates when the monotonic clock reads zero" {
    const pending_since: u64 = 5000;
    const now: u64 = 0; // clock_gettime failure
    try std.testing.expectEqual(@as(u64, 0), now -| pending_since);
}

test "fmtZ reports NoSpaceLeft instead of overflowing" {
    var tiny: [4]u8 = undefined;
    try std.testing.expectError(error.NoSpaceLeft, fmtZ(&tiny, "{d}", .{@as(i64, std.math.minInt(i64))}));
    var buf: [96]u8 = undefined;
    const s = try fmtZ(&buf, "%F{{red}}{d}%f %~ %# ", .{@as(i64, std.math.minInt(i64))});
    try std.testing.expect(s.len < buf.len);
}

test "num fits every u64 and i64" {
    var b: [32]u8 = undefined;
    _ = num(&b, std.math.maxInt(u64));
    _ = num(&b, std.math.minInt(i64));
}

test "terminationQueued sees only fatal signals, including across ring wrap-around" {
    const queue: [*]c_int = @ptrCast(@alignCast(&c.signal_queue));
    c.queue_front = 0;
    c.queue_rear = 0;
    try std.testing.expect(!f.terminationQueued());
    queue[1] = c.SIGCHLD;
    queue[2] = c.SIGWINCH;
    c.queue_rear = 2;
    try std.testing.expect(!f.terminationQueued());
    queue[3] = c.SIGINT;
    c.queue_rear = 3;
    try std.testing.expect(f.terminationQueued());
    // Wrapped ring: front near the end, rear at the start.
    c.queue_front = c.MAX_QUEUE_SIZE - 1;
    queue[0] = c.SIGTERM;
    c.queue_rear = 0;
    try std.testing.expect(f.terminationQueued());
    queue[0] = c.SIGUSR1;
    try std.testing.expect(!f.terminationQueued());
    c.queue_front = 0;
    c.queue_rear = 0;
}

// Data symbols the adapter's entry points reference. The test binary never runs
// a zsh entry point; these only let dyld bind the image (functions bind lazily).
const Blob = [8192]u8;
export var SHTTY: c_int = -1;
export var zleactive: c_int = 0;
export var colonarr_gsu: Blob align(16) = std.mem.zeroes(Blob);
export var vararray_gsu: Blob align(16) = std.mem.zeroes(Blob);
export var stdscalar_gsu: Blob align(16) = std.mem.zeroes(Blob);
export var opts: Blob align(16) = std.mem.zeroes(Blob);
export var realparamtab: usize = 0;
export var queue_front: c_int = 0;
export var queue_rear: c_int = 0;
export var queueing_enabled: c_int = 0;
export var signal_queue: Blob align(16) = std.mem.zeroes(Blob);
export var signal_mask_queue: Blob align(16) = std.mem.zeroes(Blob);
export var featuresarray: usize = 0;

test "backoffMs doubles to a 2 s cap, stays in the jitter band and spreads shells" {
    var seen = std.AutoHashMap(u64, void).init(std.testing.allocator);
    defer seen.deinit();
    var e: u64 = 1;
    while (e < 200) : (e += 1) {
        const first = f.backoffMs(0, e);
        try std.testing.expect(first >= 50 and first <= 100);
        const capped = f.backoffMs(99, e);
        try std.testing.expect(capped >= 1000 and capped <= 2000);
        try seen.put(capped, {});
    }
    try std.testing.expect(seen.count() > 100);
}

test {
    _ = @import("gate.zig");
}
