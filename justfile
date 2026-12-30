set windows-shell := ["pwsh.exe", "-NoLogo", "-Command"]

default:
    @just --choose

# Type-check the whole workspace on Windows with rustup stable + Zig 0.16.
check:
    $env:ZIG = (mise which zig --tool zig@0.16.0); cargo +stable check --workspace

# Run unit tests across all workspace crates.
test:
    $env:ZIG = (mise which zig --tool zig@0.16.0); cargo +stable test --workspace --lib

# Build the debug binary.
build:
    $env:ZIG = (mise which zig --tool zig@0.16.0); cargo +stable build -p hc-tui

# Build the optimized release binary.
release:
    $env:ZIG = (mise which zig --tool zig@0.16.0); cargo +stable build --release -p hc-tui

# Install the release binary into %USERPROFILE%\.local\bin.
install:
    $dest = Join-Path $env:USERPROFILE '.local\bin'; New-Item -ItemType Directory -Force -Path $dest | Out-Null; Copy-Item -LiteralPath 'target\release\hc-tui.exe' -Destination (Join-Path $dest 'hc-tui.exe') -Force

# Run hc-tui against the local hc server.
run:
    $env:ZIG = (mise which zig --tool zig@0.16.0); cargo +stable run --release -p hc-tui
