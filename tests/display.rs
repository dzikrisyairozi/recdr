//! `recdr display` and `--display`. The ignored tests start real X servers and need
//! Xvfb, openbox and x11vnc: `cargo test --test display -- --ignored --test-threads=1`.
#![cfg(target_os = "linux")]

mod common;

use std::path::PathBuf;
use std::process::Output;

use common::{json, out_dir, recdr};
use serde_json::Value;

/// A display number no desktop uses, and a state directory of this test's own.
const DISPLAY: &str = ":97";

fn state(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("recdr-test-{}-state-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn run(state: &PathBuf, args: &[&str]) -> Output {
    recdr()
        .env("XDG_STATE_HOME", state)
        .args(args)
        .output()
        .unwrap()
}

fn ok(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    json(&output.stdout)
}

fn error_code(output: &Output) -> (Option<i32>, String) {
    let code = json(&output.stderr)["error"]["code"]
        .as_str()
        .unwrap()
        .to_owned();
    (output.status.code(), code)
}

#[test]
fn bad_displays_and_sizes_are_usage_errors() {
    let state = state("usage");
    for args in [
        &["--display", "host:0", "monitors"][..],
        &["--display", "x", "display", "up"],
        &["display", "up", "--size", "10x10"],
        &["display", "up", "--no-vnc", "--vnc-port", "6000"],
    ] {
        assert_eq!(
            error_code(&run(&state, args)),
            (Some(2), "usage".into()),
            "{args:?}"
        );
    }
}

#[test]
fn a_display_that_was_never_started_is_down_and_not_listed() {
    let state = state("never");
    let down = ok(&run(&state, &["--display", ":96", "display", "down"]));
    assert_eq!(down["running"], false);
    assert_eq!(down["display"], ":96");
    let listed = ok(&run(&state, &["display", "status"]));
    assert_eq!(listed["displays"], serde_json::json!([]));
    let watch = run(&state, &["--display", ":96", "display", "watch"]);
    assert_eq!(error_code(&watch), (Some(1), "display_failed".into()));
}

/// Up, used, and down again, and nothing left running.
#[test]
#[ignore]
fn a_display_comes_up_records_and_goes_down() {
    let state = state("cycle");
    let on = |args: &[&str]| run(&state, &[&["--display", DISPLAY], args].concat());

    let up = ok(&on(&["display", "up", "--size", "800x600"]));
    assert_eq!(up["running"], true, "{up}");
    assert_eq!(up["size"], "800x600");
    assert_eq!(up["vnc"], "127.0.0.1:5997");
    // A second `up` finds it running and keeps its size.
    let again = ok(&on(&["display", "up", "--size", "1024x768"]));
    assert_eq!(again, up);
    let listed = ok(&on(&["display", "status"]));
    assert_eq!(listed["displays"], serde_json::json!([up.clone()]));

    // --display reaches the recorder that `start` spawns, too.
    let monitors = ok(&on(&["monitors"]));
    assert_eq!(monitors["monitors"][0]["bounds"]["width"], 800);
    let out = out_dir("display-cycle");
    let out = out.to_str().unwrap();
    let started = ok(&on(&[
        "start",
        "--monitor",
        "0",
        "--format",
        "none",
        "--out",
        out,
    ]));
    assert_eq!(
        (started["width"].clone(), started["height"].clone()),
        (800.into(), 600.into())
    );
    let id = started["id"].as_str().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let stopped = ok(&on(&["stop", id, "--out", out]));
    assert!(stopped["frames_stored"].as_u64().unwrap() >= 1);

    // The VNC server takes connections on 127.0.0.1 only.
    assert!(std::net::TcpStream::connect("127.0.0.1:5997").is_ok());

    let down = ok(&on(&["display", "down"]));
    assert_eq!(down["running"], false);
    assert!(std::net::TcpStream::connect("127.0.0.1:5997").is_err());
    let monitors = on(&["monitors"]);
    assert_eq!(
        error_code(&monitors),
        (Some(1), "unsupported_platform".into())
    );
    let listed = ok(&on(&["display", "status"]));
    assert_eq!(listed["displays"], serde_json::json!([]));
}

/// A display another X server has is not taken over.
#[test]
#[ignore]
fn a_display_in_use_is_refused() {
    let state = state("in-use");
    let mut other = std::process::Command::new("Xvfb")
        .args([":95", "-nolisten", "tcp"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let up = run(&state, &["--display", ":95", "display", "up", "--no-vnc"]);
    let _ = other.kill();
    let _ = other.wait();
    let (code, error) = error_code(&up);
    assert_eq!((code, error.as_str()), (Some(1), "display_failed"));
    assert!(String::from_utf8_lossy(&up.stderr).contains("in use"));
}
