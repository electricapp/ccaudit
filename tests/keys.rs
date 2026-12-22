// `[keys]` in the config, as the web bundle applies it. The TUI's side is
// covered in src/ui.rs.
#![cfg(feature = "web")]
#![allow(clippy::unwrap_used)]

mod common;

use common::{Harness, read_stderr};

#[test]
fn web_applies_a_rebind_and_reports_one_it_cannot() {
    let h = Harness::new();
    let config = h.write_config("keys.json", r#"{"keys":{"down":"n","top":"enter"}}"#);
    let out_dir = h.root_path("bundle");
    let args = [
        "web",
        "--no-serve",
        "--offline",
        "--config",
        &config,
        "--out",
        &out_dir,
    ];
    let out = h.run(&args);

    let stderr = read_stderr(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("warning: keys.top: `enter`"), "{stderr}");
    let html = std::fs::read_to_string(format!("{out_dir}/index.html")).unwrap();
    assert!(html.contains(r#"var CCAUDIT_REBIND = {"j":"","n":"j"};"#));
}
