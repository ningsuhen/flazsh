//! Checked slice-only algorithms. No heap, raw pointers, clocks or foreign APIs.
#![forbid(unsafe_code)]

pub const PAYLOAD_LIMIT: usize = 8192;
pub const HEADER_LIMIT: usize = 128;
pub const OP_LIMIT: usize = 32;
pub const FIELD_LIMIT: usize = 64;
pub const RX_LIMIT: usize = 16384;
pub const TX_LIMIT: usize = 32768;
pub const ENV_LIMIT: usize = 256 * 1024;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    NeedMore = 1,
    Invalid = 2,
    Limit = 3,
    Overflow = 4,
    NoSpace = 5,
    BadArgument = 6,
}
pub type Result<T> = core::result::Result<T, Status>;

pub fn decimal(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() {
        return Err(Status::Invalid);
    }
    let mut value = 0u64;
    for byte in bytes {
        let digit = byte
            .checked_sub(b'0')
            .filter(|digit| *digit <= 9)
            .ok_or(Status::Invalid)?;
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(digit)))
            .ok_or(Status::Overflow)?;
    }
    Ok(value)
}

fn digits(mut value: usize) -> usize {
    let mut count = 1;
    while value >= 10 {
        value /= 10;
        count += 1;
    }
    count
}

fn valid_operation(operation: &[u8]) -> bool {
    !operation.is_empty()
        && operation.len() <= OP_LIMIT
        && operation
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
}

#[derive(Clone, Copy, Default)]
struct Span {
    start: usize,
    len: usize,
}

pub struct FrameView<'a> {
    input: &'a [u8],
    request: u64,
    consumed: usize,
    operation: Span,
    fields: [Span; FIELD_LIMIT],
    count: usize,
}
impl<'a> FrameView<'a> {
    pub fn request(&self) -> u64 {
        self.request
    }
    pub fn consumed(&self) -> usize {
        self.consumed
    }
    pub fn field_count(&self) -> usize {
        self.count
    }
    pub fn operation(&self) -> Option<&'a [u8]> {
        self.input
            .get(self.operation.start..self.operation.start.checked_add(self.operation.len)?)
    }
    pub fn field(&self, index: usize) -> Option<&'a [u8]> {
        if index >= self.count {
            return None;
        }
        let span = self.fields.get(index)?;
        self.input
            .get(span.start..span.start.checked_add(span.len)?)
    }
}

/// Parse one frame and borrow its bytes. A coalesced tail belongs to the caller.
pub fn decode(input: &[u8]) -> Result<FrameView<'_>> {
    if input.len() > RX_LIMIT {
        return Err(Status::Limit);
    }
    let newline = match input.iter().position(|byte| *byte == b'\n') {
        Some(newline) => newline,
        None => {
            return Err(if input.len() > HEADER_LIMIT {
                Status::Invalid
            } else {
                Status::NeedMore
            })
        }
    };
    if newline > HEADER_LIMIT {
        return Err(Status::Limit);
    }
    let header = input.get(..newline).ok_or(Status::Invalid)?;
    let first = header
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or(Status::Invalid)?;
    let request_start = first.checked_add(1).ok_or(Status::Overflow)?;
    let tail = header.get(request_start..).ok_or(Status::Invalid)?;
    let second = request_start
        .checked_add(
            tail.iter()
                .position(|byte| *byte == b'\t')
                .ok_or(Status::Invalid)?,
        )
        .ok_or(Status::Overflow)?;
    let payload = decimal(header.get(..first).ok_or(Status::Invalid)?)?;
    if payload > PAYLOAD_LIMIT as u64 {
        return Err(Status::Limit);
    }
    let request = decimal(header.get(request_start..second).ok_or(Status::Invalid)?)?;
    let operation_start = second.checked_add(1).ok_or(Status::Overflow)?;
    let operation = header.get(operation_start..).ok_or(Status::Invalid)?;
    if !valid_operation(operation) {
        return Err(Status::Invalid);
    }
    let payload_start = newline.checked_add(1).ok_or(Status::Overflow)?;
    let consumed = payload_start
        .checked_add(usize::try_from(payload).map_err(|_| Status::Overflow)?)
        .ok_or(Status::Overflow)?;
    if input.len() < consumed {
        return Err(Status::NeedMore);
    }
    let body = input.get(payload_start..consumed).ok_or(Status::Invalid)?;
    let mut fields = [Span::default(); FIELD_LIMIT];
    let mut position = 0usize;
    let mut count = 0usize;
    while position < body.len() {
        let remaining = body.get(position..).ok_or(Status::Invalid)?;
        let tab = position
            .checked_add(
                remaining
                    .iter()
                    .position(|byte| *byte == b'\t')
                    .ok_or(Status::Invalid)?,
            )
            .ok_or(Status::Overflow)?;
        let len = decimal(body.get(position..tab).ok_or(Status::Invalid)?)?;
        let start = tab.checked_add(1).ok_or(Status::Overflow)?;
        if len > body.len().checked_sub(start).ok_or(Status::Invalid)? as u64 {
            return Err(Status::Invalid);
        }
        let len = usize::try_from(len).map_err(|_| Status::Overflow)?;
        let slot = fields.get_mut(count).ok_or(Status::Limit)?;
        *slot = Span {
            start: payload_start.checked_add(start).ok_or(Status::Overflow)?,
            len,
        };
        count += 1;
        position = start.checked_add(len).ok_or(Status::Overflow)?;
    }
    Ok(FrameView {
        input,
        request,
        consumed,
        operation: Span {
            start: operation_start,
            len: operation.len(),
        },
        fields,
        count,
    })
}

struct Writer<'a> {
    output: &'a mut [u8],
    position: usize,
}
impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let end = self
            .position
            .checked_add(bytes.len())
            .ok_or(Status::Overflow)?;
        let output = self
            .output
            .get_mut(self.position..end)
            .ok_or(Status::NoSpace)?;
        for (target, byte) in output.iter_mut().zip(bytes) {
            *target = *byte;
        }
        self.position = end;
        Ok(())
    }
    fn decimal(&mut self, mut value: u64) -> Result<()> {
        let mut bytes = [0u8; 20];
        let mut start = bytes.len();
        loop {
            start = start.checked_sub(1).ok_or(Status::Overflow)?;
            *bytes.get_mut(start).ok_or(Status::Overflow)? = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.bytes(bytes.get(start..).ok_or(Status::Overflow)?)
    }
}

fn frame_size(request: u64, operation: &[u8], fields: &[&[u8]]) -> Result<(usize, usize)> {
    if !valid_operation(operation) {
        return Err(Status::Invalid);
    }
    if fields.len() > FIELD_LIMIT {
        return Err(Status::Limit);
    }
    let mut payload = 0usize;
    for field in fields {
        if field.len() > PAYLOAD_LIMIT {
            return Err(Status::Limit);
        }
        payload = payload
            .checked_add(digits(field.len()))
            .and_then(|value| value.checked_add(1))
            .and_then(|value| value.checked_add(field.len()))
            .ok_or(Status::Overflow)?;
        if payload > PAYLOAD_LIMIT {
            return Err(Status::Limit);
        }
    }
    // Request IDs remain u64 even on a 32-bit C ABI.
    let mut request_value = request;
    let mut request_digits = 1;
    while request_value >= 10 {
        request_value /= 10;
        request_digits += 1;
    }
    let header = digits(payload)
        .checked_add(request_digits)
        .and_then(|value| value.checked_add(operation.len()))
        .and_then(|value| value.checked_add(3))
        .ok_or(Status::Overflow)?;
    if header.checked_sub(1).ok_or(Status::Overflow)? > HEADER_LIMIT {
        return Err(Status::Limit);
    }
    Ok((
        payload,
        header.checked_add(payload).ok_or(Status::Overflow)?,
    ))
}

/// Preflight every input/capacity before writing. Error leaves output unchanged.
pub fn encode(
    request: u64,
    operation: &[u8],
    fields: &[&[u8]],
    output: &mut [u8],
) -> Result<usize> {
    let (payload, needed) = frame_size(request, operation, fields)?;
    if needed > output.len() {
        return Err(Status::NoSpace);
    }
    let mut writer = Writer {
        output,
        position: 0,
    };
    writer.decimal(payload as u64)?;
    writer.bytes(b"\t")?;
    writer.decimal(request)?;
    writer.bytes(b"\t")?;
    writer.bytes(operation)?;
    writer.bytes(b"\n")?;
    for field in fields {
        writer.decimal(field.len() as u64)?;
        writer.bytes(b"\t")?;
        writer.bytes(field)?;
    }
    Ok(writer.position)
}

pub fn netstring_size(length: usize) -> Result<usize> {
    length
        .checked_add(digits(length))
        .and_then(|value| value.checked_add(2))
        .ok_or(Status::Overflow)
}

/// Copy into a checked caller-owned span, advancing only after complete success.
pub fn span_copy(value: &[u8], output: &mut [u8], offset: usize) -> Result<usize> {
    if offset > output.len() {
        return Err(Status::BadArgument);
    }
    let end = offset.checked_add(value.len()).ok_or(Status::Overflow)?;
    if end > output.len() {
        return Err(Status::NoSpace);
    }
    let mut writer = Writer {
        output,
        position: offset,
    };
    writer.bytes(value)?;
    Ok(writer.position)
}

/// Compact an owned buffer with memmove semantics after checking both lengths.
pub fn buffer_consume(buffer: &mut [u8], length: usize, consumed: usize) -> Result<usize> {
    if length > buffer.len() || consumed > length {
        return Err(Status::BadArgument);
    }
    let remaining = length.checked_sub(consumed).ok_or(Status::BadArgument)?;
    buffer.copy_within(consumed..length, 0);
    Ok(remaining)
}

pub fn netstring_encode(value: &[u8], output: &mut [u8], offset: usize) -> Result<usize> {
    let length = u64::try_from(value.len()).map_err(|_| Status::Overflow)?;
    if offset > output.len() {
        return Err(Status::BadArgument);
    }
    let end = offset
        .checked_add(netstring_size(value.len())?)
        .ok_or(Status::Overflow)?;
    if end > output.len() {
        return Err(Status::NoSpace);
    }
    let mut writer = Writer {
        output,
        position: offset,
    };
    writer.decimal(length)?;
    writer.bytes(b":")?;
    writer.bytes(value)?;
    writer.bytes(b",")?;
    Ok(writer.position)
}

pub fn netstring_take(input: &[u8], offset: usize) -> Result<(&[u8], usize)> {
    if input.len() > ENV_LIMIT {
        return Err(Status::Limit);
    }
    let tail = input.get(offset..).ok_or(Status::BadArgument)?;
    let mut count = 0usize;
    let colon = loop {
        let byte = *tail.get(count).ok_or(Status::NeedMore)?;
        if byte == b':' {
            break count;
        }
        if count >= 6 {
            return Err(Status::Limit);
        }
        if !byte.is_ascii_digit() {
            return Err(Status::Invalid);
        }
        count += 1;
    };
    let length = decimal(tail.get(..colon).ok_or(Status::Invalid)?)?;
    let start = offset
        .checked_add(colon)
        .and_then(|value| value.checked_add(1))
        .ok_or(Status::Overflow)?;
    let end = start
        .checked_add(usize::try_from(length).map_err(|_| Status::Overflow)?)
        .ok_or(Status::Overflow)?;
    let terminator = *input.get(end).ok_or(Status::NeedMore)?;
    if terminator != b',' {
        return Err(Status::Invalid);
    }
    Ok((
        input.get(start..end).ok_or(Status::Invalid)?,
        end.checked_add(1).ok_or(Status::Overflow)?,
    ))
}
