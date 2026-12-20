// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod aof;
mod arrays;
mod auth;
mod bitmaps;
mod cache;
mod clients;
mod cluster;
mod collections;
mod command_table;
mod connection;
mod dataset;
mod eviction;
mod expiry;
mod geo;
mod hyperloglog;
mod keyspace;
mod latency;
mod list_ops;
mod persistence;
mod protocol;
mod pubsub;
mod rdb;
mod replication;
mod slowlog;
mod sorted_sets;
mod stream_groups;
mod streams;
mod vector_sets;
mod waiters;

use dataset::Dataset;