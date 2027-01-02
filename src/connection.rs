// SPDX-License-Identifier: AGPL-3.0-only
//! Per-socket RESP2 negotiation and client metadata. No dataset mutations.
use crate::{
    clients::{Registration, UnblockMode},
    protocol, Store,
};
use std::fmt::Write;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct Session {
    id: u64,
    library: Vec<u8>,
    library_version: Vec<u8>,
    peer: SocketAddr,
    local: SocketAddr,
    created: Instant,
    reply_mode: ReplyMode,
    no_touch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplyMode {
    On,
    Off,
    Skip,
}

pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
    Some(match command[0].to_ascii_uppercase().as_slice() {
        b"HELLO" => true,
        b"SELECT" => command.len() == 2,
        b"RESET" => command.len() == 1,
        b"CLIENT" => match command.get(1).map(|s| s.to_ascii_uppercase()).as_deref() {
            Some(b"HELP" | b"ID" | b"GETNAME" | b"INFO") => command.len() == 2,
            Some(b"SETNAME") => command.len() == 3,
            Some(b"SETINFO") => command.len() == 4,
            Some(b"REPLY") => command.len() == 3,
            Some(b"NO-TOUCH") => command.len() == 3,
            Some(b"UNBLOCK") => matches!(command.len(), 3 | 4),
            Some(b"KILL") => command.len() >= 3,
            Some(b"LIST") => true,
            _ => false,
        },
        _ => return None,
    })
}

pub fn client_subcommand_name(command: &[Vec<u8>]) -> Option<&'static str> {
    if !command[0].eq_ignore_ascii_case(b"CLIENT") {
        return None;
    }
    let subcommand = command.get(1)?;
    if subcommand.eq_ignore_ascii_case(b"HELP") {
        Some("client|help")
    } else if subcommand.eq_ignore_ascii_case(b"KILL") {
        Some("client|kill")
    } else if subcommand.eq_ignore_ascii_case(b"LIST") {
        Some("client|list")
    } else if subcommand.eq_ignore_ascii_case(b"REPLY") {
        Some("client|reply")
    } else if subcommand.eq_ignore_ascii_case(b"NO-TOUCH") {
        Some("client|no-touch")
    } else if subcommand.eq_ignore_ascii_case(b"UNBLOCK") {
        Some("client|unblock")
    } else {
        None
    }
}

fn client_help() -> Vec<u8> {
    let entries = [
        "CLIENT HELP",
        "CLIENT GETNAME",
        "CLIENT ID",
        "CLIENT INFO",
        "CLIENT KILL <ip:port> | ID <id> | ADDR <ip:port> | SKIPME YES|NO (filters may be combined)",
        "CLIENT LIST [ID <id> [<id> ...] | TYPE NORMAL|MASTER|REPLICA|SLAVE|PUBSUB]",
        "CLIENT NO-TOUCH ON|OFF",
        "CLIENT REPLY ON|OFF|SKIP",
        "CLIENT SETINFO LIB-NAME|LIB-VER <value>",
        "CLIENT SETNAME <name>",
        "CLIENT UNBLOCK <client-id> [TIMEOUT|ERROR]",
    ];

    let values: Vec<Vec<u8>> = entries
        .iter()
        .map(|entry| entry.as_bytes().to_vec())
        .collect();

    protocol::array(&values)
}

fn valid_text(value: &[u8]) -> bool {
    value.iter().all(|byte| (33..=126).contains(byte))
}
fn invalid_name() -> Vec<u8> {
    protocol::error("Client names cannot contain spaces, newlines or special characters.")
}

fn unblock(args: &[Vec<u8>], store: &Store) -> Vec<u8> {
    let Some(id) = protocol::parse_int(&args[0]) else {
        return protocol::error("value is not an integer or out of range");
    };
    let mode = match args.get(1) {
        None => UnblockMode::Timeout,
        Some(option) if option.eq_ignore_ascii_case(b"TIMEOUT") => UnblockMode::Timeout,
        Some(option) if option.eq_ignore_ascii_case(b"ERROR") => UnblockMode::Error,
        Some(_) => return protocol::error("CLIENT UNBLOCK reason should be TIMEOUT or ERROR"),
    };
    let unblocked = id > 0 && store.client_registry.unblock(id as u64, mode);
    if unblocked {
        store.changed.notify_all();
    }
    format!(":{}\r\n", u8::from(unblocked)).into_bytes()
}

impl Session {
    pub fn new(stream: &TcpStream) -> io::Result<Self> {
        Ok(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            library: Vec::new(),
            library_version: Vec::new(),
            peer: stream.peer_addr()?,
            local: stream.local_addr()?,
            created: Instant::now(),
            reply_mode: ReplyMode::On,
            no_touch: false,
        })
    }

    pub fn register<'a>(
        &self,
        store: &'a Store,
        socket: &TcpStream,
    ) -> io::Result<crate::clients::Registration<'a>> {
        store
            .client_registry
            .register(self.id, self.peer, self.local, socket)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub fn reset(&mut self, client: &Registration<'_>) {
        // The socket ID and library identity survive RESET, as in Redis.
        client.set_name(b"");
        self.reply_mode = ReplyMode::On;
        self.no_touch = false;
        crate::eviction::set_client_no_touch(false);
    }

    /// Consume a pending SKIP before dispatch. A valid CLIENT REPLY action can
    /// override this decision for its own reply (notably SKIP followed by ON).
    pub fn begin_command(&mut self) -> bool {
        match self.reply_mode {
            ReplyMode::On => true,
            ReplyMode::Off => false,
            ReplyMode::Skip => {
                self.reply_mode = ReplyMode::On;
                false
            }
        }
    }

    pub fn replies_off(&self) -> bool {
        self.reply_mode == ReplyMode::Off
    }

    pub fn is_reply_action(command: &[Vec<u8>]) -> bool {
        command.len() == 3
            && command[0].eq_ignore_ascii_case(b"CLIENT")
            && command[1].eq_ignore_ascii_case(b"REPLY")
            && matches!(
                command[2].to_ascii_uppercase().as_slice(),
                b"ON" | b"OFF" | b"SKIP"
            )
    }

    pub fn reply_for(&self, is_reply_action: bool, initially_enabled: bool) -> bool {
        if is_reply_action {
            self.reply_mode == ReplyMode::On
        } else {
            initially_enabled
        }
    }

    pub fn execute(
        &mut self,
        c: &[Vec<u8>],
        store: &Store,
        client: &Registration<'_>,
        authenticated: &mut bool,
    ) -> Option<Vec<u8>> {
        let valid = valid_arity(c)?;
        if !valid {
            if let Some(name) = client_subcommand_name(c) {
                return Some(protocol::error(&format!(
                    "wrong number of arguments for '{name}' command"
                )));
            }
            return Some(protocol::error(
                "wrong number of arguments or unsupported connection subcommand",
            ));
        }
        let reply = if c[0].eq_ignore_ascii_case(b"HELLO") {
            self.hello(c, store, client, authenticated)
        } else if c[0].eq_ignore_ascii_case(b"SELECT") {
            match protocol::parse_int(&c[1]) {
                Some(0) => b"+OK\r\n".to_vec(),
                Some(_) => {
                    protocol::error("DB index is out of range (ReRu supports only database 0)")
                }
                None => protocol::error("value is not an integer or out of range"),
            }
        } else if c[0].eq_ignore_ascii_case(b"CLIENT") {
            match c[1].to_ascii_uppercase().as_slice() {
                b"HELP" => client_help(),
                b"ID" => format!(":{}\r\n", self.id).into_bytes(),
                b"GETNAME" => {
                    let name = client.name();
                    if name.is_empty() { b"$-1\r\n".to_vec() } else { protocol::bulk(name.as_bytes()) }
                },
                b"SETNAME" => {
                    if !valid_text(&c[2]) { invalid_name() }
                    else { client.set_name(&c[2]); b"+OK\r\n".to_vec() }
                }
                b"SETINFO" => {
                    let field = if c[2].eq_ignore_ascii_case(b"LIB-NAME") { Some(&mut self.library) }
                        else if c[2].eq_ignore_ascii_case(b"LIB-VER") { Some(&mut self.library_version) }
                        else { None };
                    match field {
                        None => protocol::error("Unrecognized CLIENT SETINFO option"),
                        Some(_) if !valid_text(&c[3]) => protocol::error("Client library information cannot contain spaces, newlines or special characters."),
                        Some(field) => { field.clone_from(&c[3]); b"+OK\r\n".to_vec() }
                    }
                }
                b"NO-TOUCH" => match c[2].to_ascii_uppercase().as_slice() {
                    b"ON" => {
                        self.no_touch = true;
                        crate::eviction::set_client_no_touch(true);
                        b"+OK\r\n".to_vec()
                    }
                    b"OFF" => {
                        self.no_touch = false;
                        crate::eviction::set_client_no_touch(false);
                        b"+OK\r\n".to_vec()
                    }
                    _ => protocol::error("syntax error"),
                },
                b"REPLY" => match c[2].to_ascii_uppercase().as_slice() {
                    b"ON" => { self.reply_mode = ReplyMode::On; b"+OK\r\n".to_vec() }
                    b"OFF" => { self.reply_mode = ReplyMode::Off; b"+OK\r\n".to_vec() }
                    b"SKIP" => {
                        // Redis ignores SKIP while replies are OFF.
                        if self.reply_mode != ReplyMode::Off { self.reply_mode = ReplyMode::Skip; }
                        b"+OK\r\n".to_vec()
                    }
                    _ => protocol::error("syntax error"),
                },
                b"UNBLOCK" => unblock(&c[2..], store),
                b"KILL" => self.kill(&c[2..], store),
                b"LIST" => list_clients(&c[2..], store),
                b"INFO" => protocol::bulk(format!(
                    "id={} addr={} laddr={} name={} age={} db=0 user=default resp=2 lib-name={} lib-ver={}\n",
                    self.id, self.peer, self.local, client.name(),
                    self.created.elapsed().as_secs(), String::from_utf8_lossy(&self.library),
                    String::from_utf8_lossy(&self.library_version)).as_bytes()),
                _ => unreachable!(),
            }
        } else {
            // RESET is dispatched before transaction/subscription handling.
            protocol::error("RESET must execute in the connection handler")
        };
        Some(reply)
    }

    fn kill(&self, args: &[Vec<u8>], store: &Store) -> Vec<u8> {
        let (id, addr, skip_me) = if let [legacy_addr] = args {
            (None, Some(legacy_addr.as_slice()), false)
        } else {
            let mut id = None;
            let mut addr = None;
            let mut skip_me = true;
            for filter in args.chunks(2) {
                let [name, value] = filter else {
                    return protocol::error("syntax error");
                };
                match name.to_ascii_uppercase().as_slice() {
                    b"ID" => {
                        let Some(number) = protocol::parse_int(value)
                            .filter(|number| *number > 0 && number.to_string().as_bytes() == value)
                        else {
                            return protocol::error("client-id should be greater than 0");
                        };
                        id = Some(number as u64);
                    }
                    b"ADDR" => addr = Some(value.as_slice()),
                    b"SKIPME" if value.eq_ignore_ascii_case(b"YES") => skip_me = true,
                    b"SKIPME" if value.eq_ignore_ascii_case(b"NO") => skip_me = false,
                    _ => return protocol::error("syntax error"),
                }
            }
            (id, addr, skip_me)
        };
        let killed = store.client_registry.kill(self.id, id, addr, skip_me);
        if !killed.is_empty() {
            store.pubsub.clear_subscriptions(&killed);
            store.changed.notify_all();
        }
        if args.len() == 1 {
            if killed.is_empty() {
                protocol::error("No such client")
            } else {
                b"+OK\r\n".to_vec()
            }
        } else {
            format!(":{}\r\n", killed.len()).into_bytes()
        }
    }

    fn hello(
        &mut self,
        c: &[Vec<u8>],
        store: &Store,
        client: &Registration<'_>,
        authenticated: &mut bool,
    ) -> Vec<u8> {
        if let Some(version) = c.get(1) {
            let version = protocol::parse_int(version);
            match version {
                Some(2) => {}
                Some(_) => return b"-NOPROTO unsupported protocol version\r\n".to_vec(),
                None => {
                    return protocol::error("Protocol version is not an integer or out of range")
                }
            }
        }
        let mut auth = None;
        let mut name = None;
        let mut at = 2;
        while at < c.len() {
            if c[at].eq_ignore_ascii_case(b"AUTH") && at + 2 < c.len() {
                auth = Some(vec![b"AUTH".to_vec(), c[at + 1].clone(), c[at + 2].clone()]);
                at += 3;
            } else if c[at].eq_ignore_ascii_case(b"SETNAME") && at + 1 < c.len() {
                if !valid_text(&c[at + 1]) {
                    return invalid_name();
                }
                name = Some(&c[at + 1]);
                at += 2;
            } else {
                return protocol::error("syntax error in HELLO option");
            }
        }
        // Validate all options before changing authentication or the name.
        if let Some(auth) = auth {
            let response = store.auth.authenticate(&auth, authenticated);
            if response.starts_with(b"-") {
                return response;
            }
        }
        if !*authenticated {
            return b"-NOAUTH HELLO must be called with the client already authenticated, otherwise use HELLO 2 AUTH default <password>.\r\n".to_vec();
        }
        if let Some(name) = name {
            client.set_name(name);
        }
        let mut response = b"*14\r\n".to_vec();
        for (key, value) in [
            (b"server".as_slice(), protocol::bulk(b"reru")),
            (
                b"version",
                protocol::bulk(env!("CARGO_PKG_VERSION").as_bytes()),
            ),
            (b"proto", b":2\r\n".to_vec()),
            (b"id", format!(":{}\r\n", self.id).into_bytes()),
            (
                b"mode",
                protocol::bulk(if store.cluster.is_some() {
                    b"cluster"
                } else {
                    b"standalone"
                }),
            ),
            (
                b"role",
                protocol::bulk(if store.read_only() {
                    b"replica"
                } else {
                    b"master"
                }),
            ),
            (b"modules", b"*0\r\n".to_vec()),
        ] {
            response.extend(protocol::bulk(key));
            response.extend(value);
        }
        response
    }
}

#[derive(PartialEq, Eq)]
enum ClientType {
    Normal,
    Master,
    Replica,
    PubSub,
}

fn list_clients(args: &[Vec<u8>], store: &Store) -> Vec<u8> {
    let mut ids = Vec::new();
    let (client_type, ids) = match args {
        [] => (None, None),
        [flag, kind] if flag.eq_ignore_ascii_case(b"TYPE") => {
            let kind = match kind.to_ascii_uppercase().as_slice() {
                b"NORMAL" => ClientType::Normal,
                b"MASTER" => ClientType::Master,
                b"REPLICA" | b"SLAVE" => ClientType::Replica,
                b"PUBSUB" => ClientType::PubSub,
                _ => {
                    return protocol::error(&format!(
                        "Unknown client type '{}'",
                        String::from_utf8_lossy(kind)
                    ))
                }
            };
            (Some(kind), None)
        }
        [flag, values @ ..] if flag.eq_ignore_ascii_case(b"ID") && !values.is_empty() => {
            for id in values {
                let Some(number) =
                    protocol::parse_int(id).filter(|number| number.to_string().as_bytes() == id)
                else {
                    return protocol::error("Invalid client ID");
                };
                if let Ok(id) = u64::try_from(number) {
                    ids.push(id);
                }
            }
            (None, Some(ids.as_slice()))
        }
        _ => return protocol::error("syntax error"),
    };

    let mut response = String::new();
    for client in store.client_registry.snapshots(ids) {
        let (sub, psub) = store.pubsub.subscription_counts(client.id);
        let kind = if client.replica {
            ClientType::Replica
        } else if sub + psub != 0 {
            ClientType::PubSub
        } else {
            ClientType::Normal
        };
        if client_type.as_ref().is_some_and(|filter| *filter != kind) {
            continue;
        }
        writeln!(response,
            "id={} addr={} laddr={} name={} age={} idle={} db=0 sub={sub} psub={psub} multi={} cmd={} user=default resp=2",
            client.id, client.peer, client.local, client.name, client.age, client.idle,
            client.queued.map_or(-1, |count| count as i64), client.last_command,
        ).unwrap();
    }
    protocol::bulk(response.as_bytes())
}
