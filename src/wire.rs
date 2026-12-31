//! Just enough of protobuf to read a few fields of virtax's records.

/// One field: its number, and its bytes or its number's value.
pub enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

pub fn fields(mut raw: &[u8]) -> impl Iterator<Item = (u32, Value<'_>)> {
    fn varint(raw: &mut &[u8]) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (first, rest) = raw.split_first()?;
            *raw = rest;
            value |= u64::from(first & 0x7f) << shift;
            if first & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    std::iter::from_fn(move || {
        let tag = varint(&mut raw)?;
        let mut take = |length: usize| {
            let (part, rest) = raw.split_at_checked(length)?;
            raw = rest;
            Some(part)
        };
        let value = match tag & 7 {
            0 => Value::Number(varint(&mut raw)?),
            1 => Value::Number(u64::from_le_bytes(take(8)?.try_into().ok()?)),
            5 => Value::Number(u64::from(u32::from_le_bytes(take(4)?.try_into().ok()?))),
            2 => {
                let length = usize::try_from(varint(&mut raw)?).ok()?;
                let (part, rest) = raw.split_at_checked(length)?;
                raw = rest;
                Value::Bytes(part)
            }
            _ => return None,
        };
        Some((u32::try_from(tag >> 3).ok()?, value))
    })
}

pub fn all<'a>(raw: &'a [u8], number: u32) -> impl Iterator<Item = &'a [u8]> {
    fields(raw).filter_map(move |(n, value)| match value {
        Value::Bytes(bytes) if n == number => Some(bytes),
        _ => None,
    })
}

pub fn bytes(raw: &[u8], number: u32) -> &[u8] {
    all(raw, number).last().unwrap_or(&[])
}

pub fn text(raw: &[u8], number: u32) -> String {
    String::from_utf8_lossy(bytes(raw, number)).into_owned()
}

pub fn number(raw: &[u8], number: u32) -> u64 {
    fields(raw).filter_map(|(n, value)| if let (true, Value::Number(v)) = (n == number, value) { Some(v) } else { None }).last().unwrap_or(0)
}
