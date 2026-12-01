mod common;

use common::{json, recdr};

#[test]
fn gui_is_refused_where_there_is_no_app() {
    // There the app opens a window, which a test cannot close.
    if cfg!(any(windows, target_os = "macos")) {
        return;
    }
    // On Linux there is none without an X server, and the release build has none at all.
    let output = recdr().arg("gui").env_remove("DISPLAY").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        json(&output.stderr)["error"]["code"],
        "unsupported_platform"
    );
}

#[test]
fn help_lists_export_and_gui() {
    let output = recdr().arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("export"), "{help}");
    assert!(help.contains("gui"), "{help}");
}
