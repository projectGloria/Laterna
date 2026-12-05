use std::{env, path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    println!("cargo:rerun-if-changed=build.rs");

    let Some(root) = env::var_os("CARGO_MANIFEST_DIR") else {
        eprintln!("CARGO_MANIFEST_DIR is not set");
        return ExitCode::FAILURE;
    };
    let manifest = PathBuf::from(root).join("app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());

    // No extra quotes around the path: Cargo passes each value as one argument and quotes it
    // itself, so paths containing spaces work as they are.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );

    if let Err(err) = slint_build::compile("ui/overlay.slint") {
        eprintln!("{err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
