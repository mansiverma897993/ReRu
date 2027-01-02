#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[allow(dead_code)]
mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

fn send(frame: &[u8]) -> Vec<u8> {
    let server = common::Server::start();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(frame).unwrap();
    // Half-close so the server reaches EOF after the frame.
    stream.shutdown(Shutdown::Write).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            Err(error) => panic!("connection did not close: {error}"),
        }
    }
    bytes
}

#[test]
fn client_rejects_combined_length_one_byte_over_limit() {
    // GET fits, as does the key alone. Reject their sum before reading the key.
    let key_len = reru::protocol::MAX_BULK - 2;
    let frame = format!("*2\r\n$3\r\nGET\r\n${key_len}\r\n");
    assert_eq!(
        send(frame.as_bytes()),
        b"-ERR Protocol error: invalid bulk length\r\n"
    );
}

#[test]
fn malformed_frames_get_a_protocol_error_then_close() {
    for (frame, reply) in [
        (
            &b"*2\r\n$3\r\nGET\r\n$-1\r\n"[..],
            "-ERR Protocol error: invalid bulk length\r\n",
        ),
        (
            &b"*1\r\n+PING\r\n"[..],
            "-ERR Protocol error: expected '$', got '+'\r\n",
        ),
        (
            &b"PING\r\n"[..],
            "-ERR Protocol error: expected '*', got 'P'\r\n",
        ),
        (
            &b"*abc\r\n"[..],
            "-ERR Protocol error: invalid multibulk length\r\n",
        ),
        (
            &b"*999999999999\r\n"[..],
            "-ERR Protocol error: invalid multibulk length\r\n",
        ),
        (
            &[b"*", &[b'9'; 100][..], b"\r\n"].concat(),
            "-ERR Protocol error: invalid multibulk length\r\n",
        ),
    ] {
        assert_eq!(send(frame), reply.as_bytes(), "frame {frame:?}");
    }
}

#[test]
fn truncated_and_empty_frames_behave_like_redis() {
    // A peer that closes mid-frame gets no reply.
    assert_eq!(send(b"*1"), b"");
    assert_eq!(send(b"*1\r\n$4"), b"");
    assert_eq!(send(b""), b"");

    // Empty frames are ignored, including between pipelined commands.
    assert_eq!(send(b"*0\r\n*1\r\n$4\r\nPING\r\n"), b"+PONG\r\n");
    assert_eq!(send(b"*-1\r\n*1\r\n$4\r\nPING\r\n"), b"+PONG\r\n");
    assert_eq!(
        send(b"*0\r\n*-1\r\n*0\r\n*1\r\n$4\r\nPING\r\n"),
        b"+PONG\r\n"
    );
    assert_eq!(
        send(b"*1\r\n$4\r\nPING\r\n*0\r\n*1\r\n$4\r\nPING\r\n"),
        b"+PONG\r\n+PONG\r\n"
    );
}

fn resp(parts: &[&[u8]]) -> Vec<u8> {
    let mut frame = format!("*{}\r\n", parts.len()).into_bytes();
    for part in parts {
        frame.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        frame.extend_from_slice(part);
        frame.extend_from_slice(b"\r\n");
    }
    frame
}

#[test]
fn unknown_command_errors_include_name_and_bounded_args() {
    let long_name = [b'A'; 129];
    let long_arg = [b'x'; 130];
    let arg70_a = [b'a'; 70];
    let arg70_b = [b'b'; 70];
    let arg124 = [b'a'; 124];
    let arg125 = [b'a'; 125];

    let mut expected_long_name = b"-ERR unknown command '".to_vec();
    expected_long_name.extend_from_slice(&[b'A'; 128]);
    expected_long_name.extend_from_slice(b"'\r\n");

    let mut expected_long_arg = b"-ERR unknown command 'FOO', with args beginning with: '".to_vec();
    expected_long_arg.extend_from_slice(&[b'x'; 128]);
    expected_long_arg.extend_from_slice(b"' \r\n");

    let mut expected_two_long = b"-ERR unknown command 'FOO', with args beginning with: '".to_vec();
    expected_two_long.extend_from_slice(&arg70_a);
    expected_two_long.extend_from_slice(b"' '");
    expected_two_long.extend_from_slice(&[b'b'; 55]);
    expected_two_long.extend_from_slice(b"' \r\n");

    let mut expected_boundary_124 =
        b"-ERR unknown command 'FOO', with args beginning with: '".to_vec();
    expected_boundary_124.extend_from_slice(&arg124);
    expected_boundary_124.extend_from_slice(b"' 'x' \r\n");

    let mut expected_boundary_125 =
        b"-ERR unknown command 'FOO', with args beginning with: '".to_vec();
    expected_boundary_125.extend_from_slice(&arg125);
    expected_boundary_125.extend_from_slice(b"' \r\n");

    let cases: Vec<(Vec<&[u8]>, Vec<u8>)> = vec![
        (vec![b"FOO"], b"-ERR unknown command 'FOO'\r\n".to_vec()),
        (vec![b""], b"-ERR unknown command ''\r\n".to_vec()),
        (
            vec![b"FOO", b"a", b"b"],
            b"-ERR unknown command 'FOO', with args beginning with: 'a' 'b' \r\n".to_vec(),
        ),
        (
            vec![b"FOO", b"", b"a"],
            b"-ERR unknown command 'FOO', with args beginning with: '' 'a' \r\n".to_vec(),
        ),
        (vec![&long_name], expected_long_name),
        (vec![b"FOO", &long_arg], expected_long_arg),
        (vec![b"FOO", &arg70_a, &arg70_b], expected_two_long),
        (vec![b"FOO", &arg124, b"xyz"], expected_boundary_124),
        (vec![b"FOO", &arg125, b"xyz"], expected_boundary_125),
        (
            vec![b"FOO\r\nBAR"],
            b"-ERR unknown command 'FOO  BAR'\r\n".to_vec(),
        ),
        (
            vec![b"FOO", b"a\r\nb", b"c\nd"],
            b"-ERR unknown command 'FOO', with args beginning with: 'a  b' 'c d' \r\n".to_vec(),
        ),
        (
            vec![b"F\xffO", b"a\xfe\xfdb"],
            b"-ERR unknown command 'F\xffO', with args beginning with: 'a\xfe\xfdb' \r\n".to_vec(),
        ),
        (
            vec![b"F\x00O", b"a\x00b", b"c"],
            b"-ERR unknown command 'F', with args beginning with: 'a' 'c' \r\n".to_vec(),
        ),
    ];

    for (cmd, expected) in cases {
        let mut pipelined = resp(&cmd);
        pipelined.extend_from_slice(&resp(&[b"PING"]));
        let mut want = expected;
        want.extend_from_slice(b"+PONG\r\n");
        assert_eq!(send(&pipelined), want, "command {cmd:?}");
    }

    // Queue-time unknown command inside MULTI produces the same reply and aborts EXEC.
    let mut multi = resp(&[b"MULTI"]);
    multi.extend_from_slice(&resp(&[b"SET", b"k", b"v"]));
    multi.extend_from_slice(&resp(&[b"FOO", b"a\r\nb", b"c"]));
    multi.extend_from_slice(&resp(&[b"EXEC"]));
    multi.extend_from_slice(&resp(&[b"GET", b"k"]));
    let expected_multi = concat!(
        "+OK\r\n",
        "+QUEUED\r\n",
        "-ERR unknown command 'FOO', with args beginning with: 'a  b' 'c' \r\n",
        "-EXECABORT Transaction discarded because of previous errors.\r\n",
        "$-1\r\n",
    );
    assert_eq!(send(&multi), expected_multi.as_bytes());
}
