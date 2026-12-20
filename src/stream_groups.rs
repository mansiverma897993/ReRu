// SPDX-License-Identifier: AGPL-3.0-only
//! Consumer-group state and RESP2 command handling. All mutations use the server
//! command gate, including pending-entry ownership and blocking delivery.
use crate::{
    mark_modified, protocol, remove_expired,
    streams::{Stream, StreamEntry, StreamId},
    Entry, Store, Value,
};
use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Consumer {
    pub seen_at: u64,
    pub active_at: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct Pending {
    pub consumer: Vec<u8>,
    pub delivered_at: u64,
    pub deliveries: u64,
}
#[derive(Clone, Debug, Default)]
pub struct Group {
    pub last_delivered: StreamId,
    pub entries_read: Option<u64>,
    pub consumers: BTreeMap<Vec<u8>, Consumer>,
    pub pending: BTreeMap<StreamId, Pending>,
}
type Result<T> = std::result::Result<T, Vec<u8>>;
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)