//! A test file of `whatwg_streams` that `Cargo.toml` does not name would never run on the `local` types.

use std::{fs, path::Path};

/// `helpers` holds no tests. `wpt` spawns with `tokio::spawn`, which needs `Send` futures.
/// `both_flavours` uses the two kinds of stream together. `calls_across_threads` calls a stream from
/// several threads, which `local` ones do not allow.
const NOT_LISTED: [&str; 4] = [
    "both_flavours.rs",
    "calls_across_threads.rs",
    "helpers.rs",
    "wpt.rs",
];

#[test]
fn every_file_is_listed() {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(package.join("Cargo.toml")).unwrap();

    let missing: Vec<String> = fs::read_dir(package.join("../whatwg_streams/tests"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".rs") && !NOT_LISTED.contains(&name.as_str()))
        .filter(|name| !manifest.contains(&format!("/tests/{name}\"")))
        .collect();

    assert!(missing.is_empty(), "add to Cargo.toml: {missing:?}");
}
