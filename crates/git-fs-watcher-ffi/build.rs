use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let header_path = workspace_root.join("include").join("git_fs_watcher.h");

    println!("cargo:rerun-if-changed=src/lib.rs");
    println!("cargo:rerun-if-changed=cbindgen.toml");

    let config = cbindgen::Config::from_file(crate_dir.join("cbindgen.toml"))
        .expect("unable to load cbindgen.toml");

    let bindings = cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .expect("unable to generate C bindings");

    let mut rendered = Vec::new();
    bindings.write(&mut rendered);

    if let Some(parent) = header_path.parent() {
        fs::create_dir_all(parent).expect("create include dir");
    }

    let existing = fs::read(&header_path).ok();
    if existing.as_deref() != Some(rendered.as_slice()) {
        fs::write(&header_path, rendered).expect("write include/git_fs_watcher.h");
    }
}
