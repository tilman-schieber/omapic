//! Embed rpath for ONNX Runtime's downloaded CUDA provider shared libraries
//! so `omapicd` finds them without needing `LD_LIBRARY_PATH`.

use std::path::PathBuf;

fn main() {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    let Some(cache) = cache else { return };
    let target = std::env::var("TARGET").unwrap_or_else(|_| "x86_64-unknown-linux-gnu".into());
    let base = cache.join("ort.pyke.io/dfbin").join(target);
    let Ok(entries) = std::fs::read_dir(&base) else { return };
    for entry in entries.flatten() {
        let lib_dir = entry.path().join("onnxruntime/lib");
        if lib_dir.join("libonnxruntime_providers_shared.so").is_file() {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
            break;
        }
    }
}
