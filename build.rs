//! Stage the validated transcribe.cpp CPU/Vulkan runtime DLLs beside cargo's
//! binaries, adapted from `hex-vrc/build.rs`.
//!
//! In the default `dynamic-backends` posture transcribe.cpp ships its compute
//! backends (per-ISA CPU tiers + Vulkan) as DLL modules beside
//! `transcribe.dll`, and the native loader resolves them from the loaded
//! library's own directory. Windows has no rpath, so the DLL set must sit
//! next to every artifact that loads the library: the profile root (bins and
//! cargo's test PATH), `deps/`, `examples/`, and a `portable-runtime/` mirror
//! for packaging. Staging sweeps stale `transcribe*`/`ggml-*` backend DLLs
//! before copying the exact validated set, and never stages CUDA/ONNX payloads.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const REQUIRED_DLLS: [&str; 4] = [
    "transcribe.dll",
    "ggml.dll",
    "ggml-base.dll",
    "ggml-vulkan.dll",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for var in [
        "DEP_TRANSCRIBE_CPP_BIN_DIR",
        "DEP_TRANSCRIBE_CPP_RUNTIME_DIR",
        "DEP_TRANSCRIBE_CPP_MODULE_DIR",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    let Some(out_dir) = env::var_os("OUT_DIR").map(PathBuf::from) else {
        return Ok(());
    };
    let Some(profile_dir) = profile_dir(&out_dir) else {
        return Ok(());
    };
    let Some(bin_dir) = env::var_os("DEP_TRANSCRIBE_CPP_BIN_DIR").map(PathBuf::from) else {
        watch_posture_stamp(&profile_dir, "static");
        for dest in destinations(&profile_dir) {
            remove_stale_backends(&dest, &[]);
        }
        drop_empty_mirror(&profile_dir.join("portable-runtime"));
        return Ok(());
    };
    println!("cargo:rerun-if-changed={}", bin_dir.display());

    let dlls = validated_dll_set(&bin_dir)?;
    watch_posture_stamp(&profile_dir, "dynamic-backends");
    let destinations = destinations(&profile_dir);
    for dest in &destinations {
        remove_stale_backends(dest, &dlls);
    }
    for dest in &destinations {
        stage(&dlls, dest)?;
    }
    Ok(())
}

fn destinations(profile_dir: &Path) -> [PathBuf; 4] {
    [
        profile_dir.to_path_buf(),
        profile_dir.join("deps"),
        profile_dir.join("examples"),
        profile_dir.join("portable-runtime"),
    ]
}

fn remove_stale_backends(dest: &Path, keep: &[PathBuf]) {
    let Ok(entries) = fs::read_dir(dest) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_backend_dll_name(name) || keep.iter().any(|dll| file_name_is(dll, name)) {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            println!(
                "cargo:warning=could not remove stale backend DLL {}: {error}",
                path.display()
            );
        }
    }
}

fn drop_empty_mirror(mirror: &Path) {
    if mirror.is_dir()
        && let Err(error) = fs::remove_dir(mirror)
        && error.kind() != std::io::ErrorKind::DirectoryNotEmpty
    {
        println!(
            "cargo:warning=could not remove the empty portable-runtime mirror {}: {error}",
            mirror.display()
        );
    }
}

fn watch_posture_stamp(profile_dir: &Path, posture: &str) {
    let stamp = profile_dir.join(".prototype-1-backend-posture");
    println!("cargo:rerun-if-changed={}", stamp.display());
    if fs::read_to_string(&stamp).ok().as_deref() == Some(posture) {
        return;
    }
    if let Err(error) = fs::write(&stamp, posture) {
        println!(
            "cargo:warning=could not write the backend posture stamp {}: {error}",
            stamp.display()
        );
    }
}

fn profile_dir(out_dir: &Path) -> Option<PathBuf> {
    out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

fn validated_dll_set(bin_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(bin_dir).map_err(|error| {
        format!(
            "could not read the transcribe.cpp runtime dir {}: {error}",
            bin_dir.display()
        )
    })?;
    let mut dlls = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("could not list {}: {error}", bin_dir.display()))?
            .path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !has_dll_extension(name) {
            continue;
        }
        if !is_backend_dll_name(name) {
            return Err(format!(
                "unexpected DLL in the transcribe.cpp runtime dir {}: {name}; only the \
                 CPU/Vulkan backend set may ship, refusing to stage a possible CUDA/ONNX payload",
                bin_dir.display()
            ));
        }
        dlls.push(path);
    }
    for required in REQUIRED_DLLS {
        if !dlls.iter().any(|dll| file_name_is(dll, required)) {
            return Err(format!(
                "the transcribe.cpp runtime dir {} is missing the required DLL {required}",
                bin_dir.display()
            ));
        }
    }
    if !dlls.iter().any(|dll| is_cpu_tier_dll(dll)) {
        return Err(format!(
            "the transcribe.cpp runtime dir {} has no ggml-cpu-*.dll tier module; \
             a dynamic-backends build must ship at least one CPU backend",
            bin_dir.display()
        ));
    }
    dlls.sort();
    Ok(dlls)
}

fn has_dll_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
}

fn is_backend_dll_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    REQUIRED_DLLS.contains(&lower.as_str())
        || (lower.starts_with("ggml-cpu-") && has_dll_extension(&lower))
}

fn file_name_is(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

fn is_cpu_tier_dll(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.starts_with("ggml-cpu-") && has_dll_extension(&lower)
        })
}

fn stage(dlls: &[PathBuf], dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest)
        .map_err(|error| format!("could not create {}: {error}", dest.display()))?;
    for dll in dlls {
        let Some(name) = dll.file_name() else {
            continue;
        };
        let target = dest.join(name);
        if same_contents(dll, &target) {
            continue;
        }
        fs::copy(dll, &target).map_err(|error| {
            format!(
                "could not stage {} as {}: {error}",
                dll.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

fn same_contents(left: &Path, right: &Path) -> bool {
    let (Ok(left_meta), Ok(right_meta)) = (fs::metadata(left), fs::metadata(right)) else {
        return false;
    };
    if left_meta.len() != right_meta.len() {
        return false;
    }
    match (fs::read(left), fs::read(right)) {
        (Ok(left_bytes), Ok(right_bytes)) => left_bytes == right_bytes,
        _ => false,
    }
}
