//! Length-delimited wire primitives for Bazel's proto3 worker_protocol.proto.
//! Vendored in the standalone drivers so each checkout builds independently.
use std::io::{self, ErrorKind::InvalidData, Read};

fn invalid(message: &str) -> io::Error {
    io::Error::new(InvalidData, message)
}

fn varint(input: &mut impl Read) -> io::Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let mut b = [0];
        input.read_exact(&mut b)?;
        if shift == 63 && b[0] > 1 {
            return Err(invalid("protobuf varint overflow"));
        }
        n |= u64::from(b[0] & 127) << shift;
        if b[0] < 128 {
            return Ok(n);
        }
    }
    Err(invalid("invalid protobuf varint"))
}

/// EOF is clean only between messages. Empty messages encode all defaults.
pub fn read(input: &mut impl io::BufRead, limit: usize) -> io::Result<Option<Vec<u8>>> {
    if input.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let length = varint(input)?;
    if length > limit as u64 {
        return Err(invalid("oversized protobuf message"));
    }
    let mut body = vec![0; length as usize];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

fn push(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push((n as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

pub fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    push(&mut out, body.len() as u64);
    out.extend_from_slice(body);
    out
}

pub fn string(out: &mut Vec<u8>, field: u32, value: &str) {
    push(out, (u64::from(field) << 3) | 2);
    push(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

pub fn int32(out: &mut Vec<u8>, field: u32, n: i32) {
    if n != 0 {
        push(out, u64::from(field) << 3);
        push(out, n as u64);
    }
}

fn take<'a>(input: &mut &'a [u8], n: u64) -> io::Result<&'a [u8]> {
    if n > input.len() as u64 {
        return Err(invalid("truncated protobuf field"));
    }
    let (head, tail) = input.split_at(n as usize);
    *input = tail;
    Ok(head)
}

pub enum Field<'a> {
    Varint(u32, u64),
    Bytes(u32, &'a [u8]),
    Unknown,
}

pub fn next<'a>(input: &mut &'a [u8]) -> io::Result<Option<Field<'a>>> {
    if input.is_empty() {
        return Ok(None);
    }
    // Ignore added fields, including nested unknown groups, with bounded depth.
    let mut groups = Vec::new();
    loop {
        let key = varint(input)?;
        if !(8..=u32::MAX as u64).contains(&key) {
            return Err(invalid("invalid protobuf key"));
        }
        let field = (key >> 3) as u32;
        let value = match key & 7 {
            0 => Field::Varint(field, varint(input)?),
            1 => {
                take(input, 8)?;
                Field::Unknown
            }
            2 => {
                let length = varint(input)?;
                Field::Bytes(field, take(input, length)?)
            }
            3 if groups.len() < 64 => {
                groups.push(field);
                Field::Unknown
            }
            4 if groups.pop() == Some(field) => Field::Unknown,
            5 => {
                take(input, 4)?;
                Field::Unknown
            }
            _ => return Err(invalid("invalid protobuf wire type or group")),
        };
        if groups.is_empty() {
            return Ok(Some(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimited_messages_handle_newlines_and_zero_lengths() {
        let mut data = Vec::new();
        for n in [0, 1, 10, 127, 128, 16383, 16384] {
            data.extend(frame(&vec![10; n]));
        }
        let mut stream = io::BufReader::with_capacity(1, data.as_slice());
        for n in [0, 1, 10, 127, 128, 16383, 16384] {
            assert_eq!(read(&mut stream, 16384).unwrap().unwrap(), vec![10; n]);
        }
        assert!(read(&mut stream, 100).unwrap().is_none());
    }

    #[test]
    fn rejects_overflow_truncation_and_invalid_fields() {
        for mut input in [&[128][..], &[3, 1, 2], &[128, 1], &[255; 10]] {
            assert!(read(&mut input, 127).is_err());
        }
        for mut input in [
            &[0][..],
            &[8],
            &[10, 4, 2],
            &[9, 1, 2],
            &[13, 1],
            &[11, 20],
            &[11; 65],
        ] {
            assert!(next(&mut input).is_err());
        }
    }

    #[test]
    fn unknown_groups_do_not_override_outer_fields() {
        let mut bytes = vec![43, 8, 0, 44];
        int32(&mut bytes, 1, -1);
        let mut input = bytes.as_slice();
        assert!(matches!(next(&mut input), Ok(Some(Field::Unknown))));
        assert!(matches!(
            next(&mut input),
            Ok(Some(Field::Varint(1, u64::MAX)))
        ));
        assert!(next(&mut input).unwrap().is_none());
    }
}
