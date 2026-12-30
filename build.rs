//! Copies the limits file into every folder Cargo puts programs in, so that a
//! built program finds it beside itself.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets it"));
    let source = manifest.join("defuddle-limits.toml");
    println!("cargo::rerun-if-changed={}", source.display());
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets it"));
    // OUT_DIR is <profile>/build/<package>-<hash>/out.
    let profile = out
        .ancestors()
        .nth(3)
        .expect("OUT_DIR is under the profile folder");
    for folder in [
        profile.to_path_buf(),
        profile.join("deps"),
        profile.join("examples"),
    ] {
        fs::create_dir_all(&folder).expect("create the program folder");
        fs::copy(&source, folder.join("defuddle-limits.toml")).expect("copy the limits file");
    }
}
