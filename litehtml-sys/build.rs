use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use diffy::patch_set::{FileOperation, ParseOptions, PatchSet};
use diffy::Line;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let csrc_dir = manifest_dir.join("csrc");

    let engine_dir = env::var("CARGO_FEATURE_VENDORED")
        .is_ok()
        .then(|| patch_vendored(&manifest_dir, &out_dir));

    if let Some(engine_dir) = &engine_dir {
        build_vendored(engine_dir, &csrc_dir);
    } else {
        build_system(&csrc_dir);
    }

    write_bindings(&csrc_dir, &out_dir, engine_dir.as_deref(), &manifest_dir);

    println!("cargo:rerun-if-changed={}", csrc_dir.display());
}

/// Copy vendor/litehtml to OUT_DIR and apply patches/*.patch in file name order
fn patch_vendored(manifest_dir: &Path, out_dir: &Path) -> PathBuf {
    let vendor_dir = manifest_dir.join("vendor/litehtml");
    let patches_dir = manifest_dir.join("patches");
    let engine_dir = out_dir.join("litehtml");

    if engine_dir.exists() {
        fs::remove_dir_all(&engine_dir).expect("failed to remove the old engine copy");
    }
    for dir in ["include", "src"] {
        copy_sources(&vendor_dir.join(dir), &engine_dir.join(dir));
    }

    let mut patches = list_dir(&patches_dir);
    patches.retain(|path| path.extension() == Some(OsStr::new("patch")));
    patches.sort();
    for patch in &patches {
        if let Err(e) = apply_patch(patch, &engine_dir) {
            panic!("{} doesn't apply: {e}", patch.display());
        }
    }

    println!("cargo:rerun-if-changed={}", vendor_dir.display());
    println!("cargo:rerun-if-changed={}", patches_dir.display());
    engine_dir
}

fn list_dir(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .and_then(|entries| entries.map(|entry| Ok(entry?.path())).collect())
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
}

fn copy_sources(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("failed to create the engine copy");
    for path in list_dir(from) {
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_sources(&path, &target);
        } else {
            fs::write(target, read_lf(&path)).expect("failed to write the engine copy");
        }
    }
}

/// Git for Windows checks out CRLF by default, which patches don't match
fn read_lf(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn apply_patch(path: &Path, engine_dir: &Path) -> Result<(), String> {
    let text = read_lf(path);
    let mut parsed_lines = 0;

    for file in PatchSet::parse(&text, ParseOptions::unidiff()) {
        let file = file.map_err(|e| e.to_string())?;
        let name = match file.operation().strip_prefix(1) {
            FileOperation::Modify { original, modified } if original == modified => {
                original.into_owned()
            }
            other => {
                return Err(format!(
                    "only changes to existing files work, not {other:?}"
                ))
            }
        };
        let patch = file.patch().as_text().ok_or("binary patch")?;
        if patch.hunks().is_empty() {
            return Err(format!("{name}: no hunks"));
        }

        let target = engine_dir.join(&name);
        let source = fs::read_to_string(&target).map_err(|e| format!("{name}: {e}"))?;
        let patched = diffy::apply(&source, patch).map_err(|e| format!("{name}: {e}"))?;
        fs::write(&target, patched).map_err(|e| format!("{name}: {e}"))?;

        parsed_lines += 2; // the `---` and `+++` lines
        for hunk in patch.hunks() {
            let changes = hunk.lines().iter();
            parsed_lines += 1 + changes.filter(|l| !matches!(l, Line::Context(_))).count();
        }
    }

    // diffy ignores lines beyond the counts in a hunk header, and every hunk after them.
    let patch_lines = text
        .lines()
        .skip_while(|line| !line.starts_with("--- "))
        .filter(|line| line.starts_with(['-', '+', '@']))
        .count();
    if parsed_lines != patch_lines {
        return Err("a hunk header has the wrong line count".into());
    }
    Ok(())
}

/// Build from the patched C++ source in `engine_dir`
fn build_vendored(engine_dir: &Path, csrc_dir: &Path) {
    let gumbo_src = engine_dir.join("src/gumbo");
    let gumbo_include = gumbo_src.join("include");
    let gumbo_private_include = gumbo_include.join("gumbo");
    let litehtml_src = engine_dir.join("src");
    let litehtml_include = engine_dir.join("include");

    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc");
    let cpp = || {
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .std("c++17")
            .warnings(false)
            .define("_GLIBCXX_ASSERTIONS", None)
            .define("_LIBCPP_HARDENING_MODE", "_LIBCPP_HARDENING_MODE_FAST")
            .flag_if_supported("-fstack-protector-strong");
        if msvc {
            // The sources use exceptions, `and`, `or`, `not` and non-ASCII literals.
            build.flag("/EHsc").flag("/permissive-").flag("/utf-8");
        }
        build
    };

    // Each build emits its link line: dependents first

    // C wrapper (C++17)
    cpp()
        .file(csrc_dir.join("litehtml_c.cpp"))
        .include(&litehtml_include)
        .include(&gumbo_include)
        .compile("litehtml_c");

    // litehtml (C++17)
    cpp()
        .files(
            [
                "codepoint.cpp",
                "css_length.cpp",
                "css_selector.cpp",
                "css_tokenizer.cpp",
                "css_parser.cpp",
                "document.cpp",
                "document_container.cpp",
                "el_anchor.cpp",
                "el_base.cpp",
                "el_before_after.cpp",
                "el_body.cpp",
                "el_break.cpp",
                "el_cdata.cpp",
                "el_comment.cpp",
                "el_div.cpp",
                "element.cpp",
                "el_font.cpp",
                "el_image.cpp",
                "el_link.cpp",
                "el_para.cpp",
                "el_script.cpp",
                "el_space.cpp",
                "el_style.cpp",
                "el_table.cpp",
                "el_td.cpp",
                "el_text.cpp",
                "el_title.cpp",
                "el_tr.cpp",
                "encodings.cpp",
                "html.cpp",
                "html_tag.cpp",
                "html_microsyntaxes.cpp",
                "iterators.cpp",
                "media_query.cpp",
                "style.cpp",
                "stylesheet.cpp",
                "table.cpp",
                "url.cpp",
                "url_path.cpp",
                "utf8_strings.cpp",
                "web_color.cpp",
                "num_cvt.cpp",
                "strtod.cpp",
                "string_id.cpp",
                "css_properties.cpp",
                "line_box.cpp",
                "css_borders.cpp",
                "render_item.cpp",
                "render_block_context.cpp",
                "render_block.cpp",
                "render_inline_context.cpp",
                "render_table.cpp",
                "render_flex.cpp",
                "render_image.cpp",
                "formatting_context.cpp",
                "flex_item.cpp",
                "flex_line.cpp",
                "background.cpp",
                "gradient.cpp",
            ]
            .iter()
            .map(|f| litehtml_src.join(f)),
        )
        .include(&litehtml_include)
        .include(litehtml_include.join("litehtml"))
        .include(&litehtml_src)
        .include(&gumbo_include)
        .compile("litehtml");

    // Gumbo (C99)
    let mut gumbo = cc::Build::new();
    gumbo
        .files(
            [
                "attribute.c",
                "char_ref.c",
                "error.c",
                "parser.c",
                "string_buffer.c",
                "string_piece.c",
                "tag.c",
                "tokenizer.c",
                "utf8.c",
                "util.c",
                "vector.c",
            ]
            .iter()
            .map(|f| gumbo_src.join(f)),
        )
        .include(&gumbo_include)
        .include(&gumbo_private_include)
        .std("c99")
        .warnings(false)
        .flag_if_supported("-fstack-protector-strong");
    if msvc {
        gumbo.include(gumbo_src.join("visualc/include"));
    }
    gumbo.compile("gumbo");
}

/// Build against system-installed litehtml
fn build_system(csrc_dir: &Path) {
    // Find system litehtml via LITEHTML_DIR or common paths
    let litehtml_dir = env::var("LITEHTML_DIR").ok().map(PathBuf::from);

    let (include_dir, lib_dir) = if let Some(ref dir) = litehtml_dir {
        (dir.join("include"), dir.join("lib"))
    } else {
        // Search LIBRARY_PATH / C_INCLUDE_PATH (set by GUIX, Nix, etc.)
        let include_dir = find_header("litehtml.h").expect(
            "Cannot find litehtml headers. Set LITEHTML_DIR or enable the `vendored` feature.",
        );
        let lib_dir = find_library("liblitehtml.a")
            .expect("Cannot find liblitehtml. Set LITEHTML_DIR or enable the `vendored` feature.");
        (include_dir, lib_dir)
    };

    // Compile just the C wrapper against system headers
    // litehtml installs headers under include/litehtml/, and the C wrapper
    // does #include <litehtml.h>, so we need include/litehtml/ on the path.
    let litehtml_subdir = include_dir.join("litehtml");
    let effective_include = if litehtml_subdir.join("litehtml.h").exists() {
        &litehtml_subdir
    } else {
        &include_dir
    };

    cc::Build::new()
        .cpp(true)
        .file(csrc_dir.join("litehtml_c.cpp"))
        .include(effective_include)
        .std("c++17")
        .warnings(false)
        .compile("litehtml_c");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=litehtml");
}

/// Search include paths for a header file, return the directory containing it
fn find_header(name: &str) -> Option<PathBuf> {
    // Check C_INCLUDE_PATH and CPLUS_INCLUDE_PATH
    for var in &["C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH"] {
        if let Ok(paths) = env::var(var) {
            for path in paths.split(':') {
                let candidate = PathBuf::from(path);
                if candidate.join("litehtml").join(name).exists() {
                    return Some(candidate);
                }
            }
        }
    }
    // Check common system paths
    for prefix in &["/usr", "/usr/local"] {
        let candidate = PathBuf::from(prefix).join("include");
        if candidate.join("litehtml").join(name).exists() {
            return Some(candidate);
        }
    }
    None
}

/// Search library paths for a library file, return the directory containing it
fn find_library(name: &str) -> Option<PathBuf> {
    if let Ok(paths) = env::var("LIBRARY_PATH") {
        for path in paths.split(':') {
            let candidate = PathBuf::from(path);
            if candidate.join(name).exists() {
                return Some(candidate);
            }
        }
    }
    for prefix in &["/usr/lib", "/usr/local/lib", "/usr/lib/x86_64-linux-gnu"] {
        let candidate = PathBuf::from(prefix);
        if candidate.join(name).exists() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(feature = "buildtime-bindgen")]
fn write_bindings(
    csrc_dir: &Path,
    out_dir: &Path,
    engine_dir: Option<&Path>,
    _manifest_dir: &Path,
) {
    let out_bindings = out_dir.join("bindings.rs");

    let mut builder = bindgen::Builder::default()
        .header(csrc_dir.join("litehtml_c.h").to_str().unwrap())
        .allowlist_function("lh_.*")
        .allowlist_type("lh_.*")
        .derive_debug(true)
        .derive_default(true);

    if let Some(engine_dir) = engine_dir {
        let litehtml_include = engine_dir.join("include");
        let gumbo_include = engine_dir.join("src/gumbo/include");
        builder = builder
            .clang_arg(format!("-I{}", litehtml_include.to_str().unwrap()))
            .clang_arg(format!("-I{}", gumbo_include.to_str().unwrap()));
    }

    let bindings = builder.generate().expect("failed to generate bindings");

    bindings
        .write_to_file(out_bindings)
        .expect("failed to write bindings");
}

#[cfg(not(feature = "buildtime-bindgen"))]
fn write_bindings(
    _csrc_dir: &Path,
    out_dir: &Path,
    _engine_dir: Option<&Path>,
    manifest_dir: &Path,
) {
    let pregenerated = manifest_dir.join("src/bindings.rs");
    let out_bindings = out_dir.join("bindings.rs");
    std::fs::copy(&pregenerated, &out_bindings).expect("failed to copy pre-generated bindings");
    println!("cargo:rerun-if-changed={}", pregenerated.display());
}
