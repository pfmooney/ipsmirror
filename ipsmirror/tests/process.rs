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
    wait_for_socket(state);
    server
}

fn wait_for_socket(state: &Path) {
    let start = Instant::now();
    while !state.join("admin/socket").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(5));
    }
}

fn terminate(server: &Child) {
    let pid = server.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
}

/// Stops the server, and returns its log.
fn stop(server: Child) -> String {
    terminate(&server);
    let output = server.wait_with_output().unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    log
}

#[test]
fn start_and_stop() {
    let dir = configured("log_format = \"json\"\ntrace_file = \"/dev/null\"\n");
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
    let lines = log.lines().map(serde_json::from_str::<serde_json::Value>);
    let lines: Vec<_> = lines.collect::<Result<_, _>>().unwrap();
    assert!(lines.iter().any(|line| line["message"] == "listening"));
    assert!(!state.join("admin/socket").exists());
    assert!(!run(dir, &["status"]).status.success());
}

#[test]
fn trace_in_state_dir() {
    let dir = configured("log_filter = \"trace\"\n");
    let dir = dir.path();
    let state = dir.join("state");
    let trace = state.join("trace.json");
    let config = fs::read_to_string(dir.join("config")).unwrap();
    fs::write(
        dir.join("config"),
        format!("{config}trace_file = {trace:?}\n"),
    )
    .unwrap();

    // The state directory is new at first, and then has the last trace.
    for _ in 0..2 {
        let server = serve(dir, &["serve"], &state);
        // The trace is buffered.
        let start = Instant::now();
        while fs::metadata(&trace).unwrap().len() == 0 {
            assert!(start.elapsed() < Duration::from_secs(10));
            assert!(run(dir, &["status"]).status.success());
        }
        let before = fs::read(&trace).unwrap();
        assert!(!run(dir, &["serve"]).status.success());
        assert!(fs::read(&trace).unwrap().starts_with(&before));
        stop(server);
        let after = fs::read(&trace).unwrap();
        assert!(after.starts_with(&before));
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&after).unwrap();
        assert!(entries.iter().any(|entry| entry["name"] == "listening"));
    }
}

#[test]
fn trace_is_optional() {
    let dir = configured("trace_file = \"/dev/null/trace\"\n");
    let server = serve(dir.path(), &["serve"], &dir.path().join("state"));
    let log = stop(server);
    assert!(
        log.contains("cannot create trace file /dev/null/trace"),
        "{log}"
    );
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

#[test]
fn log_formats() {
    for (format, expected) in [
        ("text", "listening address=127.0.0.1:"),
        ("logfmt", "message=listening address=127.0.0.1:"),
        ("json", r#""message":"listening","address":"127.0.0.1:"#),
    ] {
        let dir = configured(&format!("log_format = {format:?}\n"));
        let server = serve(dir.path(), &["serve"], &dir.path().join("state"));
        let log = stop(server);
        assert!(log.contains(expected), "{log}");
    }
}

/// Panics would end the server.
#[test]
#[cfg(target_os = "linux")]
fn full_disk_does_not_prevent_logging() {
    for format in ["text", "logfmt", "json"] {
        let settings = format!(
            "log_format = {format:?}\ntrace_file = \"/dev/full\"\nlog_filter = \"trace\"\n"
        );
        let dir = configured(&settings);
        let dir = dir.path();
        let full = fs::File::create("/dev/full").unwrap();
        let mut server = command(dir, &["serve"]).stderr(full).spawn().unwrap();
        wait_for_socket(&dir.join("state"));
        for _ in 0..20 {
            let status = run(dir, &["status"]);
            assert!(status.status.success(), "{format}: {status:?}");
        }
        terminate(&server);
        assert!(server.wait().unwrap().success(), "{format}");
    }
}
