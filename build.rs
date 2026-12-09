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
//! Staging is a synchronization, not a plain copy: before anything is copied,
//! every destination is swept of files matching the transcribe/ggml backend
//! naming contract that are no longer in the validated set, so a shrunk
//! native backend set leaves no stale tier DLL behind for the loader to pick
//! up. The sweep is bounded to that naming contract; unrelated or future DLLs
//! in the profile directories are never deleted.
//!
//! The static posture (`--no-default-features`) produces no shared runtime
//! and sets no BIN_DIR metadata. It sweeps the same backend naming contract
//! from all four destinations and drops the portable-runtime mirror, so a
//! static build never loads DLLs staged by an earlier dynamic build.
//!
//! Cargo fingerprints each feature-posture variant of this script
//! separately, so after a dynamic -> static -> dynamic flip the incoming
//! variant would be reused as fresh and the swept DLL set would stay
//! missing. Both postures therefore rewrite a shared
//! `.hex-vrc-backend-posture` stamp in the profile root (only when the
//! posture actually changes) and watch it, forcing exactly one re-run per
//! flip that re-stages or re-sweeps the set.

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
    // stage. Sweep the backend naming contract from every destination an
    // earlier dynamic build may have staged into, so the static package is
    // self-contained and later packaging never picks up DLLs this posture
    // did not produce.
    let Some(bin_dir) = env::var_os("DEP_TRANSCRIBE_CPP_BIN_DIR") else {
        if let Some(out_dir) = env::var_os("OUT_DIR")
            && let Some(profile_dir) = profile_dir(Path::new(&out_dir))
        {
            watch_posture_stamp(&profile_dir, "static");
            for dest in destinations(&profile_dir) {
                remove_stale_backends(&dest, &[]);
            }
            drop_empty_mirror(&profile_dir.join("portable-runtime"));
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
    // Sweep every destination before copying anywhere so no destination is
    // left mixing a stale backend set with the current one.
    watch_posture_stamp(&profile_dir, "dynamic-backends");
    let destinations = destinations(&profile_dir);
    for dest in &destinations {
        remove_stale_backends(dest, &dlls);
    }
    for dest in &destinations {
        stage(&dlls, dest);
    }
}

/// The four directories that must hold exactly the current backend set:
/// the profile root (bins, and tests via cargo's PATH), `deps/` (older cargo
/// test-binary layouts), `examples/`, and the `portable-runtime` packaging
/// mirror.
fn destinations(profile_dir: &Path) -> [PathBuf; 4] {
    [
        profile_dir.to_path_buf(),
        profile_dir.join("deps"),
        profile_dir.join("examples"),
        profile_dir.join("portable-runtime"),
    ]
}

/// Remove files in `dest` that match the backend naming contract but are not
/// in `keep` (compared by file name, case-insensitively). With an empty
/// `keep` this clears the whole backend set, which is the static-posture
/// cleanup. Anything outside the naming contract is left untouched, so
/// unrelated or future DLLs in the profile directories are never deleted.
/// A missing destination is fine: nothing was staged there yet.
fn remove_stale_backends(dest: &Path, keep: &[PathBuf]) {
    let Ok(entries) = fs::read_dir(dest) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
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

/// Remove the portable-runtime mirror directory once the sweep has emptied
/// it. `remove_dir` refuses non-empty directories, so foreign files left in
/// the mirror are never deleted.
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

/// Cross-posture freshness signal. Cargo fingerprints each feature-posture
/// variant of this build script separately, so after a dynamic -> static ->
/// dynamic flip the incoming variant would be considered fresh and skipped
/// even though the other posture swept (or re-staged) the DLL set. Both
/// postures watch this shared stamp and rewrite it only when the posture
/// actually changes, so a flip forces one re-run that restores the correct
/// state and steady-state builds stay fresh. A directory watch on the
/// mirror was rejected: NTFS directory mtimes made cargo re-run the script
/// on every build (verified with a synthetic cargo feature-flip probe).
fn watch_posture_stamp(profile_dir: &Path, posture: &str) {
    let stamp = profile_dir.join(".hex-vrc-backend-posture");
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
            is_backend_dll_name(name),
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

/// The transcribe/ggml backend naming contract: the required libraries plus
/// the per-ISA `ggml-cpu-*.dll` tier modules. Manifest validation rejects
/// anything else in the native runtime dir (no CUDA/ONNX payloads), and the
/// stale sweep only ever deletes names matching this contract, so unrelated
/// or future DLLs in the destination directories are never removed.
fn is_backend_dll_name(name: &str) -> bool {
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
