use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

fn main() -> ExitCode {
    println!("cargo:rerun-if-changed=build.rs");

    let Some(root) = env::var_os("CARGO_MANIFEST_DIR") else {
        eprintln!("CARGO_MANIFEST_DIR is not set");
        return ExitCode::FAILURE;
    };
    let root = PathBuf::from(root);
    let manifest = root.join("app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());

    // No extra quotes around the path: Cargo passes each value as one argument and quotes it
    // itself, so paths containing spaces work as they are.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );

    let icon = root.join("Laterna.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if icon.is_file()
        && let Err(err) = embed_icon(&icon)
    {
        eprintln!("warning: could not embed Laterna.ico: {err}");
    }

    if let Err(err) = slint_build::compile("ui/overlay.slint") {
        eprintln!("{err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn embed_icon(icon: &Path) -> Result<(), String> {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
    let rc_path = out_dir.join("laterna_icon.rc");
    let res_path = out_dir.join("laterna_icon.res");
    let escaped = icon.to_string_lossy().replace('\\', "\\\\");
    let major = env::var("CARGO_PKG_VERSION_MAJOR").unwrap_or_else(|_| "0".into());
    let minor = env::var("CARGO_PKG_VERSION_MINOR").unwrap_or_else(|_| "0".into());
    let patch = env::var("CARGO_PKG_VERSION_PATCH").unwrap_or_else(|_| "0".into());
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let rc_content = format!(
        r#"1 ICON "{escaped}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "FileDescription", "Laterna"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "laterna.exe"
      VALUE "OriginalFilename", "laterna.exe"
      VALUE "ProductName", "Laterna"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );
    fs::write(&rc_path, rc_content)
        .map_err(|err| format!("writing {}: {err}", rc_path.display()))?;

    let rc = find_rc().ok_or("rc.exe not found in PATH or Windows Kits")?;
    let status = Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .map_err(|err| format!("running {}: {err}", rc.display()))?;
    if !status.success() {
        return Err(format!("rc.exe exited with {status}"));
    }
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
    Ok(())
}

fn find_rc() -> Option<PathBuf> {
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    versions.sort();
    versions
        .into_iter()
        .rev()
        .map(|ver| ver.join("x64").join("rc.exe"))
        .find(|candidate| candidate.is_file())
}
