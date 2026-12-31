use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

// Runtime assets included directly by Rust. The rest of cef/ is built and
// versioned separately. Keep the build fingerprint distinct from daemon RPC
// compatibility and from the signed release artifact digest.
const EMBEDDED: &[&str] = &[
    "cef/reveal_script.js",
    "cef/shadow_dom.js",
    "data/pdf_cmaps.bin.gz",
    "data/public_suffix_list.txt.gz",
    "data/site-rules.json",
    "skills/pleb/SKILL.md",
];

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn collect_sources(root: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_sources(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem == "tests" || stem.ends_with("_tests"))
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Ignore bodies of top-level, unconditionally test-only modules and helper
/// functions. Rust's tokenization keeps raw strings, comments and nested
/// braces opaque. Unrecognized syntax is always hashed in full.
fn hash_source(mut hash: u64, source: &str) -> u64 {
    if !source.contains("#[cfg(test)]") {
        return fnv1a_update(hash, source.as_bytes());
    }
    let Ok(stream) = source.parse::<TokenStream>() else {
        return fnv1a_update(hash, source.as_bytes());
    };
    let mut offset = 0;
    let tokens: Vec<_> = stream.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token, TokenTree::Punct(p) if p.as_char() == '#') {
            continue;
        }
        let Some(TokenTree::Group(attr)) = tokens.get(index + 1) else {
            continue;
        };
        if attr.delimiter() != Delimiter::Bracket
            || source.get(attr.span().byte_range()) != Some("[cfg(test)]")
        {
            continue;
        }
        let mut rest = &tokens[index + 2..];
        if matches!(rest.first(), Some(TokenTree::Ident(id)) if id == "pub") {
            rest = &rest[1..];
            if matches!(rest.first(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
            {
                rest = &rest[1..];
            }
        }
        if !matches!(rest.first(), Some(TokenTree::Ident(id)) if id == "mod" || id == "fn") {
            continue;
        }
        for item in &rest[1..] {
            match item {
                TokenTree::Punct(p) if p.as_char() == ';' => break,
                TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => {
                    let body = g.span().byte_range();
                    hash = fnv1a_update(hash, &source.as_bytes()[offset..body.start]);
                    offset = body.end;
                    break;
                }
                _ => {}
            }
        }
    }
    fnv1a_update(hash, &source.as_bytes()[offset..])
}

fn build_id(root: &Path, target: &str, cronet: Option<&str>) -> io::Result<u64> {
    let mut files: Vec<_> = ["Cargo.toml", "Cargo.lock", "build.rs"]
        .into_iter()
        .chain(EMBEDDED.iter().copied())
        .chain(cronet)
        .map(|name| root.join(name))
        .collect();
    collect_sources(&root.join("src"), &mut files)?;
    files.sort();
    let mut hash = fnv1a_update(FNV_OFFSET_BASIS, target.as_bytes());
    let mut buf = [0; 64 * 1024];
    for path in files {
        let rel = path.strip_prefix(root).unwrap();
        hash = fnv1a_update(hash, rel.as_os_str().as_encoded_bytes());
        hash = fnv1a_update(hash, &[0]);
        if path.extension().is_some_and(|ext| ext == "rs") {
            hash = hash_source(hash, &fs::read_to_string(path)?);
        } else {
            // Stream large native libraries instead of loading a second copy.
            let mut file = fs::File::open(path)?;
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash = fnv1a_update(hash, &buf[..n]);
            }
        }
        hash = fnv1a_update(hash, &[0xff]);
    }
    Ok(hash)
}

fn cronet_library(target: &str) -> Option<&'static str> {
    match target {
        "aarch64-apple-darwin" => Some("lib/darwin_arm64/libcronet.a"),
        "x86_64-unknown-linux-gnu" => Some("lib/linux_amd64/libcronet.so"),
        "aarch64-unknown-linux-gnu" => Some("lib/linux_arm64/libcronet.so"),
        _ => None,
    }
}

fn link_cronet(root: &Path, name: &str) {
    let path = root.join(name);
    let dir = path.parent().unwrap().display();
    let mac = name.ends_with(".a");
    let platform = if mac { "macos" } else { "linux" };
    assert!(
        path.is_file(),
        "Building with --features cronet requires prebuilt Cronet at {}. \
         Prebuilt Cronet libraries are not bundled in crates.io tarballs. \
         Install without --features cronet (`cargo install pleb`) for the default \
         http1/rustls transport, or clone https://github.com/MeSH-Inc/pleb \
         and run `./scripts/download-cronet-{platform}.sh` before building with `--features cronet`.",
        path.display()
    );
    println!("cargo:rerun-if-changed={name}");
    println!("cargo:rustc-link-search=native={dir}");
    if mac {
        println!("cargo:rustc-link-lib=static:-bundle=cronet");
        println!("cargo:rustc-link-arg=-Wl,-dead_strip_dylibs");
        for fw in [
            "CoreFoundation",
            "Foundation",
            "Security",
            "IOKit",
            "CFNetwork",
            "SystemConfiguration",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    } else {
        println!("cargo:rerun-if-env-changed=PLEB_RELEASE_RPATH");
        println!("cargo:rustc-link-lib=dylib=cronet");
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
        let release_rpath = matches!(
            std::env::var("PLEB_RELEASE_RPATH").as_deref(),
            Ok("1" | "true" | "TRUE" | "yes" | "YES")
        );
        if !release_rpath {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
        }
    }
}

// Keep cross-builds independent of Python. Regeneration and the parity test
// perform the exact comparison. This cheap check catches stale or hand-edited
// copies even when an ordinary build runs without the test suite.
fn verify_destination_tables(root: &Path) {
    let input = "data/destination-policy.txt";
    println!("cargo:rerun-if-changed={input}");
    let policy = fs::read(root.join(input)).expect("missing destination policy");
    let initial = fnv1a_update(FNV_OFFSET_BASIS, &policy);
    for path in [
        "src/net_identity/destination_rules.rs",
        "cef/destination_rules.h",
    ] {
        println!("cargo:rerun-if-changed={path}");
        let table = fs::read_to_string(root.join(path)).expect("missing destination table");
        let (stamp, body) = table.split_once('\n').unwrap_or_default();
        let hash = fnv1a_update(initial, body.as_bytes());
        assert_eq!(
            stamp,
            format!("// @generated by scripts/generate-destination-policy.py {hash:016x}"),
            "stale {path}. Run python3 scripts/generate-destination-policy.py"
        );
    }
}

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    verify_destination_tables(&root);
    let target = std::env::var("TARGET").unwrap();
    let cronet = std::env::var_os("CARGO_FEATURE_CRONET").map(|_| {
        let name = cronet_library(&target).unwrap_or_else(|| {
            panic!("Cronet linking not configured for {target}. Build without --features cronet.")
        });
        link_cronet(&root, name);
        name
    });
    for path in ["Cargo.toml", "Cargo.lock", "build.rs", "src"]
        .into_iter()
        .chain(EMBEDDED.iter().copied())
    {
        println!("cargo:rerun-if-changed={path}");
    }
    let hash = build_id(&root, &target, cronet).expect("failed to read build identity inputs");
    println!("cargo:rustc-env=PLEB_BUILD_ID={hash:016x}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_selects_linked_artifact_and_only_runtime_inputs_affect_identity() {
        let root = crate::common::TempStateDir::new();
        let root = root.path();
        let target = "aarch64-apple-darwin";
        let lib = cronet_library(target).unwrap();
        assert_eq!(lib, "lib/darwin_arm64/libcronet.a");
        assert_eq!(
            cronet_library("x86_64-unknown-linux-gnu"),
            Some("lib/linux_amd64/libcronet.so")
        );
        assert_eq!(
            cronet_library("aarch64-unknown-linux-gnu"),
            Some("lib/linux_arm64/libcronet.so")
        );
        assert!(cronet_library("x86_64-apple-darwin").is_none());
        let write = |name: &str, bytes: &[u8]| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        for path in ["Cargo.toml", "Cargo.lock", "build.rs", lib]
            .into_iter()
            .chain(EMBEDDED.iter().copied())
        {
            write(path, b"initial");
        }
        write(
            "src/lib.rs",
            b"#[cfg(test)] mod tests { fn a() {} } fn run() {}",
        );
        let id = || build_id(root, target, Some(lib)).unwrap();
        let baseline = id();
        write(
            "src/lib.rs",
            b"#[cfg(test)] mod tests { fn b() { let _ = \"}\"; } } fn run() {}",
        );
        write("src/foo_tests.rs", b"changed tests");
        write("cef/renderer_core.h", b"unlinked C");
        assert_eq!(baseline, id());
        write("src/lib.rs", b"#[cfg(test)] mod tests {} fn changed() {}");
        assert_ne!(baseline, id());
        let production = id();
        for path in EMBEDDED.iter().copied().chain([lib]) {
            write(path, b"changed");
            assert_ne!(production, id(), "{path}");
            write(path, b"initial");
        }
        assert_ne!(production, build_id(root, target, None).unwrap());
        assert_ne!(
            build_id(root, target, None).unwrap(),
            build_id(root, "x86_64-apple-darwin", None).unwrap()
        );
    }
}
