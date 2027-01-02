// SPDX-License-Identifier: AGPL-3.0-only
use crate::protocol;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

const COMMANDS: &[&str] = &[
    "acl|whoami",
    "append",
    "arcount",
    "ardel",
    "ardelrange",
    "arget",
    "argetrange",
    "argrep",
    "arinfo",
    "arinsert",
    "arlastitems",
    "arlen",
    "armget",
    "armset",
    "arnext",
    "arop",
    "arring",
    "arscan",
    "arseek",
    "arset",
    "asking",
    "auth",
    "bgrewriteaof",
    "bgsave",
    "bitcount",
    "bitfield",
    "bitfield_ro",
    "bitop",
    "bitpos",
    "blmove",
    "blmpop",
    "blpop",
    "brpop",
    "brpoplpush",
    "bzmpop",
    "bzpopmax",
    "bzpopmin",
    "command",
    "command|count",
    "command|info",
    "client|getname",
    "client|help",
    "client|id",
    "client|info",
    "client|kill",
    "client|list",
    "client|reply",
    "client|setinfo",
    "client|setname",
    "client|unblock",
    "cluster|countkeysinslot",
    "cluster|getkeysinslot",
    "cluster|info",
    "cluster|keyslot",
    "cluster|nodes",
    "cluster|setslot",
    "cluster|shards",
    "cluster|slots",
    "config|get",
    "config|help",
    "config|resetstat",
    "config|set",
    "copy",
    "decr",
    "decrby",
    "del",
    "discard",
    "dbsize",
    "dump",
    "echo",
    "exec",
    "exists",
    "expire",
    "expireat",
    "expiretime",
    "flushall",
    "flushdb",
    "geoadd",
    "geodist",
    "geohash",
    "geopos",
    "georadius",
    "georadius_ro",
    "georadiusbymember",
    "georadiusbymember_ro",
    "geosearch",
    "geosearchstore",
    "get",
    "getbit",
    "getdel",
    "getex",
    "getrange",
    "getset",
    "hello",
    "hdel",
    "hexists",
    "hexpire",
    "hexpireat",
    "hexpiretime",
    "hget",
    "hgetdel",
    "hgetall",
    "hgetex",
    "hincrby",
    "hincrbyfloat",
    "hkeys",
    "hlen",
    "hmget",
    "hmset",
    "hpexpire",
    "hpexpireat",
    "hpexpiretime",
    "hpersist",
    "hpttl",
    "hrandfield",
    "hscan",
    "hset",
    "hsetex",
    "hsetnx",
    "hstrlen",
    "httl",
    "hvals",
    "incr",
    "incrby",
    "incrbyfloat",
    "info",
    "json.del",
    "json.get",
    "json.set",
    "keys",
    "lastsave",
    "latency|help",
    "latency|histogram",
    "latency|history",
    "latency|latest",
    "latency|reset",
    "lcs",
    "lindex",
    "linsert",
    "llen",
    "lmove",
    "lmovem",
    "lpop",
    "lpos",
    "lpush",
    "lpushx",
    "lrange",
    "lrem",
    "lset",
    "ltrim",
    "lmpop",
    "memory|usage",
    "mget",
    "migrate",
    "mset",
    "msetnx",
    "multi",
    "object|encoding",
    "object|refcount",
    "pfadd",
    "pfcount",
    "pfmerge",
    "ping",
    "psubscribe",
    "psetex",
    "publish",
    "pubsub",
    "pubsub|help",
    "punsubscribe",
    "pexpire",
    "pexpireat",
    "pexpiretime",
    "pttl",
    "persist",
    "quit",
    "randomkey",
    "reset",
    "rename",
    "renamenx",
    "replicaof",
    "restore",
    "rpop",
    "rpoplpush",
    "rpush",
    "rpushx",
    "sadd",
    "save",
    "scan",
    "scard",
    "sdiff",
    "sdiffcard",
    "sdiffstore",
    "select",
    "set",
    "setbit",
    "setex",
    "setnx",
    "setrange",
    "sinter",
    "sintercard",
    "sinterstore",
    "sismember",
    "slowlog|get",
    "slowlog|help",
    "slowlog|len",
    "slowlog|reset",
    "smembers",
    "smismember",
    "smove",
    "sort",
    "sort_ro",
    "spop",
    "srandmember",
    "srem",
    "sscan",
    "strlen",
    "substr",
    "subscribe",
    "sunion",
    "sunioncard",
    "sunionstore",
    "time",
    "touch",
    "ttl",
    "type",
    "unwatch",
    "unsubscribe",
    "unlink",
    "vadd",
    "vcard",
    "vdim",
    "vemb",
    "vgetattr",
    "vinfo",
    "vismember",
    "vrandmember",
    "vrem",
    "vsetattr",
    "vsim",
    "watch",
    "xack",
    "xadd",
    "xautoclaim",
    "xclaim",
    "xdel",
    "xgroup|create",
    "xgroup|createconsumer",
    "xgroup|delconsumer",
    "xgroup|destroy",
    "xgroup|help",
    "xgroup|setid",
    "xinfo|consumers",
    "xinfo|groups",
    "xinfo|help",
    "xinfo|stream",
    "xlen",
    "xread",
    "xreadgroup",
    "xpending",
    "xrange",
    "xrevrange",
    "xsetid",
    "xtrim",
    "zadd",
    "zcard",
    "zcount",
    "zdiff",
    "zdiffstore",
    "zincrby",
    "zinter",
    "zintercard",
    "zinterstore",
    "zlexcount",
    "zmscore",
    "zmpop",
    "zpopmax",
    "zpopmin",
    "zrange",
    "zrangebylex",
    "zrangebyscore",
    "zrangestore",
    "zrank",
    "zrem",
    "zremrangebylex",
    "zremrangebyrank",
    "zremrangebyscore",
    "zrevrange",
    "zrevrangebylex",
    "zrevrangebyscore",
    "zrevrank",
    "zscan",
    "zscore",
    "zunion",
    "zunionstore",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Metadata {
    arity: i64,
    first_key: i64,
    last_key: i64,
    key_step: i64,
}

fn metadata(name: &str) -> Metadata {
    let arity = match name {
        "command" | "hello" | "ping" | "info" | "flushdb" | "flushall" | "bgsave" | "quit"
        | "unsubscribe" | "punsubscribe" => -1,
        "bgrewriteaof" | "lastsave" | "dbsize" | "randomkey" | "multi" | "exec" | "discard"
        | "unwatch" | "save" | "time" | "reset" => 1,
        "cluster|info" | "cluster|nodes" | "cluster|shards" | "cluster|slots" => 2,
        "cluster|keyslot" | "cluster|countkeysinslot" => 3,
        "cluster|getkeysinslot" => 4,
        "cluster|setslot" => -4,
        "asking" => 1,
        "json.del" | "json.get" => -2,
        "json.set" => -4,
        "migrate" => -6,
        "command|count" | "client|help" | "client|getname" | "client|id" | "client|info"
        | "echo" | "select" | "latency|latest" | "get" | "getdel" | "incr" | "decr" | "strlen"
        | "hgetall" | "hlen" | "hkeys" | "hvals" | "scard" | "smembers" | "type" | "ttl"
        | "pttl" | "persist" | "dump" | "xlen" | "zcard" | "expiretime" | "pexpiretime"
        | "keys" => 2,
        "vcard" | "vdim" | "vinfo" => 2,
        "vrem" | "vgetattr" | "vismember" => 3,
        "vrandmember" => -2,
        "vsetattr" => 4,
        "vemb" => -3,
        "vadd" => -5,
        "vsim" => -4,
        "client|reply" | "client|setname" | "append" | "setnx" | "getset" | "decrby" | "incrby"
        | "incrbyfloat" | "latency|history" | "hget" | "hstrlen" | "sismember" | "zscore"
        | "rpoplpush" | "rename" | "renamenx" | "lindex" | "hexists" | "object|encoding"
        | "object|refcount" => 3,
        "httl" | "hpttl" | "hexpiretime" | "hpexpiretime" | "hpersist" | "hgetex" | "hgetdel" => -5,
        "config|help" | "pubsub|help" | "slowlog|help" | "latency|help" | "config|resetstat" => 2,
        "client|setinfo" | "hincrby" | "hincrbyfloat" | "hsetnx" | "smove" | "lset" | "lrem"
        | "zcount" | "zlexcount" | "zremrangebyrank" | "zremrangebyscore" | "zremrangebylex" => 4,
        "linsert" | "lmove" | "xgroup|createconsumer" | "xgroup|delconsumer" => 5,
        "blmove" => 6,
        "brpoplpush" => 4,
        "getrange" | "lrange" | "ltrim" | "substr" => 4,
        "restore" => -4,
        "zincrby" => 4,
        "client" | "config" | "acl" | "xgroup" | "xinfo" | "cluster" | "latency"
        | "latency|histogram" | "latency|reset" | "object" | "memory" | "slowlog" => -2,
        "client|unblock" => -3,
        "slowlog|get" => -2,
        "slowlog|len" | "slowlog|reset" => 2,
        "config|get" | "memory|usage" => -3,
        "config|set" => -4,
        "acl|whoami" | "xgroup|help" | "xinfo|help" => 2,
        "auth" | "pubsub" | "client|list" | "getex" | "lpop" | "rpop" | "hrandfield" | "spop"
        | "srandmember" | "zpopmin" | "zpopmax" | "pfadd" | "pfcount" | "pfmerge" | "scan"
        | "touch" | "mget" | "del" | "unlink" | "exists" | "watch" | "sunion" | "sinter"
        | "sdiff" | "sort" | "sort_ro" | "bitcount" | "bitfield" | "bitfield_ro"
        | "command|info" => -2,
        "set" | "mset" | "msetnx" | "lcs" | "client|kill" => -3,
        "setex" | "psetex" | "setrange" | "setbit" | "xgroup|destroy" => 4,
        "hset" | "hmset" | "zadd" => -4,
        "hexpire" | "hpexpire" | "hexpireat" | "hpexpireat" | "hsetex" => -6,
        "hdel" | "hmget" | "smismember" | "zmscore" | "xdel" | "hscan" | "sscan" | "zscan"
        | "sintercard" | "sunioncard" | "sdiffcard" | "zintercard" | "xpending" | "zrank"
        | "zrevrank" | "lpos" | "zunion" | "zinter" | "zdiff" | "expire" | "pexpire"
        | "expireat" | "pexpireat" | "copy" => -3,
        "sadd" | "srem" | "zrem" | "rpush" | "lpush" | "rpushx" | "lpushx" | "blpop" | "brpop"
        | "bzpopmin" | "bzpopmax" => -3,
        "subscribe" | "psubscribe" => -2,
        "lmpop" | "zmpop" => -4,
        "blmpop" | "bzmpop" | "lmovem" => -5,
        "bitop" => -4,
        "bitpos" => -3,
        "xgroup|create" => -5,
        "xgroup|setid" => -5,
        "xinfo|groups" => 3,
        "xinfo|consumers" => 4,
        "xinfo|stream" => -3,
        "xack" => -4,
        "xreadgroup" => -7,
        "xclaim" | "xautoclaim" => -6,
        "xsetid" => -3,
        "xadd" => -5,
        "xtrim" => -4,
        "xrange" | "xrevrange" | "xread" | "zrange" | "zrevrange" | "zrangebyscore"
        | "zrevrangebyscore" | "zrangebylex" | "zrevrangebylex" => -4,
        "zrangestore" => -5,
        "zunionstore" | "zinterstore" | "zdiffstore" => -4,
        "sunionstore" | "sinterstore" | "sdiffstore" => -3,
        "geosearch" => -7,
        "georadius" | "georadius_ro" => -6,
        "georadiusbymember" | "georadiusbymember_ro" => -5,
        "geosearchstore" => -8,
        "geoadd" => -5,
        "geodist" => -4,
        "geopos" | "geohash" => -2,
        "publish" => 3,
        "getbit" => 3,
        "llen" => 2,
        "replicaof" => 3,
        _ => crate::arrays::arity(name.as_bytes())
            .unwrap_or_else(|| panic!("missing command arity metadata: {name}")),
    };

    let (first_key, last_key, key_step) = match name {
        "cluster|countkeysinslot" | "cluster|getkeysinslot" => (0, 0, 0),
        "command" | "command|count" | "command|info" | "acl" | "acl|whoami" | "auth" | "asking"
        | "cluster|info" | "cluster|nodes" | "cluster|setslot" | "cluster" | "cluster|keyslot"
        | "cluster|shards" | "cluster|slots" | "bgrewriteaof" | "bgsave" | "client"
        | "client|help" | "client|getname" | "client|id" | "client|info" | "client|kill"
        | "client|list" | "client|reply" | "client|setinfo" | "client|setname"
        | "client|unblock" | "config" | "config|get" | "config|resetstat" | "config|set"
        | "discard" | "dbsize" | "echo" | "exec" | "flushall" | "flushdb" | "hello" | "info"
        | "keys" | "lastsave" | "multi" | "object" | "ping" | "pubsub" | "punsubscribe"
        | "psubscribe" | "publish" | "quit" | "randomkey" | "replicaof" | "reset" | "save"
        | "scan" | "select" | "subscribe" | "time" | "unwatch" | "unsubscribe" | "xread"
        | "xreadgroup" | "latency" | "latency|history" | "latency|latest" | "latency|reset"
        | "slowlog" | "slowlog|get" | "slowlog|len" | "slowlog|reset" | "xgroup" | "xinfo"
        | "lmpop" | "blmpop" | "zmpop" | "bzmpop" | "sintercard" | "sunioncard" | "sdiffcard"
        | "zintercard" | "zdiff" | "zinter" | "zunion" | "memory" | "config|help"
        | "pubsub|help" | "xgroup|help" | "xinfo|help" | "slowlog|help" | "latency|help"
        | "latency|histogram" => (0, 0, 0),
        "copy" | "rename" | "renamenx" | "smove" | "lmove" | "lmovem" | "blmove" | "rpoplpush"
        | "brpoplpush" | "zrangestore" | "lcs" => (1, 2, 1),
        "geosearchstore" => (1, 2, 1),
        "sunionstore" | "sinterstore" | "sdiffstore" => (1, -1, 1),
        "zunionstore" | "zinterstore" | "zdiffstore" => (1, 1, 1),
        "mset" | "msetnx" => (1, -1, 2),
        "mget" | "del" | "unlink" | "exists" | "watch" | "sunion" | "sinter" | "sdiff"
        | "pfcount" | "pfmerge" | "touch" => (1, -1, 1),
        "blpop" | "brpop" | "bzpopmin" | "bzpopmax" => (1, -2, 1),
        "bitop" => (2, -1, 1),
        "migrate" => (3, 3, 1),
        "xgroup|create"
        | "xgroup|setid"
        | "xgroup|destroy"
        | "xgroup|createconsumer"
        | "xgroup|delconsumer"
        | "xinfo|groups"
        | "xinfo|consumers"
        | "xinfo|stream"
        | "object|encoding"
        | "object|refcount"
        | "memory|usage" => (2, 2, 1),
        _ => (1, 1, 1),
    };

    Metadata {
        arity,
        first_key,
        last_key,
        key_step,
    }
}

/// ReRu's internal replica handshake: shown as client activity, not a command.
const REPLICA_SYNC: &str = "replsync";

/// Command and subcommand names, with `true` for containers of subcommands.
static NAMES: LazyLock<HashMap<&'static str, bool>> = LazyLock::new(|| {
    let mut names = HashMap::new();
    for &name in COMMANDS.iter().chain(&[
        "pubsub|channels",
        "pubsub|numpat",
        "pubsub|numsub",
        REPLICA_SYNC,
    ]) {
        if let Some((root, _)) = name.split_once('|') {
            names.insert(root, true);
        }
        names.entry(name).or_insert(false);
    }
    names
});

pub(crate) fn stats_names() -> impl Iterator<Item = &'static str> {
    NAMES.keys().copied().filter(|name| *name != REPLICA_SYNC)
}

/// The `INFO commandstats` row for a command. A container without a subcommand
/// has its own row; an unknown name or subcommand has none, as in Redis.
pub(crate) fn stats_name(command: &[Vec<u8>]) -> Option<&'static str> {
    match activity_name(command) {
        "NULL" if command.len() == 1 => {
            let root = String::from_utf8_lossy(&command[0]).to_ascii_lowercase();
            NAMES
                .get_key_value(root.as_str())
                .filter(|(_, is_container)| **is_container)
                .map(|(name, _)| *name)
        }
        "NULL" | REPLICA_SYNC => None,
        name => Some(name),
    }
}

pub(crate) fn activity_name(command: &[Vec<u8>]) -> &'static str {
    let mut name = [0u8; 64];
    let root_len = command[0].len();
    if root_len >= name.len() || command[0].contains(&b'|') {
        return "NULL";
    }
    name[..root_len].copy_from_slice(&command[0]);
    name[..root_len].make_ascii_lowercase();
    let Ok(root) = std::str::from_utf8(&name[..root_len]) else {
        return "NULL";
    };
    match NAMES.get_key_value(root) {
        Some((&root, false)) => root,
        Some((_, true)) => {
            let Some(sub) = command.get(1) else {
                return "NULL";
            };
            let start = root_len + 1;
            if sub.len() > name.len() - start {
                return "NULL";
            }
            let end = start + sub.len();
            name[root_len] = b'|';
            name[start..end].copy_from_slice(sub);
            name[start..end].make_ascii_lowercase();
            std::str::from_utf8(&name[..end])
                .ok()
                .and_then(|name| NAMES.get_key_value(name))
                .map_or("NULL", |(name, _)| *name)
        }
        None => "NULL",
    }
}

fn root_commands() -> Vec<String> {
    COMMANDS
        .iter()
        .map(|name| {
            name.split_once('|')
                .map_or(*name, |(root, _)| root)
                .to_owned()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn children(command: &str) -> Vec<&'static str> {
    let mut children = COMMANDS
        .iter()
        .filter(|name| {
            name.split_once('|')
                .is_some_and(|(root, _)| root == command)
        })
        .copied()
        .collect::<Vec<_>>();
    children.sort_unstable();
    children
}

fn array(elements: &[Vec<u8>]) -> Vec<u8> {
    let mut response = format!("*{}\r\n", elements.len()).into_bytes();
    for element in elements {
        response.extend_from_slice(element);
    }
    response
}

fn entry(name: &str, include_subcommands: bool) -> Vec<u8> {
    let info = metadata(name);
    let subcommands = if include_subcommands {
        children(name)
            .iter()
            .map(|command| entry(command, false))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut response = Vec::new();
    response.extend_from_slice(b"*10\r\n");
    response.extend_from_slice(&protocol::bulk(name.as_bytes()));
    response.extend_from_slice(format!(":{}\r\n", info.arity).as_bytes());
    response.extend_from_slice(b"*0\r\n");
    response.extend_from_slice(
        format!(
            ":{}\r\n:{}\r\n:{}\r\n",
            info.first_key, info.last_key, info.key_step
        )
        .as_bytes(),
    );
    response.extend_from_slice(b"*0\r\n*0\r\n*0\r\n");
    response.extend_from_slice(&array(&subcommands));
    response
}

fn lookup(name: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    if COMMANDS.contains(&name.as_str()) {
        return Some(name);
    }
    root_commands()
        .into_iter()
        .find(|candidate| candidate == &name)
}

/// Redis checks the declared command arity before adding a command to MULTI.
/// A negative arity is a minimum; option syntax is checked during EXEC.
pub(crate) fn queued_arity(command: &[Vec<u8>]) -> Option<bool> {
    let name = lookup(command.first()?)?;
    let arity = metadata(&name).arity;
    Some(if arity > 0 {
        command.len() == arity as usize
    } else {
        command.len() >= arity.unsigned_abs() as usize
    })
}

/// Like `queued_arity`, but checks a subcommand against its own arity.
pub(crate) fn violates_declared_arity(command: &[Vec<u8>]) -> bool {
    let Some(name) = stats_name(command) else {
        return false;
    };
    let arity = match name {
        // These PUBSUB subcommands have no metadata entry of their own.
        "pubsub|numpat" => 2,
        "pubsub|channels" | "pubsub|numsub" => -2,
        name => metadata(name).arity,
    };
    if arity > 0 {
        command.len() != arity as usize
    } else {
        command.len() < arity.unsigned_abs() as usize
    }
}

/// Resolve Cluster keys from the fixed positions advertised by COMMAND INFO.
/// Commands with dynamic key positions need their own argument parser.
pub(crate) fn key_indices(command: &[Vec<u8>]) -> Option<Vec<usize>> {
    let root = String::from_utf8_lossy(command.first()?).to_ascii_lowercase();
    let name = if matches!(
        root.as_str(),
        "xgroup" | "xinfo" | "cluster" | "object" | "memory"
    ) {
        let subcommand = String::from_utf8_lossy(command.get(1)?).to_ascii_lowercase();
        format!("{root}|{subcommand}")
    } else {
        root.clone()
    };
    if !COMMANDS.contains(&name.as_str()) {
        return None;
    }
    let count_range = |count_at: usize, keys_at: usize| {
        let count = std::str::from_utf8(command.get(count_at)?)
            .ok()?
            .parse::<usize>()
            .ok()?;
        let end = keys_at.checked_add(count)?;
        (count > 0 && end <= command.len()).then(|| (keys_at..end).collect::<Vec<_>>())
    };
    match root.as_str() {
        // The migration handler validates slot ownership and returns NOKEY
        // when the source lacks the key, even while the slot is migrating.
        "migrate" => return Some(Vec::new()),
        "georadius" | "georadiusbymember" | "sort" => {
            command.get(1)?;
            let mut indices = vec![1];
            indices.extend(
                crate::geo::store_key_index(command)
                    .or_else(|| crate::sort::store_key_index(command)),
            );
            return Some(indices);
        }
        "lmpop" | "zmpop" | "sintercard" | "sunioncard" | "sdiffcard" | "zintercard" | "zunion"
        | "zinter" | "zdiff" => return count_range(1, 2),
        "blmpop" | "bzmpop" => return count_range(2, 3),
        "zunionstore" | "zinterstore" | "zdiffstore" => {
            let mut indices = vec![1];
            indices.extend(count_range(2, 3)?);
            return Some(indices);
        }
        "xread" | "xreadgroup" => {
            let streams = command
                .iter()
                .position(|arg| arg.eq_ignore_ascii_case(b"STREAMS"))?;
            let remaining = command.len() - streams - 1;
            if remaining < 2 || !remaining.is_multiple_of(2) {
                return None;
            }
            return Some((streams + 1..streams + 1 + remaining / 2).collect());
        }
        _ => {}
    }
    let info = metadata(&name);
    if info.first_key == 0 || info.key_step == 0 {
        return Some(Vec::new());
    }
    let last = if info.last_key < 0 {
        command
            .len()
            .checked_sub(info.last_key.unsigned_abs() as usize)?
    } else {
        info.last_key as usize
    };
    Some(
        (info.first_key as usize..=last)
            .step_by(info.key_step as usize)
            .filter(|&index| index < command.len())
            .collect(),
    )
}

pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
    if command
        .first()
        .is_none_or(|name| !name.eq_ignore_ascii_case(b"COMMAND"))
    {
        return None;
    }
    Some(
        match command
            .get(1)
            .map(|name| name.to_ascii_uppercase())
            .as_deref()
        {
            None => command.len() == 1,
            Some(b"COUNT") => command.len() == 2,
            Some(b"INFO") => true,
            _ => true,
        },
    )
}

pub fn execute(command: &[Vec<u8>]) -> Vec<u8> {
    let Some(subcommand) = command.get(1) else {
        return array(
            &root_commands()
                .iter()
                .map(|name| entry(name, true))
                .collect::<Vec<_>>(),
        );
    };
    if subcommand.eq_ignore_ascii_case(b"INFO") {
        let names: Vec<Option<String>> = if command.len() == 2 {
            root_commands().into_iter().map(Some).collect()
        } else {
            command[2..].iter().map(|name| lookup(name)).collect()
        };
        let infos = names
            .iter()
            .map(|name| {
                name.as_ref()
                    .map(|name| entry(name, !name.contains('|')))
                    .unwrap_or_else(|| b"$-1\r\n".to_vec())
            })
            .collect::<Vec<_>>();
        return array(&infos);
    }
    if subcommand.eq_ignore_ascii_case(b"COUNT") {
        if command.len() != 2 {
            return protocol::error("wrong number of arguments for 'command|count' command");
        }
        return format!(":{}\r\n", root_commands().len()).into_bytes();
    }
    protocol::unknown_subcommand("COMMAND", subcommand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_table_matches_documented_inventory() {
        let inventory = include_str!("../docs/COMPATIBILITY.md");
        let command_table = inventory
            .lines()
            .skip_while(|line| !line.starts_with("| Area | Commands |"))
            .skip(1)
            .take_while(|line| line.starts_with("| "))
            .flat_map(|line| {
                let column = line.split('|').nth(2).unwrap_or_default();
                let mut names = Vec::new();
                let mut parts = column.split('`');
                while let (Some(_), Some(name)) = (parts.next(), parts.next()) {
                    names.push(
                        name.split_whitespace()
                            .map(str::to_ascii_lowercase)
                            .collect::<Vec<_>>()
                            .join("|"),
                    );
                }
                names
            })
            .collect::<BTreeSet<_>>();
        let metadata_table: BTreeSet<String> =
            COMMANDS.iter().map(|name| (*name).to_owned()).collect();
        assert_eq!(metadata_table, command_table);
        for name in COMMANDS {
            metadata(name);
        }
        for name in root_commands() {
            metadata(&name);
        }
    }

    #[test]
    fn every_stats_name_resolves_to_itself_and_has_an_arity() {
        for name in stats_names() {
            let command: Vec<Vec<u8>> = name
                .split('|')
                .map(|part| part.to_ascii_uppercase().into_bytes())
                .collect();
            assert_eq!(stats_name(&command), Some(name));
            // Metadata lookup panics for a name without an arity.
            violates_declared_arity(&command);
        }
        assert_eq!(stats_name(&[b"REPLSYNC".to_vec()]), None);
    }

    #[test]
    fn redis_documented_arity_and_key_position_examples_are_correct() {
        for (name, expected) in [
            ("lmove", (5, 1, 2, 1)),
            ("lmovem", (-5, 1, 2, 1)),
            ("linsert", (5, 1, 1, 1)),
            ("hexists", (3, 1, 1, 1)),
            ("zcount", (4, 1, 1, 1)),
            ("zrange", (-4, 1, 1, 1)),
            ("expire", (-3, 1, 1, 1)),
            ("config|set", (-4, 0, 0, 0)),
            ("quit", (-1, 0, 0, 0)),
            ("llen", (2, 1, 1, 1)),
            ("zintercard", (-3, 0, 0, 0)),
            ("hexpire", (-6, 1, 1, 1)),
            ("hpexpire", (-6, 1, 1, 1)),
            ("hexpireat", (-6, 1, 1, 1)),
            ("hpexpireat", (-6, 1, 1, 1)),
            ("httl", (-5, 1, 1, 1)),
            ("hpttl", (-5, 1, 1, 1)),
            ("hexpiretime", (-5, 1, 1, 1)),
            ("hpexpiretime", (-5, 1, 1, 1)),
            ("hpersist", (-5, 1, 1, 1)),
            ("hgetex", (-5, 1, 1, 1)),
            ("hsetex", (-6, 1, 1, 1)),
            ("rename", (3, 1, 2, 1)),
            ("renamenx", (3, 1, 2, 1)),
            ("copy", (-3, 1, 2, 1)),
            ("smove", (4, 1, 2, 1)),
            ("sort", (-2, 1, 1, 1)),
            ("sort_ro", (-2, 1, 1, 1)),
            ("zrangestore", (-5, 1, 2, 1)),
            ("dbsize", (1, 0, 0, 0)),
            ("randomkey", (1, 0, 0, 0)),
            ("publish", (3, 0, 0, 0)),
            ("lcs", (-3, 1, 2, 1)),
            ("memory", (-2, 0, 0, 0)),
            ("memory|usage", (-3, 2, 2, 1)),
            ("latency|histogram", (-2, 0, 0, 0)),
        ] {
            let actual = metadata(name);
            assert_eq!(
                (
                    actual.arity,
                    actual.first_key,
                    actual.last_key,
                    actual.key_step
                ),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn cluster_key_extraction_handles_static_and_dynamic_positions() {
        let check = |args: &[&[u8]], expected: &[usize]| {
            let command = args.iter().map(|arg| arg.to_vec()).collect::<Vec<_>>();
            assert_eq!(key_indices(&command).as_deref(), Some(expected));
        };
        check(&[b"MSET", b"a", b"1", b"b", b"2"], &[1, 3]);
        check(&[b"BLPOP", b"a", b"b", b"0"], &[1, 2]);
        check(&[b"BITOP", b"AND", b"dest", b"a", b"b"], &[2, 3, 4]);
        check(&[b"XREAD", b"STREAMS", b"a", b"b", b"0", b"0"], &[2, 3]);
        check(&[b"LMPOP", b"2", b"a", b"b", b"LEFT"], &[2, 3]);
        check(&[b"ZUNIONSTORE", b"out", b"2", b"a", b"b"], &[1, 3, 4]);
        check(&[b"XGROUP", b"CREATE", b"stream", b"group", b"$"], &[2]);
        check(&[b"MEMORY", b"USAGE", b"key", b"SAMPLES", b"5"], &[2]);
        check(&[b"CLUSTER", b"KEYSLOT", b"a"], &[]);
        check(&[b"LCS", b"a", b"b", b"IDX", b"WITHMATCHLEN"], &[1, 2]);
        check(&[b"SORT", b"STORE", b"DESC"], &[1]);
        check(
            &[b"SORT", b"a", b"STORE", b"b", b"ALPHA", b"STORE", b"c"],
            &[1, 6],
        );
        check(
            &[b"SORT", b"a", b"LIMIT", b"STORE", b"x", b"STORE", b"b"],
            &[1, 6],
        );
        check(&[b"SORT", b"a", b"GET", b"STORE", b"STORE", b"b"], &[1, 5]);
        check(&[b"SORT", b"a", b"STORE"], &[1]);
        check(&[b"SORT_RO", b"a", b"STORE", b"b"], &[1]);
    }
}
