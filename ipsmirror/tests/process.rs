// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the program as a whole, from start to end.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// A directory with a configuration, whose `state_dir` is `state`.
fn configured(settings: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let config = format!("listen = \"127.0.0.1:0\"\nstate_dir = {state:?}\noffline = true\n");
    fs::write(dir.path().join("config"), config + settings).unwrap();
    dir
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ipsmirror"));
    let command_ref = command.arg("--config").arg(dir.join("config"));
    command_ref.args(args).env_remove("RUST_LOG");
    command
}

fn run(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().unwrap()
}

/// Starts a server, and waits until it accepts commands.
fn serve(dir: &Path, args: &[&str], state: &Path) -> Child {
    let mut server = command(dir, args);
    let server = server.stderr(Stdio::piped()).spawn().unwrap();
    let start = Instant::now();
    while !state.join("admin/socket").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(5));
    }
    server
}

/// Stops the server, and returns its log.
fn stop(server: Child) -> String {
    let pid = server.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    let output = server.wait_with_output().unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    log
}

#[test]
fn start_and_stop() {
    let dir = configured("");
    let dir = dir.path();
    let state = dir.join("state");
    let server = serve(dir, &["serve"], &state);

    // A second one must not take over the socket.
    let second = run(dir, &["serve"]);
    assert!(!second.status.success());
    let added = run(dir, &["repo", "add", "a", "http://main"]);
    assert!(added.status.success(), "{added:?}");
    let list = run(dir, &["repo", "list"]);
    assert_eq!(list.stdout, b"a http://main\n");

    let log = stop(server);
    assert!(log.contains("listening"), "{log}");
    assert!(!state.join("admin/socket").exists());
    assert!(!run(dir, &["status"]).status.success());
}

#[test]
fn state_dir_option() {
    let dir = configured("");
    let dir = dir.path();
    let other = dir.join("other");
    let option = ["--state-dir", other.to_str().unwrap()];
    let server = serve(dir, &[&option[..], &["serve"]].concat(), &other);
    assert!(!dir.join("state").exists());
    fs::remove_file(dir.join("config")).unwrap();
    let status = run(dir, &[&option[..], &["status"]].concat());
    assert!(status.status.success(), "{status:?}");
    stop(server);
}

#[test]
fn errors_name_each_cause_once() {
    let dir = configured("");
    // In the way of the state directory.
    fs::write(dir.path().join("state"), "").unwrap();
    let output = run(dir.path(), &["serve"]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(error.matches("os error").count(), 1, "{error}");
}
