//! UBSan-instrumented, safety-checked (plus guard-page boundary checks;
//! zig 0.17 has no ASan for Zig or Rust code) Zig harness for the Rust core's C ABI
//! (`flazsh_client_core.h`, translated by the Makefile into module "c").
//! All nonempty spans designate real allocations. Invalid pointer metadata and
//! overlaps must be rejected before Rust creates references or writes outputs.
const std = @import("std");
const c = @import("c");

const mem = std.mem;
extern fn mmap(?*anyopaque, usize, c_int, c_int, c_int, i64) ?*anyopaque;
extern fn mprotect(*anyopaque, usize, c_int) c_int;
const OK = c.FLAZSH_CORE_OK;
extern fn puts([*:0]const u8) c_int;

fn check(condition: bool) void {
    if (!condition) @panic("FFI harness assertion failed");
}
fn status(value: u32, expected: anytype) bool {
    return value == @as(u32, @intCast(expected));
}
fn span(data: ?[*]const u8, len: usize) c.FlazshSlice {
    return .{ .data = data, .len = len };
}
fn str(comptime s: []const u8) c.FlazshSlice {
    return span(s.ptr, s.len);
}

const Guarded = extern struct { before: u64, frame: c.FlazshFrame, after: u64 };
const guard: u64 = 0xa5a5a5a5a5a5a5a5;
fn guards(value: *const Guarded) void {
    check(value.before == guard);
    check(value.after == guard);
}
fn fill(value: *Guarded) void {
    @memset(mem.asBytes(value), 0xa5);
}

/// Same symbol with untyped pointers, so misaligned/invalid metadata can be
/// passed without tripping Zig's own pointer-alignment safety checks.
const DecodeRaw = *const fn (?*const anyopaque, usize, ?*anyopaque) callconv(.c) u32;
const EncodeRaw = *const fn (u64, c.FlazshSlice, ?*const anyopaque, usize, ?*anyopaque, usize, ?*anyopaque) callconv(.c) u32;
const SpanCopyRaw = *const fn (c.FlazshSlice, ?*anyopaque, usize, ?*anyopaque) callconv(.c) u32;

/// ASan-class coverage without ASan (zig 0.17 ships no address sanitizer): the
/// buffer ends exactly at a PROT_NONE page, so any Rust read or write one byte
/// past a span the caller declared faults immediately.
const Guard = struct {
    page: usize,
    base: [*]u8,
    fn init() Guard {
        const page: usize = 16384;
        const raw = mmap(null, page * 2, 3, 0x1002, -1, 0) orelse @panic("mmap failed"); // RW, PRIVATE|ANON
        check(mprotect(@ptrFromInt(@intFromPtr(raw) + page), page, 0) == 0);
        return .{ .page = page, .base = @ptrCast(raw) };
    }
    /// A `len`-byte window whose last byte is the last accessible byte.
    fn window(self: Guard, len: usize) []u8 {
        return (self.base + self.page - len)[0..len];
    }
};
fn guardPages(wire: []const u8, fields: []c.FlazshSlice) void {
    const g = Guard.init();
    var frame: c.FlazshFrame = undefined;
    for (0..wire.len + 1) |len| {
        const w = g.window(len);
        @memcpy(w, wire[0..len]);
        const st = c.flazsh_core_frame_decode(w.ptr, len, &frame);
        check(if (len < wire.len) st == c.FLAZSH_CORE_NEED_MORE else st == OK);
    }
    var seed: u64 = 0x9a2d;
    for (0..20000) |trial| {
        const len = trial % 600;
        const w = g.window(len);
        for (w) |*byte| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            byte.* = @truncate(seed);
        }
        _ = c.flazsh_core_frame_decode(w.ptr, len, &frame);
        var consumed: usize = 0;
        var field: c.FlazshSlice = undefined;
        _ = c.flazsh_core_netstring_take(span(w.ptr, len), &consumed, &field);
    }
    // Exact-capacity encode/netstring output ends at the guard page.
    const out = g.window(wire.len);
    var written: usize = 0;
    check(status(c.flazsh_core_frame_encode(std.math.maxInt(u64), str("OP"), fields.ptr, fields.len, out.ptr, out.len, &written), OK));
    check(written == wire.len and mem.eql(u8, out, wire));
    const net = g.window(4);
    var off: usize = 0;
    check(status(c.flazsh_core_netstring_encode(str("ab"), net.ptr, net.len, &off), c.FLAZSH_CORE_NO_SPACE) or off <= net.len);
}

pub fn main() void {
    const decode_raw: DecodeRaw = @ptrCast(&c.flazsh_core_frame_decode);
    const encode_raw: EncodeRaw = @ptrCast(&c.flazsh_core_frame_encode);
    const span_copy_raw: SpanCopyRaw = @ptrCast(&c.flazsh_core_span_copy);

    var output: [c.FLAZSH_CORE_TX_LIMIT]u8 = undefined;
    @memset(&output, 0x5a);
    const binary = [_]u8{ 'a', 0, 255, '\n', '\t' };
    var fields = [_]c.FlazshSlice{ span(&binary, binary.len), span(null, 0) };
    var written: usize = 0;
    check(status(c.flazsh_core_frame_encode(std.math.maxInt(u64), str("OP"), &fields, 2, &output, output.len, &written), OK));
    var result: Guarded = undefined;
    fill(&result);
    for (0..written) |split| {
        var copy: [@sizeOf(Guarded)]u8 = undefined;
        @memcpy(&copy, mem.asBytes(&result));
        check(status(c.flazsh_core_frame_decode(&output, split, &result.frame), c.FLAZSH_CORE_NEED_MORE));
        check(mem.eql(u8, &copy, mem.asBytes(&result)));
    }
    check(status(c.flazsh_core_frame_decode(&output, written, &result.frame), OK));
    guards(&result);
    check(result.frame.request == std.math.maxInt(u64));
    check(result.frame.consumed == written);
    check(result.frame.field_count == 2 and mem.eql(u8, mem.sliceTo(&result.frame.operation, 0), "OP"));
    check(result.frame.fields[0].len == binary.len);
    check(mem.eql(u8, result.frame.fields[0].data[0..binary.len], &binary));
    const field_start = @intFromPtr(result.frame.fields[0].data);
    check(field_start >= @intFromPtr(&output));
    check(field_start + result.frame.fields[0].len <= @intFromPtr(&output) + written);

    fill(&result);
    var unchanged: [@sizeOf(Guarded)]u8 = undefined;
    @memcpy(&unchanged, mem.asBytes(&result));
    const frame_addr = @intFromPtr(&result.frame);
    check(status(decode_raw(null, 1, &result.frame), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(status(decode_raw(@ptrFromInt(std.math.maxInt(usize) - 1), 8, &result.frame), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(status(decode_raw(&output, written, @ptrFromInt(frame_addr + 1)), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(status(decode_raw(&result.frame, 1, &result.frame), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(mem.eql(u8, &unchanged, mem.asBytes(&result)));

    var copy: [output.len]u8 = undefined;
    @memcpy(&copy, &output);
    var marker: usize = 777;
    var overlapping = span(&output, 3);
    check(status(c.flazsh_core_frame_encode(1, str("OP"), &overlapping, 1, &output, output.len, &marker), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(marker == 777 and mem.eql(u8, &copy, &output));
    var aliased: [128]u8 align(@alignOf(c.FlazshSlice)) = @splat(0);
    check(status(encode_raw(1, str("OP"), &aliased, 1, &aliased, aliased.len, &marker), c.FLAZSH_CORE_BAD_ARGUMENT));
    check(status(encode_raw(1, str("OP"), &fields, 2, &aliased, aliased.len, &aliased), c.FLAZSH_CORE_BAD_ARGUMENT));
    for (0..written) |capacity| {
        marker = 777;
        check(status(c.flazsh_core_frame_encode(std.math.maxInt(u64), str("OP"), &fields, 2, &output, capacity, &marker), c.FLAZSH_CORE_NO_SPACE));
        check(marker == 777 and mem.eql(u8, &copy, &output));
    }
    var decimal: u64 = 77;
    check(status(c.flazsh_core_decimal("18446744073709551616", 20, &decimal), c.FLAZSH_CORE_OVERFLOW) and decimal == 77);
    check(status(c.flazsh_core_decimal(null, 1, &decimal), c.FLAZSH_CORE_BAD_ARGUMENT) and decimal == 77);

    var offset: usize = 0;
    var size: usize = 77;
    var value = span(null, 999);
    check(status(c.flazsh_core_netstring_size(std.math.maxInt(usize), &size), c.FLAZSH_CORE_OVERFLOW) and size == 77);
    check(status(c.flazsh_core_netstring_take(str("2:x"), &offset, &value), c.FLAZSH_CORE_NEED_MORE) and offset == 0 and value.len == 999);
    var net: [32]u8 = undefined;
    @memset(&net, 0x5a);
    check(status(c.flazsh_core_netstring_encode(span(&binary, binary.len), &net, 2, &offset), c.FLAZSH_CORE_NO_SPACE) and offset == 0 and net[0] == 0x5a);
    check(status(c.flazsh_core_netstring_encode(span(&binary, binary.len), &net, net.len, &offset), OK));
    var consumed: usize = 0;
    check(status(c.flazsh_core_netstring_take(span(&net, offset), &consumed, &value), OK));
    check(consumed == offset and value.len == binary.len and mem.eql(u8, value.data[0..binary.len], &binary));
    check(status(span_copy_raw(span(&net, 1), &net, net.len, &offset), c.FLAZSH_CORE_BAD_ARGUMENT));
    var length = offset;
    check(status(c.flazsh_core_buffer_consume(&net, net.len, &length, length + 1), c.FLAZSH_CORE_BAD_ARGUMENT) and length == offset);
    check(status(c.flazsh_core_buffer_consume(&net, net.len, &length, 1), OK) and length == offset - 1);

    var seed: u64 = 0x7ca11e125;
    for (0..20000) |trial| {
        var input: [512]u8 = undefined;
        const count = trial % input.len;
        for (input[0..count]) |*byte| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            byte.* = @truncate(seed);
        }
        fill(&result);
        @memcpy(&unchanged, mem.asBytes(&result));
        const st = c.flazsh_core_frame_decode(&input, count, &result.frame);
        guards(&result);
        if (st != OK) check(mem.eql(u8, &unchanged, mem.asBytes(&result)));
    }
    guardPages(output[0..written], &fields);
    _ = puts("client-core FFI bounds, canaries, ownership and adversarial corpus passed");
}
