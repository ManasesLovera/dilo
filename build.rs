//! Finds libvosk and records its directory as the runtime library path.

use std::{env, path::PathBuf};

const DEFAULT: &str = ".local/share/dilo/vosk-linux-x86_64-0.3.45/vosk-linux-x86_64-0.3.45";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=VOSK_LIB_DIR");
    println!("cargo::rerun-if-env-changed=HOME");
    let dir = match env::var_os("VOSK_LIB_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(DEFAULT),
    };
    let library = dir.join("libvosk.so");
    println!("cargo::rerun-if-changed={}", library.display());
    // The runtime path must be absolute.
    match dir.canonicalize() {
        Ok(dir) if library.is_file() => {
            println!("cargo::rustc-link-search=native={}", dir.display());
            println!("cargo::rustc-link-arg=-Wl,-rpath,{}", dir.display());
            // Also beside an installed binary: ~/.local/bin/dilo finds
            // ~/.local/lib/dilo/libvosk.so through `dilo install`.
            println!("cargo::rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/dilo");
            println!("cargo::rustc-env=DILO_VOSK_LIB_DIR={}", dir.display());
        }
        _ => println!(
            "cargo::error=libvosk.so not found in {:?}. Unpack vosk-linux-x86_64-0.3.45.zip \
             from https://github.com/alphacep/vosk-api/releases/tag/v0.3.45 there, or set \
             VOSK_LIB_DIR to the directory that has libvosk.so",
            dir
        ),
    }
}
