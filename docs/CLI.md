# CLI reference

Every startup flag of the `reru` binary with its default in the table below and
a one-line description underneath. The source of truth is the `USAGE` string and
the argument parser in `src/main.rs`.

```
usage: reru [--config FILE] [--port PORT] [--bind ADDRESS] [--snapshot FILE] [--appendonly FILE]
            [--dir DIR] [--dbfilename FILE] [--replicaof HOST PORT]
            [--requirepass PASSWORD | --requirepass-file FILE]
            [--masterauth PASSWORD | --masterauth-file FILE]
            [--maxmemory SIZE] [--maxmemory-policy POLICY] [--maxclients COUNT]
            [--cluster-node ID@IP:PORT@START-END]... [--cluster-state FILE]
```

Flags are space-separated (`--port 6380`, not `--port=6380`). Every flag takes a
value except `--help` and `--version`, which are only recognized as the sole
argument. Unknown flags, or a flag missing its value, abort startup with the
usage text above.

## Quick reference

| Flag | Default | Effect |
| --- | --- | --- |
| `--config FILE` | off | Read startup settings from a configuration file |
| `--port PORT` | `6379` | TCP port to listen on |
| `--bind ADDRESS` | `127.0.0.1` | IP address to bind |
| `--snapshot FILE` | off | ReRu snapshot: restore at startup, save after writes |
| `--appendonly FILE` | off | Single-file AOF: replay at startup, append on writes |
| `--dir DIR` | `.` (with RDB flags) | Directory holding the RDB file |
| `--dbfilename FILE` | `dump.rdb` (with RDB flags) | RDB file name |
| `--replicaof HOST PORT` | off | Run as a read-only replica of another ReRu |
| `--requirepass PASSWORD` | off | Require `AUTH` from clients |
| `--requirepass-file FILE` | off | Read the client password from a file |
| `--masterauth PASSWORD` | off | Password used to `AUTH` against the primary |
| `--masterauth-file FILE` | off | Read the primary password from a file |
| `--maxmemory SIZE` | `0` (unlimited) | Dataset memory limit |
| `--maxmemory-policy POLICY` | `noeviction` | Eviction policy |
| `--maxclients COUNT` | `10000` | Maximum concurrent connections |
| `--cluster-node ID@IP:PORT@START-END` | off | Add a static Cluster owner (exactly two entries required) |
| `--cluster-state FILE` | off | Persist per-node slot ownership and migration state |
| `--help`, `-h` | - | Print version and usage |
| `--version`, `-V` | - | Print version |

## Flag details

- `--config FILE` — read startup settings in Redis's `keyword argument` format.
  Lines may contain comments and single- or double-quoted values; supported
  keywords are the names of the startup flags without the leading `--`.
  `replicaof` takes a host and port, and `cluster-node` may be repeated.
  Settings also accepted as command-line flags can be overridden by those
  flags. Unknown keywords, malformed lines, and invalid setting values abort
  startup with the configuration line number. Error messages do not include
  configured values. `include` and `CONFIG REWRITE` are not supported.
- `--port PORT` — TCP port to listen on; any `u16` value.
- `--bind ADDRESS` — interface to bind; IPv4 or IPv6 address, hostnames are
  rejected. Widen beyond `127.0.0.1` only in a trusted network.
- `--snapshot FILE` — ReRu snapshot mode: restore the file at startup and save
  after mutating commands. ReRu-specific format, not Redis RDB.
- `--appendonly FILE` — single-file AOF mode: append and fsync writes, replay at
  startup, compact manually with `BGREWRITEAOF`.
- `--dir DIR`, `--dbfilename FILE` — enable RDB mode: read the file at startup,
  write it with `SAVE` and `BGSAVE`. `--dbfilename` must be a bare file name.
- `--replicaof HOST PORT` — read-only replica: authenticate with `--masterauth`
  when set, receive a snapshot plus update stream, reject writes with
  `READONLY You can't write against a read only replica.` The role can be
  changed at runtime with [`REPLICAOF`](COMPATIBILITY.md#runtime-role-changes-replicaof).
- `--requirepass PASSWORD` — clients must `AUTH <password>` before other
  commands; an empty value disables the requirement.
- `--requirepass-file FILE` — client password from a file (max 4096 bytes, one
  trailing line ending stripped).
- `--masterauth PASSWORD` — password the replica sends to the primary; requires
  `--replicaof`.
- `--masterauth-file FILE` — primary password from a file; requires
  `--replicaof`.
- `--maxmemory SIZE` — logical dataset memory limit; byte counts accept
  case-insensitive `b`, `k`, `m`, `g` suffixes (`64mb`, `1gb`). Not process RSS.
- `--maxmemory-policy POLICY` — eviction policy once `--maxmemory` is reached;
  `noeviction` rejects writes with an error instead of evicting. Valid values:
  `noeviction`, `allkeys-lru`, `allkeys-lrm`, `allkeys-lfu`, `allkeys-random`,
  `volatile-lru`, `volatile-lrm`, `volatile-lfu`, `volatile-random`,
  `volatile-ttl` (case-insensitive).
- `--maxclients COUNT` — maximum concurrent connections; excess connections get
  `ERR max number of clients reached` and are closed.
- `--cluster-node ID@IP:PORT@START-END` — provide exactly two nodes with unique
  40-hex IDs and non-overlapping, contiguous ranges covering slots 0–16383.
  One address must match `--bind` and `--port`; each node starts with the same
  map. This experimental mode supports manual migration with a separate
  `--cluster-state` file per node. It does not support gossip, replicas, or
  failover. See [compatibility status](COMPATIBILITY.md#two-node-cluster-milestone).
- `--cluster-state FILE` — required for live `CLUSTER SETSLOT` changes; write
  an atomic local owner and migration-state file for this node.
- `--help`, `-h`, `--version`, `-V` — print the version plus usage line and exit
  without starting the server. They are only recognized as the sole argument;
  passed with any other flag they abort startup with the usage text.

For a local two-node setup, start two processes with the same map and different
`--port` values:

```sh
reru --port 7001 --cluster-node 1111111111111111111111111111111111111111@127.0.0.1:7001@0-8191 --cluster-node 2222222222222222222222222222222222222222@127.0.0.1:7002@8192-16383 --cluster-state node-7001.state
reru --port 7002 --cluster-node 1111111111111111111111111111111111111111@127.0.0.1:7001@0-8191 --cluster-node 2222222222222222222222222222222222222222@127.0.0.1:7002@8192-16383 --cluster-state node-7002.state
```

A configuration file uses one directive per line. Values containing spaces
can be quoted, and `#` starts a comment outside a quoted value:

```conf
# Listener and authentication settings
port 6379
bind 127.0.0.1
requirepass "a password with spaces"
maxclients 10000
```

Start with the file and override an individual setting from the command line:

```sh
reru --config reru.conf --port 6380
```

## Notes

- `--snapshot`, `--appendonly`, and the RDB flags are three mutually exclusive
  persistence modes; mixing them aborts startup with an `InvalidInput` error
  before the listener binds. `--appendonly` cannot combine with `--replicaof`;
  `--snapshot` and the RDB flags may, so a replica persists received state.
- `--masterauth` or `--masterauth-file` without `--replicaof` aborts startup
  with `--masterauth requires --replicaof`.
- With `--requirepass` set, every command except `AUTH`, `QUIT`, `HELLO`, and
  `RESET` returns `NOAUTH Authentication required.` until authentication
  succeeds.
- Flag names are case-sensitive; `--maxmemory-policy` values are not.
