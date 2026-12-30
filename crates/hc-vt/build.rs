// Derived from herdr-core crates/ghostty-vt/build.rs (Apache-2.0).
//! Builds libghostty-vt from the pinned Ghostty submodule with Zig, applying
//! local backport patches on a temporary copy inside `OUT_DIR`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest
        .join("../../vendor/ghostty")
        .canonicalize()
        .expect("vendor/ghostty missing: run `git submodule update --init --depth 1`");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let zon = fs::read_to_string(src.join("build.zig.zon"))
        .expect("vendor/ghostty missing: run `git submodule update --init --depth 1`");
    let version = zon
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == ".version").then_some(value.trim())
        })
        .and_then(|value| value.strip_prefix('"')?.split_once('"'))
        .map(|(version, _)| version)
        .filter(|version| !version.is_empty())
        .expect("expected .version in vendor/ghostty/build.zig.zon");
    let patched = patched_source(&src, &out);
    println!("cargo:rerun-if-env-changed=ZIG");

    let (target, host) = (
        std::env::var("TARGET").unwrap(),
        std::env::var("HOST").unwrap(),
    );
    let windows = target.contains("windows");
    let mut zig = PathBuf::from(std::env::var("ZIG").unwrap_or_else(|_| "zig".into()));
    // Zig on Windows fails starting its helpers when PATH holds certain links
    // (the folder junctions some installers make): it only needs Windows
    // itself and its own folder.
    let mut clean_path = None;
    if cfg!(windows) {
        zig = which(&zig)
            .unwrap_or_else(|| panic!("{zig:?} not found on PATH (Zig 0.16 required; or set ZIG)"));
        let root =
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
        clean_path = Some(
            std::env::join_paths([
                zig.parent().unwrap().to_path_buf(),
                root.join("System32"),
                root,
            ])
            .unwrap(),
        );
    }
    let mut build = Command::new(&zig);
    // Baseline CPU, never this machine's: an hc-tui binary may run on hosts
    // whose CPUs lack this one's features.
    build
        .current_dir(&patched)
        .args([
            "build",
            "-Demit-lib-vt",
            "-Doptimize=ReleaseFast",
            "-Dcpu=baseline",
        ])
        .arg(format!("-Dversion-string={version}"));
    if let Some(path) = clean_path {
        build.env("PATH", path);
    }
    // Only the static library is linked. Ghostty builds the xcframework whenever
    // it finds xcodebuild, and with only the Command Line Tools installed
    // /usr/bin/xcodebuild exists but fails.
    if target.contains("apple") {
        build.arg("-Demit-xcframework=false");
    }
    // Cross-compiling (the static musl Linux build), or Windows (its libc must
    // be named): Zig must build for it too.
    if target != host || windows {
        build.arg(format!("-Dtarget={}", zig_target(&target)));
    }
    let status = build
        .arg("--prefix")
        .arg(out.join("zig-out"))
        .arg("--cache-dir")
        .arg(out.join("zig-cache"))
        .status()
        .unwrap_or_else(|e| panic!("cannot run {zig:?} (Zig 0.16 required): {e}"));
    assert!(
        status.success(),
        "zig build of libghostty-vt failed: {status}"
    );

    // Keep only the static archive in the search path so the linker can't pick
    // the shared one. On Windows (MSVC) the static one has its own name.
    let lib = out.join("lib");
    fs::create_dir_all(&lib).unwrap();
    let name = if windows {
        "ghostty-vt-static.lib"
    } else {
        "libghostty-vt.a"
    };
    let lib_dir = out.join("zig-out/lib");
    let src_lib = lib_dir.join(name);
    assert!(
        src_lib.is_file(),
        "expected static archive {} (found: {:?})",
        src_lib.display(),
        fs::read_dir(&lib_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect::<Vec<_>>()
    );
    fs::copy(&src_lib, lib.join(name)).unwrap();
    fs::remove_dir_all(&patched).unwrap();
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!(
        "cargo:rustc-link-lib=static={}",
        if windows {
            "ghostty-vt-static"
        } else {
            "ghostty-vt"
        }
    );
}

fn patched_source(src: &Path, out: &Path) -> PathBuf {
    let dst = out.join("ghostty");
    if dst.exists() {
        fs::remove_dir_all(&dst).unwrap();
    }
    fs::create_dir_all(&dst).unwrap();
    for name in [
        "src",
        "build.zig",
        "build.zig.zon",
        "include",
        "pkg",
        "vendor",
        "zig-pkg",
    ] {
        let path = src.join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
            copy(&path, &dst.join(name));
        }
    }

    let patch = "kitty-upload.patch";
    println!("cargo:rerun-if-changed={patch}");
    apply_unified_patch(&dst, include_str!("kitty-upload.patch"));
    dst
}

/// Apply a standard unified diff directly in Rust so builds work without `git`
/// on `PATH` (for example inside Nix sandboxes).
fn apply_unified_patch(root: &Path, patch: &str) {
    let normalized_patch = patch.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized_patch.lines().collect();
    let mut i = 0;
    let mut applied_files = 0usize;

    while i < lines.len() {
        let Some(old_path) = lines[i].strip_prefix("--- ") else {
            i += 1;
            continue;
        };
        let new_path = lines
            .get(i + 1)
            .and_then(|l| l.strip_prefix("+++ "))
            .expect("unified diff missing +++ header");
        let rel = new_path
            .strip_prefix("b/")
            .or_else(|| old_path.strip_prefix("a/"))
            .unwrap_or(new_path);
        i += 2;

        let file_path = root.join(rel);
        let original = fs::read_to_string(&file_path)
            .unwrap_or_else(|e| panic!("cannot read {} for patching: {e}", file_path.display()))
            .replace("\r\n", "\n");
        let trailing_nl = original.ends_with('\n');
        let mut target: Vec<String> = original.lines().map(ToOwned::to_owned).collect();
        let mut delta: isize = 0;
        let mut applied_hunks = 0usize;

        while i < lines.len() && lines[i].starts_with("@@ ") {
            let (old_start, old_len, new_len) = parse_hunk_ranges(lines[i]);
            i += 1;
            let mut expected = Vec::new();
            let mut replacement = Vec::new();
            while i < lines.len() && (expected.len() < old_len || replacement.len() < new_len) {
                let line = lines[i];
                if line.is_empty() {
                    expected.push("");
                    replacement.push(String::new());
                } else if let Some(rest) = line.strip_prefix(' ') {
                    expected.push(rest);
                    replacement.push(rest.to_owned());
                } else if let Some(rest) = line.strip_prefix('-') {
                    expected.push(rest);
                } else if let Some(rest) = line.strip_prefix('+') {
                    replacement.push(rest.to_owned());
                } else if line == "\\ No newline at end of file" {
                    // Ignored; target keeps its existing newline style.
                } else {
                    panic!("unexpected patch line in {rel}: {line:?}");
                }
                i += 1;
            }
            assert_eq!(
                expected.len(),
                old_len,
                "hunk old length mismatch in {rel}: header says {old_len}, body has {}",
                expected.len()
            );
            assert_eq!(
                replacement.len(),
                new_len,
                "hunk new length mismatch in {rel}: header says {new_len}, body has {}",
                replacement.len()
            );

            let pos = (old_start as isize - 1 + delta) as usize;
            let actual: Vec<&str> = target
                .get(pos..pos + old_len)
                .unwrap_or_else(|| panic!("hunk out of bounds in {rel} at line {}", pos + 1))
                .iter()
                .map(String::as_str)
                .collect();
            assert_eq!(
                actual,
                expected,
                "hunk context mismatch in {rel} at line {}",
                pos + 1
            );

            target.splice(pos..pos + old_len, replacement);
            delta += new_len as isize - old_len as isize;
            applied_hunks += 1;
        }

        assert!(applied_hunks > 0, "patch header for {rel} had no hunks");
        let mut rendered = target.join("\n");
        if trailing_nl {
            rendered.push('\n');
        }
        fs::write(&file_path, rendered)
            .unwrap_or_else(|e| panic!("cannot write patched {}: {e}", file_path.display()));
        applied_files += 1;
    }

    assert!(applied_files > 0, "patch did not apply to any file");
}

fn parse_hunk_ranges(header: &str) -> (usize, usize, usize) {
    let body = header
        .strip_prefix("@@ -")
        .and_then(|s| s.split(" @@").next())
        .unwrap_or_else(|| panic!("invalid hunk header: {header:?}"));
    let mut parts = body.split_whitespace();
    let old = parts
        .next()
        .unwrap_or_else(|| panic!("missing old range in hunk header: {header:?}"));
    let new = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .unwrap_or_else(|| panic!("missing new range in hunk header: {header:?}"));
    let (old_start, old_len) = match old.split_once(',') {
        Some((start, len)) => (start.parse().unwrap(), len.parse().unwrap()),
        None => (old.parse().unwrap(), 1),
    };
    let new_len = match new.split_once(',') {
        Some((_, len)) => len.parse().unwrap(),
        None => 1,
    };
    (old_start, old_len, new_len)
}

fn copy(src: &Path, dst: &Path) {
    if src.is_dir() {
        fs::create_dir(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            copy(&entry.path(), &dst.join(entry.file_name()));
        }
    } else {
        fs::copy(src, dst).unwrap();
    }
}

/// Cargo's target triple as Zig names it: `x86_64-unknown-linux-musl` ->
/// `x86_64-linux-musl`, `aarch64-apple-darwin` -> `aarch64-macos`.
fn zig_target(triple: &str) -> String {
    let arch = triple.split('-').next().unwrap_or("native");
    let os = if triple.contains("apple") {
        "macos"
    } else if triple.contains("windows") {
        "windows"
    } else {
        "linux"
    };
    let abi = ["musl", "gnu", "msvc"]
        .into_iter()
        .find(|abi| triple.ends_with(abi));
    abi.map_or(format!("{arch}-{os}"), |abi| format!("{arch}-{os}-{abi}"))
}

/// A program's full path, as the shell would find it.
#[cfg(windows)]
fn which(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| [dir.join(program), dir.join(program).with_extension("exe")])
        .find(|p| p.is_file())
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn which(program: &Path) -> Option<PathBuf> {
    Some(program.to_path_buf())
}
