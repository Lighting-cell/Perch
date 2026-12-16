use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("dist") => {
            let mut version = None;
            let mut skip_build = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--version" => version = args.next(),
                    "--skip-build" => skip_build = true,
                    other => bail!("unknown argument: {other}"),
                }
            }
            let version = version.context("missing --version")?;
            dist(version.trim_start_matches('v'), skip_build)
        }
        _ => {
            eprintln!("usage: cargo xtask dist --version <x.y.z> [--skip-build]");
            bail!("missing command")
        }
    }
}

fn dist(version: &str, skip_build: bool) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask manifest has no parent")?
        .to_path_buf();
    env::set_current_dir(&root)?;

    if !skip_build {
        run(Command::new("cargo").args(["build", "--release", "--locked", "-p", "perch"]))?;
    }

    let exe = root.join("target").join("release").join("perch.exe");
    if !exe.is_file() {
        bail!("release binary not found: {}", exe.display());
    }
    let backend = root.join("target/release/conpty");
    fs::create_dir_all(backend.join("x64"))?;
    for file in ["conpty.dll", "x64/OpenConsole.exe", "LICENSE"] {
        fs::copy(root.join("vendor/conpty").join(file), backend.join(file))
            .with_context(|| format!("stage ConPTY redistributable file {file}"))?;
    }
    let iscc = find_iscc()?;
    let installer_script = root.join("installer").join("perch.iss");
    let output = Command::new(&iscc)
        .arg(format!("/DMyAppVersion={version}"))
        .arg(&installer_script)
        .current_dir(&root)
        .output()
        .with_context(|| format!("failed to run {}", iscc.display()))?;
    if !output.status.success() {
        bail!(
            "ISCC failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let setup = root
        .join("target")
        .join("dist")
        .join(format!("Perch-Setup-{version}-x64.exe"));
    if !setup.is_file() {
        bail!("installer not found: {}", setup.display());
    }

    let sha256 = sha256_file(&setup)?;
    let checksum = setup.with_extension("exe.sha256");
    fs::write(
        &checksum,
        format!(
            "{sha256}  {}\n",
            setup
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Perch-Setup.exe")
        ),
    )?;

    println!(
        "exe:     {} ({} bytes)",
        exe.display(),
        fs::metadata(&exe)?.len()
    );
    println!(
        "setup:   {} ({} bytes)",
        setup.display(),
        fs::metadata(&setup)?.len()
    );
    println!("sha256:  {sha256}");

    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let status = command.status().context("failed to spawn command")?;
    if !status.success() {
        bail!("command failed: {command:?}");
    }
    Ok(())
}

fn find_iscc() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("INNO_SETUP_ISCC") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Programs")
                .join("Inno Setup 6")
                .join("ISCC.exe"),
        );
    }
    if let Some(program_files) = env::var_os("ProgramFiles(x86)") {
        candidates.push(
            PathBuf::from(program_files)
                .join("Inno Setup 6")
                .join("ISCC.exe"),
        );
    }
    if let Some(program_files) = env::var_os("ProgramFiles") {
        candidates.push(
            PathBuf::from(program_files)
                .join("Inno Setup 6")
                .join("ISCC.exe"),
        );
    }
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("ISCC.exe not found; install Inno Setup 6 or set INNO_SETUP_ISCC")
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}
