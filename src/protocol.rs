// SPDX-License-Identifier: AGPL-3.0-only
use std::io::{self, BufRead, Read};

/// Largest bulk string and total argument bytes accepted in one client
/// command. This is below Redis's 512 MiB `proto-max-bulk-len` so a single
/// command always fits ReRu's 512 MiB snapshot, RDB, and replication frames.
pub const MAX_BULK: usize = 256 * 1024 * 1024;
/// Largest number of arguments the parser accepts in one command. This is
/// ReRu's own cap, below Redis's INT_MAX argument count and 1 GiB query buffer.
pub const MAX_ARGS: usize = 1024 * 1024;

/// Reason text for a parser error, sent as `-ERR Protocol error: <reason>`.
pub fn error_reason(error: &io::Error) -> String {
    let text = error.to_string();
    let known = matches!(
        text.as_str(),
        "invalid bulk length" | "invalid multibulk length"
    ) || text.starts_with("expected '$', got ")
        || text.starts_with("expected '*', got ");
    if known {
        text
    } else {
        "invalid request".to_string()
    }
}

fn printable(byte: u8) -> char {
    if (0x20..=0x7e).contains(&byte) {
        byte as char
    } else {
        '?'
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn line<R: BufRead>(reader: &mut R, reason: &'static str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(65).read_until(b'\n', &mut bytes)?;
    if bytes.len() > 64 {
        return Err(invalid(reason));
    }
    // An unfinished line means the peer closed mid-frame; stay silent.
    if !bytes.ends_with(b"\n") {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    if !bytes.ends_with(b"\r\n") {
        return Err(invalid(reason));
    }
    bytes.truncate(bytes.len() - 2);
    Ok(bytes)
}

fn number(bytes: &[u8]) -> io::Result<usize> {
    parse_int(bytes)
        .filter(|value| *value >= 0)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| invalid("invalid bulk length"))
}

pub fn read_command<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<Vec<u8>>>> {
    read_command_with_limits(reader, MAX_ARGS, MAX_BULK, MAX_BULK)
}

pub(crate) fn read_command_with_limits<R: BufRead>(
    reader: &mut R,
    max_args: usize,
    max_bulk: usize,
    max_total: usize,
) -> io::Result<Option<Vec<Vec<u8>>>> {
    let first = reader.fill_buf()?;
    if first.is_empty() {
        return Ok(None);
    }
    let header = line(reader, "invalid multibulk length")?;
    if let Some(byte) = header.first().filter(|byte| **byte != b'*') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected '*', got '{}'", printable(*byte)),
        ));
    }
    if header.is_empty() {
        return Err(invalid("invalid multibulk length"));
    }
    let count = parse_int(&header[1..]).ok_or_else(|| invalid("invalid multibulk length"))?;
    if count <= 0 {
        // Redis ignores *0 and *-1 frames.
        return Ok(Some(Vec::new()));
    }
    let count = usize::try_from(count).map_err(|_| invalid("invalid multibulk length"))?;
    if count > max_args {
        return Err(invalid("invalid multibulk length"));
    }
    // Reserve at most 1024 slots; a hostile header must not allocate 25 MiB.
    let mut args = Vec::with_capacity(count.min(1024));
    let mut total_bytes = 0usize;
    for _ in 0..count {
        let header = line(reader, "invalid bulk length")?;
        if let Some(byte) = header.first().filter(|byte| **byte != b'$') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected '$', got '{}'", printable(*byte)),
            ));
        }
        if header.is_empty() {
            return Err(invalid("invalid bulk length"));
        }
        let len = number(&header[1..])?;
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| invalid("invalid bulk length"))?;
        if len > max_bulk || total_bytes > max_total {
            return Err(invalid("invalid bulk length"));
        }
        let mut value = vec![0; len];
        reader.read_exact(&mut value)?;
        let mut suffix = [0; 2];
        reader.read_exact(&mut suffix)?;
        if suffix != *b"\r\n" {
            return Err(invalid("invalid bulk length"));
        }
        args.push(value);
    }
    Ok(Some(args))
}

/// Parse an integer the way Redis's `string2ll` does: an optional `-`, no `+`,
/// no leading zeros unless the value is exactly `0`, and an `i64` range.
pub fn parse_int(bytes: &[u8]) -> Option<i64> {
    if bytes == b"0" {
        return Some(0);
    }
    let (negative, digits) = match bytes.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, bytes),
    };
    match digits.first() {
        Some(first) if (b'1'..=b'9').contains(first) => {}
        _ => return None,
    }
    let mut magnitude: i128 = 0;
    for byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        magnitude = magnitude
            .checked_mul(10)?
            .checked_add(i128::from(byte - b'0'))?;
    }
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// Scan cursors use Redis's lenient `strtoull` form, which accepts `+0`, `00`,
/// and `-0` (parsed as zero) but rejects other negatives.
pub fn parse_cursor(bytes: &[u8]) -> Option<usize> {
    usize::try_from(parse_cursor_u64(bytes)?).ok()
}

pub fn parse_cursor_u64(bytes: &[u8]) -> Option<u64> {
    if bytes == b"-0" {
        return Some(0);
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

const UNKNOWN_COMMAND_LIMIT: usize = 128;

pub fn error(message: &str) -> Vec<u8> {
    let message = message.replace(['\r', '\n'], " ");
    format!("-ERR {message}\r\n").into_bytes()
}

pub fn unknown_command(command: &[Vec<u8>]) -> Vec<u8> {
    let mut response = b"-ERR unknown command '".to_vec();
    if let Some(name) = command.first() {
        append_sanitized(&mut response, name, UNKNOWN_COMMAND_LIMIT);
    }
    response.push(b'\'');
    if command.len() > 1 {
        response.extend_from_slice(b", with args beginning with: ");
        let mut args_len = 0usize;
        for arg in &command[1..] {
            if args_len >= UNKNOWN_COMMAND_LIMIT {
                break;
            }
            let remaining = UNKNOWN_COMMAND_LIMIT - args_len;
            let start = response.len();
            response.push(b'\'');
            append_sanitized(&mut response, arg, remaining);
            response.extend_from_slice(b"' ");
            args_len += response.len() - start;
        }
    }
    response.extend_from_slice(b"\r\n");
    response
}

fn append_sanitized(out: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    let prefix = bytes
        .iter()
        .position(|&byte| byte == 0)
        .map_or(bytes, |end| &bytes[..end]);
    for &byte in &prefix[..prefix.len().min(limit)] {
        out.push(if matches!(byte, b'\r' | b'\n') {
            b' '
        } else {
            byte
        });
    }
}

pub fn unknown_subcommand(parent: &str, name: &[u8]) -> Vec<u8> {
    let name = name
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() && *byte != b'\'' {
                *byte as char
            } else {
                '?'
            }
        })
        .collect::<String>();
    error(&format!("unknown subcommand '{name}'. Try {parent} HELP."))
}

pub fn bulk(value: &[u8]) -> Vec<u8> {
    let mut response = format!("${}\r\n", value.len()).into_bytes();
    response.extend_from_slice(value);
    response.extend_from_slice(b"\r\n");
    response
}

pub fn array(values: &[Vec<u8>]) -> Vec<u8> {
    let mut response = format!("*{}\r\n", values.len()).into_bytes();
    for value in values {
        response.extend(bulk(value));
    }
    response
}

/// Encode trusted command help lines as a RESP array of simple strings.
pub fn help(lines: &[&str]) -> Vec<u8> {
    let mut reply = format!("*{}\r\n", lines.len());
    for line in lines {
        reply.push('+');
        reply.push_str(line);
        reply.push_str("\r\n");
    }
    reply.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rejects_oversized_header_without_reading_the_whole_input() {
        let input = vec![b'9'; 1_000_000];
        let mut reader = Cursor::new(input);
        let error = read_command(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.position(), 65);
    }

    #[test]
    fn parser_limits_are_redis_sized() {
        assert_eq!(MAX_ARGS, 1_048_576);
        assert_eq!(MAX_BULK, 256 * 1024 * 1024);
    }

    #[test]
    fn accepts_more_than_1024_arguments() {
        let input = format!("*1025\r\n{}", "$1\r\na\r\n".repeat(1025)).into_bytes();
        let mut reader = Cursor::new(input);
        let command = read_command(&mut reader).unwrap().unwrap();
        assert_eq!(command.len(), 1025);
    }

    #[test]
    fn replay_budget_relaxes_only_the_combined_length() {
        let frame = b"*2\r\n$4\r\nabcd\r\n$4\r\nefgh\r\n";
        assert!(read_command_with_limits(&mut &frame[..], 2, 4, 4).is_err());
        let args = read_command_with_limits(&mut &frame[..], 2, 4, 8)
            .unwrap()
            .unwrap();
        assert_eq!(args, [b"abcd", b"efgh"]);
        assert!(read_command_with_limits(&mut &frame[..], 2, 4, 7).is_err());
        let oversized = b"*1\r\n$5\r\nabcde\r\n";
        assert!(read_command_with_limits(&mut &oversized[..], 2, 4, 8).is_err());
    }

    #[test]
    fn rejects_counts_and_bulk_lengths_against_the_configured_limits() {
        let input = b"*3\r\n".to_vec();
        let mut reader = Cursor::new(input);
        let error = read_command_with_limits(&mut reader, 2, 100, 100).unwrap_err();
        assert_eq!(error.to_string(), "invalid multibulk length");

        let input = b"*1\r\n$101\r\n".to_vec();
        let mut reader = Cursor::new(input);
        let error = read_command_with_limits(&mut reader, 16, 100, 100).unwrap_err();
        assert_eq!(error.to_string(), "invalid bulk length");

        // Each argument fits, but the sum exceeds the configured total.
        let input = b"*2\r\n$60\r\n".to_vec();
        let mut payload = input;
        payload.extend(std::iter::repeat_n(b'x', 60));
        payload.extend_from_slice(b"\r\n$60\r\n");
        let mut reader = Cursor::new(payload);
        let error = read_command_with_limits(&mut reader, 16, 100, 100).unwrap_err();
        assert_eq!(error.to_string(), "invalid bulk length");
    }

    #[test]
    fn committed_fuzz_corpus_keeps_its_line_endings() {
        // The seed corpus is raw RESP bytes. If `.gitattributes` ever normalizes
        // CRLF to LF, these frames stop parsing. The corpus is not part of the
        // published package, so skip the check when it is absent.
        let corpus =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/resp_parser");
        if !corpus.is_dir() {
            return;
        }
        let read = |name: &str| std::fs::read(corpus.join(name)).unwrap();

        for (name, commands) in [
            ("array_ping", 1),
            ("array_set", 1),
            ("array_empty_bulk", 1),
            ("two_frames", 2),
        ] {
            let frame = read(name);
            let mut reader = Cursor::new(frame.as_slice());
            for _ in 0..commands {
                assert!(read_command(&mut reader).unwrap().is_some(), "{name}");
            }
            assert_eq!(reader.position() as usize, frame.len(), "{name}");
            assert!(read_command(&mut reader).unwrap().is_none(), "{name}");
        }

        for name in [
            "inline_ping",
            "inline_arguments",
            "truncated_bulk",
            "too_many_arguments",
        ] {
            let frame = read(name);
            let mut reader = Cursor::new(frame.as_slice());
            assert!(read_command(&mut reader).is_err(), "{name}");
        }
    }
}
