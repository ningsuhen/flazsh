//! The only unsafe boundary. Callers supply valid live allocations; numeric
//! bounds/alignment/disjointness are checked before references are constructed.
use crate::codec::{self, Status};
use core::{
    ffi::c_char,
    mem::{align_of, size_of},
    ptr, slice,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FlazshSlice {
    pub data: *const c_char,
    pub len: usize,
}
impl FlazshSlice {
    const EMPTY: Self = Self {
        data: ptr::null(),
        len: 0,
    };
}
#[repr(C)]
pub struct FlazshFrame {
    pub request: u64,
    pub consumed: usize,
    pub field_count: usize,
    pub operation: [c_char; codec::OP_LIMIT + 1],
    pub fields: [FlazshSlice; codec::FIELD_LIMIT],
}

#[derive(Clone, Copy)]
struct Region {
    start: usize,
    end: usize,
}
impl Region {
    fn of<T>(pointer: *const T, count: usize) -> codec::Result<Self> {
        let bytes = count
            .checked_mul(size_of::<T>())
            .ok_or(Status::BadArgument)?;
        let start = pointer as usize;
        if bytes > isize::MAX as usize
            || (bytes != 0 && (pointer.is_null() || !start.is_multiple_of(align_of::<T>())))
        {
            return Err(Status::BadArgument);
        }
        Ok(Self {
            start,
            end: start.checked_add(bytes).ok_or(Status::BadArgument)?,
        })
    }
    fn overlaps(self, other: Self) -> bool {
        self.start < self.end
            && other.start < other.end
            && self.start < other.end
            && other.start < self.end
    }
}
fn disjoint(regions: &[Region]) -> codec::Result<()> {
    for (index, region) in regions.iter().enumerate() {
        for other in regions.iter().skip(index + 1) {
            if region.overlaps(*other) {
                return Err(Status::BadArgument);
            }
        }
    }
    Ok(())
}
unsafe fn input<'a, T>(pointer: *const T, count: usize) -> &'a [T] {
    if count == 0 {
        &[]
    } else {
        // SAFETY: Caller contract (`# Safety` on `input`): a nonempty `pointer` is valid for `count` reads of `T`.
        unsafe { slice::from_raw_parts(pointer, count) }
    }
}
unsafe fn output<'a>(pointer: *mut u8, count: usize) -> &'a mut [u8] {
    if count == 0 {
        &mut []
    } else {
        // SAFETY: Caller contract (`# Safety` on `output`): a nonempty `pointer` is valid for `count` writes and unaliased.
        unsafe { slice::from_raw_parts_mut(pointer, count) }
    }
}
fn status<T>(result: codec::Result<T>) -> Status {
    match result {
        Ok(_) => Status::Ok,
        Err(status) => status,
    }
}

/// # Safety
/// Nonempty inputs and output pointers must designate valid live allocations.
/// Output may be uninitialized; it must not alias input and is unchanged on error.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_decimal(
    bytes: *const u8,
    len: usize,
    value: *mut u64,
) -> Status {
    status((|| {
        if len > codec::ENV_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[Region::of(bytes, len)?, Region::of(value, 1)?])?;
        // SAFETY: `Region::of` and `disjoint` above verified non-null, aligned, non-overlapping spans; the C caller guarantees `bytes` is readable for `len`.
        let parsed = codec::decimal(unsafe { input(bytes, len) })?;
        // SAFETY: `value` was checked non-null, aligned and disjoint from `bytes`; the caller guarantees it is writable.
        unsafe { ptr::write(value, parsed) };
        Ok(())
    })())
}

/// # Safety
/// `frame` must be a valid aligned writable object; input must be readable for
/// `len` bytes. Borrowed field views expire when input is mutated or released.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_frame_decode(
    bytes: *const u8,
    len: usize,
    frame: *mut FlazshFrame,
) -> Status {
    status((|| {
        if len > codec::RX_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[Region::of(bytes, len)?, Region::of(frame, 1)?])?;
        // SAFETY: `Region::of` and `disjoint` above verified non-null, aligned, non-overlapping spans; the C caller guarantees `bytes` is readable for `len`.
        let view = codec::decode(unsafe { input(bytes, len) })?;
        let mut result = FlazshFrame {
            request: view.request(),
            consumed: view.consumed(),
            field_count: view.field_count(),
            operation: [0; codec::OP_LIMIT + 1],
            fields: [FlazshSlice::EMPTY; codec::FIELD_LIMIT],
        };
        for (target, byte) in result
            .operation
            .iter_mut()
            .zip(view.operation().ok_or(Status::Invalid)?)
        {
            *target = *byte as c_char;
        }
        for index in 0..view.field_count() {
            let field = view.field(index).ok_or(Status::Invalid)?;
            *result.fields.get_mut(index).ok_or(Status::Limit)? = FlazshSlice {
                data: field.as_ptr().cast(),
                len: field.len(),
            };
        }
        // SAFETY: `frame` was checked non-null, aligned and disjoint from `bytes`; the caller guarantees it is a writable `FlazshFrame`.
        unsafe { ptr::write(frame, result) };
        Ok(())
    })())
}

/// # Safety
/// All input descriptors/bytes must be initialized readable allocations. Output
/// and written must be valid writable allocations disjoint from all inputs and
/// each other. Checked overlap violations return BadArgument without mutation.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_frame_encode(
    request: u64,
    operation: FlazshSlice,
    fields: *const FlazshSlice,
    count: usize,
    bytes: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> Status {
    status((|| {
        if count > codec::FIELD_LIMIT
            || capacity > codec::TX_LIMIT
            || operation.len > codec::OP_LIMIT
        {
            return Err(Status::Limit);
        }
        let target = Region::of(bytes, capacity)?;
        let metadata = Region::of(written, 1)?;
        let descriptors = Region::of(fields, count)?;
        let op = Region::of(operation.data, operation.len)?;
        disjoint(&[target, metadata, descriptors])?;
        if target.overlaps(op) || metadata.overlaps(op) {
            return Err(Status::BadArgument);
        }
        // SAFETY: `fields` was checked aligned and non-null when `count > 0` and is disjoint from both outputs; the caller guarantees initialized descriptors.
        let fields = unsafe { input(fields, count) };
        // Validate every input before constructing mutable output or writing any
        // bytes. Inputs may alias each other, but never either mutable output.
        for field in fields {
            if field.len > codec::PAYLOAD_LIMIT {
                return Err(Status::Limit);
            }
            let region = Region::of(field.data, field.len)?;
            if target.overlaps(region) || metadata.overlaps(region) {
                return Err(Status::BadArgument);
            }
        }
        let mut views: [&[u8]; codec::FIELD_LIMIT] = [&[]; codec::FIELD_LIMIT];
        for (view, field) in views.iter_mut().zip(fields) {
            // SAFETY: Each `field` span was bounds/alignment checked above and shown disjoint from both mutable outputs; the caller guarantees it is readable.
            *view = unsafe { input(field.data.cast(), field.len) };
        }
        let fields = views.get(..count).ok_or(Status::Limit)?;
        // SAFETY: The `operation` span was checked by `Region::of` and is disjoint from both outputs; the caller guarantees it is readable.
        let operation = unsafe { input(operation.data.cast(), operation.len) };
        // SAFETY: `bytes` was checked non-null, aligned and disjoint from every input, so the unique `&mut` aliases nothing; the caller guarantees `capacity` writable bytes.
        let encoded = codec::encode(request, operation, fields, unsafe {
            output(bytes, capacity)
        })?;
        // SAFETY: `written` was checked non-null, aligned and disjoint from all inputs; the caller guarantees it is writable.
        unsafe { ptr::write(written, encoded) };
        Ok(())
    })())
}

/// # Safety
/// `size` designates an aligned writable usize; unchanged on failure.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_netstring_size(length: usize, size: *mut usize) -> Status {
    status((|| {
        Region::of(size, 1)?;
        let value = codec::netstring_size(length)?;
        // SAFETY: `size` was checked non-null and aligned by `Region::of`; the caller guarantees it is writable.
        unsafe { ptr::write(size, value) };
        Ok(())
    })())
}

/// # Safety
/// Offset is initialized caller-owned metadata. All input/output allocations
/// remain valid for this call and are disjoint. Neither offset nor bytes change
/// on any error, including insufficient capacity or overlap.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_netstring_encode(
    value: FlazshSlice,
    bytes: *mut u8,
    capacity: usize,
    offset: *mut usize,
) -> Status {
    status((|| {
        if value.len > codec::ENV_LIMIT || capacity > codec::ENV_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[
            Region::of(value.data, value.len)?,
            Region::of(bytes, capacity)?,
            Region::of(offset, 1)?,
        ])?;
        // SAFETY: `offset` was checked non-null, aligned and disjoint; the caller guarantees it is initialized.
        let start = unsafe { ptr::read(offset) };
        // SAFETY: `disjoint` verified `value`, `bytes` and `offset` do not overlap; the caller guarantees `value` is readable, `bytes` writable for `capacity`.
        let end = codec::netstring_encode(
            unsafe { input(value.data.cast(), value.len) },
            unsafe { output(bytes, capacity) },
            start,
        )?;
        // SAFETY: `offset` is valid, aligned, writable and disjoint from the buffers (checked above).
        unsafe { ptr::write(offset, end) };
        Ok(())
    })())
}

/// # Safety
/// Same valid/disjoint span and initialized offset contract as netstring_encode.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_span_copy(
    value: FlazshSlice,
    bytes: *mut u8,
    capacity: usize,
    offset: *mut usize,
) -> Status {
    status((|| {
        if value.len > codec::ENV_LIMIT || capacity > codec::ENV_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[
            Region::of(value.data, value.len)?,
            Region::of(bytes, capacity)?,
            Region::of(offset, 1)?,
        ])?;
        // SAFETY: `offset` was checked non-null, aligned and disjoint; the caller guarantees it is initialized.
        let start = unsafe { ptr::read(offset) };
        // SAFETY: `disjoint` verified `value`, `bytes` and `offset` do not overlap; the caller guarantees `value` is readable, `bytes` writable for `capacity`.
        let end = codec::span_copy(
            unsafe { input(value.data.cast(), value.len) },
            unsafe { output(bytes, capacity) },
            start,
        )?;
        // SAFETY: `offset` is valid, aligned, writable and disjoint from the buffers (checked above).
        unsafe { ptr::write(offset, end) };
        Ok(())
    })())
}

/// # Safety
/// Buffer is writable for capacity bytes; length is initialized writable metadata
/// disjoint from the buffer. Only this helper allows overlapping source/dest by
/// owning one mutable slice and using checked memmove semantics internally.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_buffer_consume(
    bytes: *mut u8,
    capacity: usize,
    length: *mut usize,
    consumed: usize,
) -> Status {
    status((|| {
        if capacity > codec::ENV_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[Region::of(bytes, capacity)?, Region::of(length, 1)?])?;
        // SAFETY: `length` was checked non-null, aligned and disjoint from `bytes`; the caller guarantees it is initialized.
        let used = unsafe { ptr::read(length) };
        // SAFETY: `bytes` was checked non-null, aligned and disjoint from `length`; the caller guarantees `capacity` writable bytes, so the unique `&mut` aliases nothing.
        let remaining = codec::buffer_consume(unsafe { output(bytes, capacity) }, used, consumed)?;
        // SAFETY: `length` is valid, aligned, writable and disjoint from `bytes` (checked above).
        unsafe { ptr::write(length, remaining) };
        Ok(())
    })())
}

/// # Safety
/// Offset is initialized and writable; field is writable (may be uninitialized).
/// Both are disjoint from input/each other. A successful field borrows input.
#[no_mangle]
pub unsafe extern "C" fn flazsh_core_netstring_take(
    bytes: FlazshSlice,
    offset: *mut usize,
    field: *mut FlazshSlice,
) -> Status {
    status((|| {
        if bytes.len > codec::ENV_LIMIT {
            return Err(Status::Limit);
        }
        disjoint(&[
            Region::of(bytes.data, bytes.len)?,
            Region::of(offset, 1)?,
            Region::of(field, 1)?,
        ])?;
        // SAFETY: `offset` was checked non-null, aligned and disjoint; the caller guarantees it is initialized.
        let start = unsafe { ptr::read(offset) };
        // SAFETY: `bytes.data` span was checked by `Region::of`/`disjoint`; the caller guarantees it is readable for `bytes.len`.
        let (value, end) =
            codec::netstring_take(unsafe { input(bytes.data.cast(), bytes.len) }, start)?;
        // SAFETY: `field` and `offset` were checked non-null, aligned and disjoint from each other and the input; the caller guarantees both are writable.
        unsafe {
            ptr::write(
                field,
                FlazshSlice {
                    data: value.as_ptr().cast(),
                    len: value.len(),
                },
            );
            ptr::write(offset, end);
        }
        Ok(())
    })())
}
