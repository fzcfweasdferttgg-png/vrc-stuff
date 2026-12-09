//! Build script for hex-vrc.
//!
//! In the default `dynamic-backends` posture transcribe.cpp ships its compute
//! backends (per-ISA CPU tiers + Vulkan) as DLL modules beside
//! `transcribe.dll`, and the native loader resolves them from the loaded
//! library's own directory. Windows has no rpath, so the DLL set must sit
//! next to every artifact that loads the library: the bin in the profile
//! root, examples in `examples/`, and — because cargo runs test binaries
//! with the profile root on PATH — the profile root covers tests too.
//! (`deps/` is staged as well for older cargo layouts that emit test
//! binaries there.)
//!
//! The pinned transcribe-cpp-sys staging computes the profile directory as a
//! fixed OUT_DIR ancestor depth, which lands inside `build/` under cargo
//! 1.100's `target/<profile>/build/<pkg>/<hash>/out` layout, so binaries
//! would not find the DLLs. This script re-stages the exact validated DLL set
//! from the forwarded `DEP_TRANSCRIBE_CPP_BIN_DIR` layout-robustly, and
//! mirrors it into `target/<profile>/portable-runtime/` for later packaging.
//!
//! The static posture (`--no-default-features`) produces no shared runtime,
//! sets no BIN_DIR metadata, and this script does nothing.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// DLLs every Windows dynamic-backends build must produce besides the per-ISA
/// `ggml-cpu-*.dll` tier modules. Anything else in the runtime dir (CUDA,
/// ROCm, ONNX, ...) is rejected rather than staged.
const REQUIRED_DLLS: [&str; 4] = [
    "transcribe.dll",
    "ggml.dll",
    "ggml-base.dll",
    "ggml-vulkan.dll",
];

fn main() {
    // Re-run only when the forwarded native metadata or the produced DLL set
    // changes (feature flips, native rebuilds), not on package file edits.
    for var in [
        "DEP_TRANSCRIBE_CPP_BIN_DIR",
        "DEP_TRANSCRIBE_CPP_RUNTIME_DIR",
        "DEP_TRANSCRIBE_CPP_MODULE_DIR",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Static posture: the sys crate emits no runtime metadata, nothing to
    // stage. Drop a stale portable-runtime mirror from an earlier dynamic
    // build so later packaging never picks up DLLs this posture did not
    // produce.
    let Some(bin_dir) = env::var_os("DEP_TRANSCRIBE_CPP_BIN_DIR") else {
        if let Some(out_dir) = env::var_os("OUT_DIR")
            && let Some(profile_dir) = profile_dir(Path::new(&out_dir))
        {
            let stale = profile_dir.join("portable-runtime");
            if stale.is_dir()
                && let Err(error) = fs::remove_dir_all(&stale)
            {
                println!(
                    "cargo:warning=could not remove stale {} from an earlier \
                     dynamic build: {error}",
                    stale.display()
                );
            }
        }
        return;
    };
    let bin_dir = PathBuf::from(bin_dir);
    println!("cargo:rerun-if-changed={}", bin_dir.display());

    let dlls = validated_dll_set(&bin_dir);

    let Some(out_dir) = env::var_os("OUT_DIR") else {
        panic!("OUT_DIR is not set for the hex-vrc build script");
    };
    let out_dir = PathBuf::from(out_dir);
    let Some(profile_dir) = profile_dir(&out_dir) else {
        panic!(
            "could not locate the cargo profile directory above OUT_DIR {}; \
             refusing to stage transcribe.cpp DLLs",
            out_dir.display()
        );
    };

    // Windows resolves a process's DLLs from the exe's own directory (bins
    // in the profile root, examples in examples/) and cargo runs test
    // binaries with the profile root on PATH; deps/ covers older cargo
    // layouts. The portable-runtime mirror is the stable packaging input.
    for dest in [
        profile_dir.clone(),
        profile_dir.join("deps"),
        profile_dir.join("examples"),
        profile_dir.join("portable-runtime"),
    ] {
        stage(&dlls, &dest);
    }
}

/// Cargo 1.100 lays OUT_DIR out as `<profile>/build/<pkg>/<hash>/out` (older
/// cargo: `<profile>/build/<pkg>-<hash>/out`); in both, the profile root is
/// the parent of the `build` component above OUT_DIR.
fn profile_dir(out_dir: &Path) -> Option<PathBuf> {
    out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

/// Read the exact DLL set the native build produced and validate it against
/// the CPU/Vulkan-only contract: the required libraries, per-ISA CPU tier
/// modules, nothing else. A single unexpected DLL fails the build so no CUDA
/// or ONNX payload can slip into the staged runtime.
fn validated_dll_set(bin_dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(bin_dir).unwrap_or_else(|error| {
        panic!(
            "could not read the transcribe.cpp runtime dir {}: {error}",
            bin_dir.display()
        )
    });
    let mut dlls = Vec::new();
    for entry in entries {
        let path = entry
            .unwrap_or_else(|error| panic!("could not list {}: {error}", bin_dir.display()))
            .path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.to_ascii_lowercase().ends_with(".dll") {
            continue;
        }
        assert!(
            is_expected_dll(name),
            "unexpected DLL in the transcribe.cpp runtime dir {}: {name}; only the \
             CPU/Vulkan backend set may ship, refusing to stage a possible CUDA/ONNX payload",
            bin_dir.display()
        );
        dlls.push(path);
    }
    for required in REQUIRED_DLLS {
        assert!(
            dlls.iter().any(|dll| file_name_is(dll, required)),
            "the transcribe.cpp runtime dir {} is missing the required DLL {required}",
            bin_dir.display()
        );
    }
    assert!(
        dlls.iter().any(|dll| is_cpu_tier_dll(dll)),
        "the transcribe.cpp runtime dir {} has no ggml-cpu-*.dll tier module; \
         a dynamic-backends build must ship at least one CPU backend",
        bin_dir.display()
    );
    dlls.sort();
    dlls
}

fn is_expected_dll(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    REQUIRED_DLLS.contains(&lower.as_str())
        || (lower.starts_with("ggml-cpu-") && lower.ends_with(".dll"))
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
            lower.starts_with("ggml-cpu-") && lower.ends_with(".dll")
        })
}

fn stage(dlls: &[PathBuf], dest: &Path) {
    fs::create_dir_all(dest)
        .unwrap_or_else(|error| panic!("could not create {}: {error}", dest.display()));
    for dll in dlls {
        let Some(name) = dll.file_name() else {
            continue;
        };
        let target = dest.join(name);
        if same_contents(dll, &target) {
            continue;
        }
        fs::copy(dll, &target).unwrap_or_else(|error| {
            panic!(
                "could not stage {} as {}: {error}",
                dll.display(),
                target.display()
            )
        });
    }
}

/// Skip rewriting an already-staged DLL so rebuilds do not churn mtimes or
/// trip over a running binary that has the DLL locked.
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
