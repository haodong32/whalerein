#![cfg(not(windows))]

use std::process::Command;

#[test]
fn executable_exits_with_a_platform_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_dsh-app-server-pipe"))
        .output()
        .expect("run the DSH App Server pipe executable");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim_end(),
        "The DSH App Server pipe component requires Windows."
    );
}
