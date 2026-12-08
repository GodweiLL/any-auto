use crate::{config, daemon};
use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const DEFAULT_RELEASES: &str = "https://github.com/GodweiLL/any-auto/releases";
const NAME: &str = "any-auto";

fn releases_base() -> String {
    std::env::var("ANY_AUTO_RELEASES_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES.to_owned())
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .stdin(Stdio::null())
        .status()
        .context("Could not launch upgrade command")?;
    if !status.success() {
        bail!("Upgrade command failed ({status})");
    }
    Ok(())
}
fn fetch(url: &str, output: &Path) -> Result<String> {
    let result = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--retry",
            "3",
            "--connect-timeout",
            "15",
            "--max-time",
            "180",
            "--write-out",
            "%{url_effective}",
            "--output",
        ])
        .arg(output)
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .context("Release updates require curl")?;
    if !result.status.success() {
        bail!(
            "Download failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}
fn stable_version(version: &str) -> Result<String> {
    let version = version.strip_prefix('v').unwrap_or(version);
    if !regex::Regex::new(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")?.is_match(version)
    {
        bail!("Expected a stable version such as v1.2.3");
    }
    Ok(version.to_owned())
}
fn target() -> Result<String> {
    let os = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-musl",
        other => bail!("Unsupported OS: {other}"),
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        "x86_64" => "x86_64",
        other => bail!("Unsupported architecture: {other}"),
    };
    Ok(format!("{arch}-{os}"))
}
// Match the actual installation root, including `cargo install --root`, not just PATH.
fn registry_source(executable: &Path) -> Result<Option<(PathBuf, String)>> {
    let Some(bin) = executable.parent() else {
        return Ok(None);
    };
    if bin.file_name().is_none_or(|name| name != "bin") {
        return Ok(None);
    }
    let Some(root) = bin.parent() else {
        return Ok(None);
    };
    let metadata = root.join(".crates2.json");
    let bytes = match fs::read(&metadata) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let data: Value =
        serde_json::from_slice(&bytes).context("Invalid Cargo installation records")?;
    let installs = data["installs"]
        .as_object()
        .context("Invalid Cargo installs metadata")?;
    for (package, details) in installs {
        if !package.starts_with(&format!("{NAME} "))
            || !details["bins"]
                .as_array()
                .is_some_and(|bins| bins.iter().any(|b| b == NAME))
        {
            continue;
        }
        if let Some((_, source)) = package.split_once(" (registry+") {
            let index = source
                .strip_suffix(')')
                .context("Invalid Cargo registry source")?;
            return Ok(Some((root.to_owned(), index.to_owned())));
        }
        bail!(
            "This Cargo installation is not from a registry. Only registry and standalone binary updates are supported."
        );
    }
    Ok(None)
}
fn read_config(path: &Path) -> Result<Value> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid JSON in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}
fn installed_scope() -> Result<(bool, bool)> {
    let base = config::home().join(".gemini/config");
    let hooks = read_config(&base.join("hooks.json"))?;
    let desktop = read_config(&base.join("config.json"))?;
    let hook = &hooks[NAME];
    let sidecar = &desktop["sidecars"]["any-auto/approver"];
    Ok((
        hook.is_object() && hook["enabled"] != false,
        sidecar.is_object() && sidecar["enabled"] != false,
    ))
}
fn release_update(executable: &Path, version: Option<&str>) -> Result<()> {
    let target = target()?;
    let scratch = tempfile::tempdir()?;
    let releases = releases_base();
    let version = match version {
        Some(version) => stable_version(version)?,
        None => {
            let url = fetch(
                &format!("{releases}/latest"),
                &scratch.path().join("latest"),
            )?;
            stable_version(
                url.strip_prefix(&format!("{releases}/tag/"))
                    .context("Cannot resolve latest stable release")?,
            )?
        }
    };
    let asset = format!("{NAME}-v{version}-{target}.tar.gz");
    let archive_path = scratch.path().join(&asset);
    println!("Downloading {asset}");
    fetch(
        &format!("{releases}/download/v{version}/{asset}"),
        &archive_path,
    )?;
    let sums = scratch.path().join("SHA256SUMS");
    fetch(&format!("{releases}/download/v{version}/SHA256SUMS"), &sums)?;
    let sums = fs::read_to_string(sums)?;
    let hashes: Vec<_> = sums
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.len() == 2 && fields[1] == asset).then(|| fields[0])
        })
        .collect();
    if hashes.len() != 1
        || hashes[0].len() != 64
        || !hashes[0].bytes().all(|c| c.is_ascii_hexdigit())
    {
        bail!("Missing, duplicate, or invalid checksum for {asset}");
    }
    let mut digest = Sha256::new();
    let mut input = fs::File::open(&archive_path)?;
    let mut buffer = [0; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    if format!("{:x}", digest.finalize()) != hashes[0].to_ascii_lowercase() {
        bail!("SHA-256 mismatch; installed binary unchanged");
    }
    let mut staged = tempfile::NamedTempFile::new_in(
        executable
            .parent()
            .context("Missing executable directory")?,
    )?;
    let mut archive = tar::Archive::new(GzDecoder::new(fs::File::open(archive_path)?));
    let mut count = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() != Path::new(NAME)
            || !entry.header().entry_type().is_file()
            || count != 0
        {
            bail!("Unexpected release archive entry");
        }
        std::io::copy(&mut entry, staged.as_file_mut())?;
        count += 1;
    }
    if count != 1 {
        bail!("Release archive does not contain the binary");
    }
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    staged.as_file().sync_all()?;
    // Close the writable handle before execution (required on Linux).
    let staged = staged.into_temp_path();
    let result = Command::new(&staged)
        .arg("--version")
        .stdin(Stdio::null())
        .output()?;
    if !result.status.success()
        || String::from_utf8_lossy(&result.stdout).trim() != format!("{NAME} {version}")
    {
        bail!("Downloaded binary failed version/platform validation");
    }
    staged.persist(executable).map_err(|e| e.error)?;
    println!("Installed {NAME} {version}");
    Ok(())
}
pub async fn update(version: Option<&str>) -> Result<()> {
    let version = version.map(stable_version).transpose()?;
    let executable = std::env::current_exe()?.canonicalize()?;
    let (cli, desktop) = installed_scope()?;
    let pi_dir = std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join(".pi/agent"));
    let pi = pi_dir.join("extensions/any-auto.ts").exists();
    if let Some((root, index)) = registry_source(&executable)? {
        println!("Updating Cargo registry installation");
        let mut cargo = Command::new("cargo");
        cargo
            .args(["install", NAME, "--locked", "--force", "--root"])
            .arg(root)
            .arg("--index")
            .arg(index);
        if let Some(version) = &version {
            cargo.arg("--version").arg(format!("={version}"));
        }
        run(&mut cargo)?;
    } else {
        release_update(&executable, version.as_deref())?;
    }
    if pi {
        run(Command::new(&executable).args(["install", "--pi"]))?;
    }
    if cli || desktop {
        let mut install = Command::new(&executable);
        install.arg("install");
        if cli && desktop {
            install.args(["--agents", "agy-cli,agy-desktop"]);
        }
        if !desktop {
            install.arg("--cli-only");
        }
        if !cli {
            install.arg("--desktop-only");
        }
        run(&mut install).context(
            "Binary upgraded, but plugin configuration refresh failed; run install to retry",
        )?;
    } else if !pi {
        println!("No enabled plugin found. Run `any-auto install` to enable it.");
    }
    if let Ok(status) = daemon::status(None, None).await
        && status["status"] == "running"
    {
        run(Command::new(&executable).args(["daemon", "stop"]))
            .context("Upgrade completed, but the old daemon could not be stopped")?;
        println!("The shared daemon will start on the next review request.");
    }
    if desktop {
        println!("Restart Antigravity Desktop to load the updated sidecar.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::stable_version;

    #[test]
    fn registry_source_ignores_unrelated_packages() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("bin/any-auto");
        let metadata = root.path().join(".crates2.json");
        std::fs::write(&metadata,
            r#"{"installs":{"other 1.0.0 (registry+https://example.com/index)":{"bins":["other"]}}}"#
        ).unwrap();
        assert!(super::registry_source(&binary).unwrap().is_none());
        std::fs::write(&metadata,
            r#"{"installs":{"any-auto 0.5.2 (registry+https://example.com/index)":{"bins":["any-auto"]}}}"#
        ).unwrap();
        assert_eq!(
            super::registry_source(&binary).unwrap(),
            Some((root.path().to_owned(), "https://example.com/index".into()))
        );
    }

    #[test]
    fn versions_accept_stable_releases_and_reject_invalid_paths() {
        for input in ["0.5.2", "v0.5.2"] {
            assert_eq!(stable_version(input).unwrap(), "0.5.2");
        }
        for input in [
            "../bad",
            "v../bad",
            "",
            "1.2",
            "01.2.3",
            "1.2.3-beta",
            "1.2.3/extra",
        ] {
            assert!(stable_version(input).is_err(), "{input}");
        }
    }
}
