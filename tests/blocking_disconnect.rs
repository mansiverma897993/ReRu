#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}

fn blocked(server: &Server, args: &[&[u8]]) -> TcpStream {
    let mut socket = server.connect().unwrap();
    let mut request = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        request.extend(format!("${}\r\n", arg.len()).as_bytes());
        request.extend(*arg);
        request.extend(b"\r\n");
    }
    socket.write_all(&request).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    socket
}

fn disconnect(socket: TcpStream) {
    socket.shutdown(Shutdown::Both).unwrap();
    drop(socket);
}

fn wait_for_one_client(observer: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Bulk(Some(info)) = observer.call(&[b"INFO", b"clients"]) else {
            panic!("INFO clients did not return a bulk string");
        };
        if info
            .windows(b"connected_clients:1\r\n".len())
            .any(|window| window == b"connected_clients:1\r\n")
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "blocking client threads did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn disconnected_list_waiters_do_not_steal_pushed_items() {
    let server = Server::start();
    let mut writer = Client::new(&server);

    for command in [
        vec![b"BLPOP".as_slice(), b"queue", b"0"],
        vec![b"BRPOP".as_slice(), b"queue", b"0"],
        vec![b"BLMPOP".as_slice(), b"0", b"1", b"queue", b"LEFT"],
        vec![
            b"BLMOVE".as_slice(),
            b"queue",
            b"destination",
            b"LEFT",
            b"RIGHT",
            b"0",
        ],
    ] {
        disconnect(blocked(&server, &command));
        assert_eq!(writer.call(&[b"RPUSH", b"queue", b"job"]), integer(1));
        assert_eq!(writer.call(&[b"LPOP", b"queue"]), bulk(b"job"));
        assert_eq!(writer.call(&[b"LLEN", b"destination"]), integer(0));
        wait_for_one_client(&mut writer);
    }
}

#[test]
fn disconnected_sorted_waiters_do_not_steal_added_members() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    for command in [
        vec![b"BZPOPMIN".as_slice(), b"queue", b"0"],
        vec![b"BZPOPMAX".as_slice(), b"queue", b"0"],
        vec![b"BZMPOP".as_slice(), b"0", b"1", b"queue", b"MIN"],
    ] {
        disconnect(blocked(&server, &command));
        assert_eq!(writer.call(&[b"ZADD", b"queue", b"1", b"job"]), integer(1));
        assert_eq!(
            writer.call(&[b"ZPOPMIN", b"queue"]),
            array(vec![bulk(b"job"), bulk(b"1")])
        );
        wait_for_one_client(&mut writer);
    }
}

#[test]
fn disconnected_stream_waiters_do_not_claim_new_entries() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    assert_eq!(
        writer.call(&[b"XGROUP", b"CREATE", b"stream", b"group", b"0", b"MKSTREAM"]),
        ok()
    );
    disconnect(blocked(
        &server,
        &[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"stream", b"0-0"],
    ));
    disconnect(blocked(
        &server,
        &[
            b"XREADGROUP",
            b"GROUP",
            b"group",
            b"dead",
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"stream",
            b">",
        ],
    ));
    assert_eq!(
        writer.call(&[b"XADD", b"stream", b"1-0", b"field", b"value"]),
        bulk(b"1-0")
    );
    assert_eq!(
        writer.call(&[b"XREAD", b"STREAMS", b"stream", b"0-0"]),
        array(vec![array(vec![
            bulk(b"stream"),
            array(vec![array(vec![
                bulk(b"1-0"),
                array(vec![bulk(b"field"), bulk(b"value")]),
            ])]),
        ])])
    );
    assert_eq!(
        writer.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"group",
            b"alive",
            b"BLOCK",
            b"200",
            b"STREAMS",
            b"stream",
            b">",
        ]),
        array(vec![array(vec![
            bulk(b"stream"),
            array(vec![array(vec![
                bulk(b"1-0"),
                array(vec![bulk(b"field"), bulk(b"value")]),
            ])]),
        ])])
    );
    wait_for_one_client(&mut writer);
}

#[test]
fn repeated_block_and_disconnect_releases_client_threads() {
    let server = Server::start_with(&["--maxclients", "8"]);
    let mut observer = Client::new(&server);
    for _ in 0..100 {
        disconnect(blocked(&server, &[b"BLPOP", b"missing", b"0"]));
    }
    wait_for_one_client(&mut observer);
    assert_eq!(observer.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
}

fn request(args: &[&[u8]]) -> Vec<u8> {
    let mut request = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        request.extend(format!("${}\r\n", arg.len()).as_bytes());
        request.extend(*arg);
        request.extend(b"\r\n");
    }
    request
}

fn wait_until_blocked(observer: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Bulk(Some(info)) = observer.call(&[b"INFO", b"clients"]) else {
            panic!("INFO clients did not return a bulk string");
        };
        if String::from_utf8(info)
            .unwrap()
            .contains("blocked_clients:1\r\n")
        {
            return;
        }
        assert!(Instant::now() < deadline, "the client did not block");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const INPUT_LIMIT: usize = 1024 * 1024;

// Size the whole RESP command, including the bulk length and trailing CRLF.
fn queue_set(worker: &mut Client, bytes: usize) {
    let mut value = vec![b'x'; bytes];
    let overhead = request(&[b"SET", b"after-close", &value]).len() - bytes;
    value.truncate(bytes - overhead);
    let command = [b"SET".as_slice(), b"after-close", &value];
    assert_eq!(request(&command).len(), bytes);
    worker.send(&command);
}

/// Exercise both a short pipeline hiding a FIN and one just over the limit.
fn block_then_send_and_disconnect(server: &Server, observer: &mut Client, args: &[&[u8]]) {
    for bytes in [64, INPUT_LIMIT + 1] {
        let mut worker = Client::new(server);
        worker.send(args);
        wait_until_blocked(observer);
        queue_set(&mut worker, bytes);
        drop(worker);
        wait_for_one_client(observer);
    }
}

#[test]
fn unread_commands_do_not_hide_a_disconnect_from_list_and_sorted_set_waiters() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    for command in [
        vec![b"BLPOP".as_slice(), b"list", b"0"],
        vec![b"BRPOP".as_slice(), b"list", b"0"],
        vec![b"BLMPOP".as_slice(), b"0", b"1", b"list", b"LEFT"],
        vec![
            b"BLMOVE".as_slice(),
            b"list",
            b"destination",
            b"LEFT",
            b"RIGHT",
            b"0",
        ],
    ] {
        block_then_send_and_disconnect(&server, &mut writer, &command);
        assert_eq!(writer.call(&[b"RPUSH", b"list", b"job"]), integer(1));
        assert_eq!(writer.call(&[b"LPOP", b"list"]), bulk(b"job"));
        assert_eq!(writer.call(&[b"LLEN", b"destination"]), integer(0));
    }
    for command in [
        vec![b"BZPOPMIN".as_slice(), b"zset", b"0"],
        vec![b"BZPOPMAX".as_slice(), b"zset", b"0"],
        vec![b"BZMPOP".as_slice(), b"0", b"1", b"zset", b"MIN"],
    ] {
        block_then_send_and_disconnect(&server, &mut writer, &command);
        assert_eq!(writer.call(&[b"ZADD", b"zset", b"1", b"job"]), integer(1));
        assert_eq!(
            writer.call(&[b"ZPOPMIN", b"zset"]),
            array(vec![bulk(b"job"), bulk(b"1")])
        );
    }
    // Commands behind the blocked one must not run after the client has gone.
    assert_eq!(writer.call(&[b"EXISTS", b"after-close"]), integer(0));
}

#[test]
fn unread_commands_do_not_hide_a_disconnect_from_stream_waiters() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    assert_eq!(
        writer.call(&[b"XGROUP", b"CREATE", b"stream", b"group", b"0", b"MKSTREAM"]),
        ok()
    );
    block_then_send_and_disconnect(
        &server,
        &mut writer,
        &[
            b"XREADGROUP",
            b"GROUP",
            b"group",
            b"dead",
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"stream",
            b">",
        ],
    );
    assert_eq!(
        writer.call(&[b"XADD", b"stream", b"1-0", b"field", b"value"]),
        bulk(b"1-0")
    );
    let Reply::Array(Some(pending)) = writer.call(&[b"XPENDING", b"stream", b"group"]) else {
        panic!("expected an XPENDING summary");
    };
    assert_eq!(pending[0], integer(0));
    assert_eq!(writer.call(&[b"EXISTS", b"after-close"]), integer(0));
}

#[test]
fn commands_sent_while_blocked_run_in_order_after_the_reply() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    for (count, payload) in [(500, 10), (40, 24_000)] {
        let mut worker = Client::new(&server);
        worker.send(&[b"BLPOP", b"queue", b"0"]);
        wait_until_blocked(&mut writer);
        let value = vec![b'x'; payload];
        let sender = std::thread::spawn(move || {
            for index in 0..count {
                worker.send(&[b"ECHO", format!("{index}:").as_bytes()]);
                worker.send(&[b"SET", b"value", &value]);
            }
            worker
        });
        // Let the server see part of the batch before the wait ends.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(writer.call(&[b"RPUSH", b"queue", b"job"]), integer(1));
        let mut worker = sender.join().unwrap();
        assert_eq!(worker.read(), array(vec![bulk(b"queue"), bulk(b"job")]));
        for index in 0..count {
            assert_eq!(worker.read(), bulk(format!("{index}:").as_bytes()));
            assert_eq!(worker.read(), ok());
        }
    }
}

#[test]
fn a_blocked_client_that_keeps_sending_does_not_stall_others() {
    let server = Server::start();
    let mut observer = Client::new(&server);
    for command in [
        vec![b"BLPOP".as_slice(), b"queue", b"0"],
        vec![
            b"XREAD".as_slice(),
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"s",
            b"0-0",
        ],
    ] {
        let mut socket = blocked(&server, &command);
        wait_until_blocked(&mut observer);
        socket.set_nodelay(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = std::sync::Arc::clone(&stop);
        let sender = std::thread::spawn(move || {
            socket
                .write_all(b"*2\r\n$4\r\nECHO\r\n$900000\r\n")
                .unwrap();
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                socket.write_all(b"x").unwrap();
                // Slower than the server reads, but faster than its read timeout.
                let next = Instant::now() + Duration::from_micros(300);
                while Instant::now() < next {
                    std::hint::spin_loop();
                }
            }
            socket
        });
        std::thread::sleep(Duration::from_millis(50));
        // A stalled server exceeds the client's two-second read timeout.
        for _ in 0..50 {
            assert_eq!(observer.call(&[b"GET", b"key"]), Reply::Bulk(None));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        disconnect(sender.join().unwrap());
        wait_for_one_client(&mut observer);
    }
}

#[test]
fn a_live_client_can_queue_exactly_one_mib_while_blocked() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut worker = Client::new(&server);
    worker.send(&[b"BLPOP", b"queue", b"0"]);
    wait_until_blocked(&mut writer);
    queue_set(&mut worker, INPUT_LIMIT);
    assert_eq!(writer.call(&[b"EXISTS", b"after-close"]), integer(0));
    assert_eq!(writer.call(&[b"RPUSH", b"queue", b"job"]), integer(1));
    assert_eq!(worker.read(), array(vec![bulk(b"queue"), bulk(b"job")]));
    assert_eq!(worker.read(), ok());
    assert_eq!(writer.call(&[b"EXISTS", b"after-close"]), integer(1));
}

#[test]
fn one_byte_over_the_limit_cancels_the_wait_even_without_a_disconnect() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut worker = Client::new(&server);
    worker.send(&[b"BLPOP", b"queue", b"0"]);
    wait_until_blocked(&mut writer);
    queue_set(&mut worker, INPUT_LIMIT + 1);
    worker.assert_closed();
    wait_for_one_client(&mut writer);
    assert_eq!(writer.call(&[b"EXISTS", b"after-close"]), integer(0));
    assert_eq!(writer.call(&[b"RPUSH", b"queue", b"job"]), integer(1));
    assert_eq!(writer.call(&[b"LPOP", b"queue"]), bulk(b"job"));
    let logs = server.logs();
    assert!(!logs.contains("client error:"), "{logs}");
}
