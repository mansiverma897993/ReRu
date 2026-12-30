// SPDX-License-Identifier: AGPL-3.0-only
#[path = "../tests/common/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../tests/common/mod.rs"]
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use criterion::measurement::WallTime;
use criterion::{criterion_group, criterion_main, BenchmarkGroup, Criterion, Throughput};
use std::time::{Duration, Instant};

const PAYLOAD: &[u8] = &[b'x'; 64];
const BASELINE_SIZE: i64 = 128;
const RANGE_SIZE: i64 = 32;

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}

fn seed(client: &mut Client) {
    assert_eq!(client.call(&[b"SET", b"string", PAYLOAD]), ok());
    for index in 1..=BASELINE_SIZE {
        let number = index.to_string();
        let id = format!("{index}-0");
        assert_eq!(client.call(&[b"RPUSH", b"list", PAYLOAD]), integer(index));
        assert_eq!(
            client.call(&[b"ZADD", b"sorted", number.as_bytes(), number.as_bytes()]),
            integer(1)
        );
        assert_eq!(
            client.call(&[b"XADD", b"stream", id.as_bytes(), b"field", PAYLOAD]),
            bulk(id.as_bytes())
        );
    }
}

fn measure(
    group: &mut BenchmarkGroup<'_, WallTime>,
    client: &mut Client,
    name: &str,
    command: &[&[u8]],
    mut check_and_reset: impl FnMut(&mut Client, Reply),
) {
    group.bench_function(name, |bencher| {
        bencher.iter_custom(|iterations| {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iterations {
                let start = Instant::now();
                let reply = client.call(command);
                elapsed += start.elapsed();
                check_and_reset(client, reply);
            }
            elapsed
        });
    });
}

fn core_commands(criterion: &mut Criterion) {
    let server = Server::start();
    let mut client = Client::new(&server);
    seed(&mut client);

    let mut group = criterion.benchmark_group("core");
    group.throughput(Throughput::Elements(1));

    measure(
        &mut group,
        &mut client,
        "SET",
        &[b"SET", b"string", PAYLOAD],
        |_, reply| {
            assert_eq!(reply, ok());
        },
    );
    let expected = bulk(PAYLOAD);
    measure(
        &mut group,
        &mut client,
        "GET",
        &[b"GET", b"string"],
        |_, reply| {
            assert_eq!(reply, expected);
        },
    );
    measure(
        &mut group,
        &mut client,
        "RPUSH",
        &[b"RPUSH", b"list", PAYLOAD],
        |client, reply| {
            assert_eq!(reply, integer(BASELINE_SIZE + 1));
            assert_eq!(client.call(&[b"RPOP", b"list"]), expected);
        },
    );
    let last = (RANGE_SIZE - 1).to_string();
    let expected_range = array((0..RANGE_SIZE).map(|_| bulk(PAYLOAD)).collect());
    measure(
        &mut group,
        &mut client,
        "LRANGE",
        &[b"LRANGE", b"list", b"0", last.as_bytes()],
        |_, reply| {
            assert_eq!(reply, expected_range);
        },
    );
    let score = (BASELINE_SIZE + 1).to_string();
    measure(
        &mut group,
        &mut client,
        "ZADD",
        &[b"ZADD", b"sorted", score.as_bytes(), b"new"],
        |client, reply| {
            assert_eq!(reply, integer(1));
            assert_eq!(client.call(&[b"ZREM", b"sorted", b"new"]), integer(1));
        },
    );
    let expected_range = array(
        (1..=RANGE_SIZE)
            .map(|index| bulk(index.to_string().as_bytes()))
            .collect(),
    );
    measure(
        &mut group,
        &mut client,
        "ZRANGE",
        &[b"ZRANGE", b"sorted", b"0", last.as_bytes()],
        |_, reply| {
            assert_eq!(reply, expected_range);
        },
    );
    measure(
        &mut group,
        &mut client,
        "XADD",
        &[b"XADD", b"stream", b"*", b"field", PAYLOAD],
        |client, reply| {
            let Reply::Bulk(Some(id)) = reply else {
                panic!("XADD expected a stream ID, got {reply:?}");
            };
            assert_eq!(client.call(&[b"XDEL", b"stream", &id]), integer(1));
        },
    );
    group.finish();
}

fn bounded_set_growth(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("bounded_set_growth");
    for count in [0, 10_000] {
        let server = Server::start();
        let mut client = Client::new(&server);
        for offset in (0..count).step_by(100) {
            let names: Vec<_> = (offset..offset + 100)
                .map(|i| format!("unrelated:{i}"))
                .collect();
            let mut command = vec![b"MSET".as_slice()];
            for name in &names {
                command.extend([name.as_bytes(), PAYLOAD]);
            }
            assert_eq!(client.call(&command), ok());
        }
        assert_eq!(
            client.call(&[b"CONFIG", b"SET", b"maxmemory", b"8mb"]),
            ok()
        );
        assert_eq!(client.call(&[b"SET", b"hot", b"x"]), ok());
        measure(
            &mut group,
            &mut client,
            &count.to_string(),
            &[b"SET", b"hot", PAYLOAD],
            |client, reply| {
                assert_eq!(reply, ok());
                assert_eq!(client.call(&[b"SET", b"hot", b"x"]), ok());
            },
        );
    }
    group.finish();
}

fn alternating_list_push(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("alternating_list_push");
    for size in [0, 100_000] {
        let server = Server::start();
        let mut client = Client::new(&server);
        for key in [b"a", b"b"] {
            let mut batch = vec![b"RPUSH".as_slice(), key];
            batch.extend(std::iter::repeat_n(b"x".as_slice(), 500));
            for chunk in 1..=size / 500 {
                assert_eq!(client.call(&batch), integer(chunk * 500));
            }
        }
        let push = [b"RPUSH".as_slice(), b"a", b"x"];
        let push_other = [b"RPUSH".as_slice(), b"b", b"x"];
        let commands: Vec<&[&[u8]]> = [push.as_slice(), push_other.as_slice()].repeat(100);
        let pops = [
            [b"RPOP".as_slice(), b"a", b"100"],
            [b"RPOP".as_slice(), b"b", b"100"],
        ];
        group.bench_function(size.to_string(), |bencher| {
            bencher.iter_custom(|iterations| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    let start = Instant::now();
                    client.send_pipeline(&commands);
                    for step in 0..200 {
                        assert_eq!(client.read(), integer(size + step / 2 + 1));
                    }
                    elapsed += start.elapsed();
                    for pop in &pops {
                        assert_eq!(
                            client.call(pop),
                            array((0..100).map(|_| bulk(b"x")).collect())
                        );
                    }
                }
                elapsed
            })
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    core_commands,
    bounded_set_growth,
    alternating_list_push
);
criterion_main!(benches);
