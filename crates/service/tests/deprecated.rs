//! #928: `clast-browserd` still takes the daemon's arguments for one release
//! and says what replaces it. The other tests start the daemon by this name.

use std::process::Command;

#[test]
fn the_old_name_points_to_the_new_one() {
    let out = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("clast-browserd is deprecated; run `clast-browser serve` instead\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("usage: clast-browser serve --socket PATH"),
        "{stderr}"
    );
}
