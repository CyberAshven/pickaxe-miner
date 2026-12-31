//! Keeps the crates from outside few. The rule is in `AGENTS.md`, under
//! "Dependencies".

use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The most crates from outside that `Cargo.lock` may hold. An update brings
/// one or two now and then, so there is a little room. A pull request that
/// needs more raises this number and says why.
const MOST_OUTSIDE_CRATES: usize = 750;

/// Crates that no code names. They are here for one of their features, which
/// another crate does not ask for. The last one is named by the code that
/// `#[wasm_bindgen]` writes.
const UNNAMED: [&str; 5] = [
    "getrandom", // `wasm_js`: random numbers in a browser
    "image",     // `png`: saves the pictures of `gui-preview`
    "wgpu_30",   // the graphics backends of the window
    "winit",     // `wayland-dlopen`: starts without a desktop
    "wasm-bindgen-futures",
];

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The dependencies that the manifest in `folder` declares.
fn declared(folder: &Path) -> Vec<Value> {
    let cargo = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--offline", "--format-version=1"])
        .arg("--manifest-path")
        .arg(folder.join("Cargo.toml"))
        .output()
        .expect("cargo starts");
    let errors = String::from_utf8_lossy(&cargo.stderr);
    assert!(cargo.status.success(), "{errors}");
    let metadata: Value = serde_json::from_slice(&cargo.stdout).expect("JSON from cargo");
    let packages = metadata["packages"].as_array().expect("a list of packages");
    assert_eq!(packages.len(), 1, "one crate in {}", folder.display());
    let dependencies = packages[0]["dependencies"].as_array();
    dependencies.expect("a list of dependencies").clone()
}

/// Adds the Rust code at `path` to `code`, without comments.
fn add_code(path: &Path, code: &mut String) {
    if path.is_dir() {
        for entry in fs::read_dir(path).expect("a folder") {
            add_code(&entry.expect("an entry of the folder").path(), code);
        }
    } else if path.extension() == Some(OsStr::new("rs")) {
        for line in read(path).lines() {
            code.push_str(line.split("//").next().unwrap_or_default());
            code.push('\n');
        }
    }
}

/// Whether `code` names the crate `name`: `NAME::` or `use NAME`.
///
/// Look here if: nothing uses `http` or `capnp` any more and this test does
/// not say so. Pickaxe has modules of the same names, and they count as well.
fn names(code: &str, name: &str) -> bool {
    let of_a_word = |letter: char| letter.is_alphanumeric() || letter == '_';
    code.match_indices(name).any(|(at, _)| {
        let (before, after) = (&code[..at], &code[at + name.len()..]);
        !before.ends_with(of_a_word)
            && !after.starts_with(of_a_word)
            && (after.trim_start().starts_with("::") || before.trim_end().ends_with("use"))
    })
}

#[test]
fn code_uses_every_declared_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut unused = Vec::new();
    for folder in [root.to_path_buf(), root.join("rust-engine")] {
        for dependency in declared(&folder) {
            let name = dependency["name"].as_str().expect("a name");
            let called = dependency["rename"].as_str().unwrap_or(name);
            // A build script and the tests have dependencies of their own.
            let places: &[&str] = match dependency["kind"].as_str() {
                Some("build") => &["build.rs"],
                Some("dev") => &["src", "tests", "benches", "examples"],
                _ => &["src"],
            };
            let mut code = String::new();
            for place in places.iter().map(|place| folder.join(place)) {
                add_code(&place, &mut code);
            }
            if !names(&code, &called.replace('-', "_")) && !UNNAMED.contains(&called) {
                unused.push(format!("{}: {called}", folder.display()));
            }
        }
    }
    assert!(
        unused.is_empty(),
        "no code uses these crates, take them out: {unused:#?}"
    );
}

#[test]
fn the_lock_file_does_not_grow_unseen() {
    let lock = read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock"));
    let outside = lock.lines().filter(|line| line.starts_with("source = "));
    let outside = outside.count();
    assert!(
        outside <= MOST_OUTSIDE_CRATES,
        "Cargo.lock holds {outside} crates from outside, the limit is {MOST_OUTSIDE_CRATES}"
    );
}
