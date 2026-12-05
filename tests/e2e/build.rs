//! snapbox finds the source of an inline expectation from `file!()`, which is
//! relative to this workspace, not the repository's.

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
    println!("cargo::rustc-env=CARGO_RUSTC_CURRENT_DIR={dir}");
}
