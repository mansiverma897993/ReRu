// SPDX-License-Identifier: AGPL-3.0-only
#[allow(dead_code)]
#[path = "common/client.rs"]
mod client;
#[allow(dead_code)]
mod common;

use client::{Client, Reply};
use common::{temp_path, Server};
use std::fs;
use std::process::{Command, Output};

fn write_config(contents: &str) -> std::path::PathBuf {
    let path = temp_path("reru-config", ".conf");
    fs::write(&path, contents).unwrap();
    path
}

fn run_with_config(path: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reru"))
        .args(["--config", path.to_str().unwrap()])
        .output()
        .unwrap()
}

#[test]
fn config_file_supports_comments_and_quoted_values() {
    let path = write_config(
        "# server settings\n\
         requirepass \"a password\\x20with spaces\" # trailing comment\n",
    );
    let path_text = path.to_str().unwrap();
    let server = Server::start_with(&["--config", path_text]);
    fs::remove_file(path).unwrap();

    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"AUTH".as_slice(), b"a password with spaces".as_slice()]),
        Reply::Simple(b"OK".to_vec())
    );
}

#[test]
fn command_line_flags_override_config_file_values() {
    let path = write_config("requirepass \"file password\"\n");
    let path_text = path.to_str().unwrap();
    let server = Server::start_with(&["--config", path_text, "--requirepass", "cli-password"]);
    fs::remove_file(path).unwrap();

    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"AUTH".as_slice(), b"file password".as_slice()]),
        Reply::Error(b"WRONGPASS invalid username-password pair or user is disabled.".to_vec())
    );
    assert_eq!(
        client.call(&[b"AUTH".as_slice(), b"cli-password".as_slice()]),
        Reply::Simple(b"OK".to_vec())
    );
}

#[test]
fn unknown_keyword_reports_line_without_printing_password() {
    let path = write_config("requirepass secret-value\n\nnot-a-setting value\n");
    let output = run_with_config(&path);
    fs::remove_file(path).unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("line 3"), "{stderr}");
    assert!(stderr.contains("unknown configuration keyword"), "{stderr}");
    assert!(!stderr.contains("secret-value"), "{stderr}");
}

#[test]
fn invalid_setting_reports_its_line_number() {
    let path = write_config("# comment\nmaxclients not-a-number\n");
    let output = run_with_config(&path);
    fs::remove_file(path).unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("line 2"), "{stderr}");
    assert!(stderr.contains("maxclients"), "{stderr}");
}

#[test]
fn missing_config_file_aborts_startup() {
    let path = temp_path("reru-config-missing", ".conf");
    let output = run_with_config(&path);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("configuration file"), "{stderr}");
}
