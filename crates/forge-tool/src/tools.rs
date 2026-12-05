//! Integrated cross-compilation & Cargo utility bridges (`xwin`, `zigbuild`,
//! `wasm`, `sweep`/`gc`, `pgo`) plus PC / WSL2 / Linux / MSVC / WASM host
//! optimizations.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::front;
use crate::wrapper::WINDOWS_MSVC;

/// True when running inside Windows Subsystem for Linux (WSL1/WSL2).
pub fn is_wsl() -> bool {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| {
                let lower = s.to_ascii_lowercase();
                lower.contains("microsoft") || lower.contains("wsl")
            })
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when `path` is on a Windows DrvFs mount (`/mnt/c/...`) under WSL2,
/// where 9p I/O is orders of magnitude slower than native ext4.
pub fn is_slow_wsl_path(path: &Path) -> bool {
    if !is_wsl() {
        return false;
    }
    let s = path.to_string_lossy();
    let Some(rest) = s.strip_prefix("/mnt/") else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'/'
}

/// Available RAM in MiB on Linux/WSL2 from `/proc/meminfo`, used to avoid OOM
/// when sizing parallel rustc jobs.
pub fn available_ram_mib() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let content = fs::read_to_string("/proc/meminfo").ok()?;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb: usize = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Search `PATH` for an executable `name`.
pub fn on_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// True when `clang` and `wild` are both available on Linux and fast-linking
/// has not been disabled with `FORGE_FAST_LINKER=0`.
pub fn has_fast_linux_linker() -> bool {
    #[cfg(target_os = "linux")]
    {
        if env::var("FORGE_FAST_LINKER").as_deref() == Ok("0") {
            return false;
        }
        on_path("clang").is_some() && on_path("wild").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Locate a cached `xwin` CRT + Windows SDK directory (populated by
/// `cargo-xwin` or `xwin splat`).
pub fn find_xwin_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = env::var_os("XWIN_CACHE_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(dir));
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(xdg).join("cargo-xwin/xwin"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        let h = PathBuf::from(home);
        candidates.push(h.join(".cache/cargo-xwin/xwin"));
        candidates.push(h.join(".xwin"));
    }
    candidates.into_iter().find(|p| p.join("crt").is_dir() && p.join("sdk").is_dir())
}

/// Extra rustc `-Clink-arg=/libpath:...` flags for cross-linking MSVC targets
/// from Linux/WSL2/macOS using a local `xwin` CRT/SDK cache.
pub fn xwin_link_args(target: &str) -> Vec<String> {
    let arch = if target.starts_with("x86_64-") {
        "x86_64"
    } else if target.starts_with("aarch64-") {
        "aarch64"
    } else {
        return Vec::new();
    };
    let Some(root) = find_xwin_dir() else {
        return Vec::new();
    };
    let dirs = [
        root.join("crt/lib").join(arch),
        root.join("sdk/lib/um").join(arch),
        root.join("sdk/lib/ucrt").join(arch),
    ];
    dirs.into_iter()
        .filter(|d| d.is_dir())
        .map(|d| format!("-Clink-arg=/libpath:{}", d.display()))
        .collect()
}

/// `forge xwin [build|check|test|...]` — cross-compile to Windows MSVC with
/// Forge + `cargo-xwin` (or native `forge` + auto-detected `xwin` SDK cache).
pub fn xwin_cmd(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        eprintln!(
            "usage: forge xwin [build|check|test|run|...] [cargo args]\n\
             Cross-compiles for Windows MSVC using Forge + cargo-xwin / xwin SDK cache.\n\
             Defaults to `build --target {WINDOWS_MSVC}`."
        );
        return 0;
    }
    let has_subcmd = args
        .first()
        .is_some_and(|a| !a.starts_with('-'));
    let mut forwarded = Vec::with_capacity(args.len() + 4);
    if !has_subcmd {
        forwarded.push("build".to_string());
    }
    let has_target = args.iter().any(|a| a == "--target" || a.starts_with("--target="));
    if !has_target {
        forwarded.push("--target".to_string());
        forwarded.push(WINDOWS_MSVC.to_string());
    }
    forwarded.extend(args.iter().cloned());

    // Prefer `cargo-xwin` when installed and no local xwin cache is already
    // splatted, so `cargo-xwin` can automatically download the Windows SDK.
    if find_xwin_dir().is_none()
        && let Some(cargo_xwin) = on_path("cargo-xwin")
    {
        return run_external_cargo_tool(&cargo_xwin, "xwin", &forwarded);
    }
    front::cargo(&forwarded)
}

/// `forge zigbuild [build|check|test|...]` — cross-compile Linux glibc targets
/// (including versioned glibc like `x86_64-unknown-linux-gnu.2.17`) using
/// `cargo-zigbuild` with Forge's backend wired in.
pub fn zigbuild_cmd(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        eprintln!(
            "usage: forge zigbuild [build|check|test|...] [--target TRIPLE[.GLIBC]] [cargo args]\n\
             Cross-compiles using cargo-zigbuild with the Forge backend."
        );
        return 0;
    }
    let Some(tool) = on_path("cargo-zigbuild") else {
        eprintln!("forge zigbuild: `cargo-zigbuild` not found on PATH (install with `cargo install cargo-zigbuild`)");
        return 1;
    };
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    if !args.first().is_some_and(|a| !a.starts_with('-')) {
        forwarded.push("build".to_string());
    }
    forwarded.extend(args.iter().cloned());
    run_external_cargo_tool(&tool, "zigbuild", &forwarded)
}

/// `forge wasm [build|check|pack|opt|bindgen] [args...]` — ergonomic WASM
/// workflow with automatic `-Cpanic=abort` (so `forge-wasm` compiles directly
/// without falling back to LLVM) plus `wasm-pack`, `wasm-opt`, `wasm-bindgen`.
pub fn wasm_cmd(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            eprintln!(
                "usage:\n  \
                 forge wasm [build|check|test] [--wasi] [cargo args]\n  \
                 forge wasm pack [wasm-pack args]\n  \
                 forge wasm opt [wasm-opt args]\n  \
                 forge wasm bindgen [wasm-bindgen args]"
            );
            0
        }
        Some("pack") => run_simple_tool("wasm-pack", &args[1..]),
        Some("opt") => run_simple_tool("wasm-opt", &args[1..]),
        Some("bindgen") => run_simple_tool("wasm-bindgen", &args[1..]),
        _ => {
            let mut target = "wasm32-unknown-unknown";
            let mut forwarded = Vec::with_capacity(args.len() + 4);
            let mut has_subcmd = false;
            let mut has_target = false;
            for (i, a) in args.iter().enumerate() {
                if a == "--wasi" {
                    target = "wasm32-wasip1";
                    continue;
                }
                if i == 0 && !a.starts_with('-') {
                    has_subcmd = true;
                }
                if a == "--target" || a.starts_with("--target=") {
                    has_target = true;
                }
                forwarded.push(a.clone());
            }
            if !has_subcmd {
                forwarded.insert(0, "build".to_string());
            }
            if !has_target {
                forwarded.push("--target".to_string());
                forwarded.push(target.to_string());
            }
            // Ensure wasm32 builds use panic=abort by default so forge-wasm
            // compiles every unit instead of falling back to LLVM.
            let prev = env::var("RUSTFLAGS").unwrap_or_default();
            if !prev.contains("panic=") {
                let next = if prev.is_empty() {
                    "-Cpanic=abort".to_string()
                } else {
                    format!("{prev} -Cpanic=abort")
                };
                // SAFETY: single-threaded CLI dispatch before spawning cargo.
                unsafe { env::set_var("RUSTFLAGS", next) };
            }
            front::cargo(&forwarded)
        }
    }
}

/// `forge sweep` / `forge gc` — prune the shared Forge store and delegate to
/// `cargo-sweep` or `cargo-gc` when installed.
pub fn sweep_cmd(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        eprintln!(
            "usage: forge sweep [--store-only | cargo-sweep args]\n\
             Prunes the Forge build store and runs `cargo-sweep` / `cargo-gc` if installed."
        );
        return 0;
    }
    let store_code = front::store_cmd(&["gc".to_string()]);
    if args.iter().any(|a| a == "--store-only") {
        return store_code;
    }
    if let Some(sweep) = on_path("cargo-sweep") {
        let mut cmd = Command::new(sweep);
        cmd.arg("sweep");
        if args.is_empty() {
            cmd.args(["--time", "30"]);
        } else {
            cmd.args(args);
        }
        return cmd.status().ok().and_then(|s| s.code()).unwrap_or(1);
    }
    if let Some(gc) = on_path("cargo-gc") {
        let mut cmd = Command::new(gc);
        cmd.arg("gc").args(args);
        return cmd.status().ok().and_then(|s| s.code()).unwrap_or(1);
    }
    store_code
}

/// `forge pgo [args...]` — delegate to `cargo-pgo` if installed.
pub fn pgo_cmd(args: &[String]) -> i32 {
    run_simple_tool("cargo-pgo", args)
}

fn run_simple_tool(name: &str, args: &[String]) -> i32 {
    let Some(bin) = on_path(name) else {
        eprintln!("forge: `{name}` not found on PATH");
        return 1;
    };
    Command::new(bin)
        .args(args)
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(1)
}

fn run_external_cargo_tool(bin: &Path, subcmd: &str, args: &[String]) -> i32 {
    let mut cmd = Command::new(bin);
    cmd.arg(subcmd).args(args);
    cmd.status().ok().and_then(|s| s.code()).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xwin_link_args_returns_empty_for_unknown_arch() {
        assert!(xwin_link_args("wasm32-unknown-unknown").is_empty());
    }

    #[test]
    fn slow_wsl_path_only_flags_drvfs_mounts() {
        // Non-mnt paths are never flagged regardless of host OS.
        assert!(!is_slow_wsl_path(Path::new("/home/ay/src/forge")));
        assert!(!is_slow_wsl_path(Path::new("/tmp/build")));
    }

    #[test]
    fn available_ram_mib_is_positive_on_linux() {
        #[cfg(target_os = "linux")]
        assert!(available_ram_mib().is_some_and(|mb| mb > 0));
    }
}
