# litehtml-sys

[![crates.io](https://img.shields.io/crates/v/litehtml-sys.svg)](https://crates.io/crates/litehtml-sys)

Raw FFI bindings for [litehtml](https://github.com/litehtml/litehtml) — a lightweight C++ HTML/CSS rendering engine.

This crate provides auto-generated bindings via `bindgen` through a C wrapper (litehtml is C++). For a safe Rust API, use the [`litehtml`](https://crates.io/crates/litehtml) crate instead.

## Features

- **`vendored`** (default) — compile litehtml from bundled source
- Disable to link against a system-installed litehtml (set `LITEHTML_DIR` or ensure headers/lib are on the search path); a system litehtml doesn't have the engine patches
- **`buildtime-bindgen`** — generate the bindings at build time instead of using the committed ones

## Requirements

C++17 compiler. `clang` only for `buildtime-bindgen`.

## Engine patches

`build.rs` applies `patches/*.patch` in file name order to a copy of `vendor/litehtml`. Each patch builds on the ones before it. To add one:

```sh
cd vendor/litehtml
git apply --index ../../patches/*.patch
# edit the files
git diff > ../../patches/NNNN-topic.patch
git reset --hard
```

Text before the first `---` line is a free-form header.
