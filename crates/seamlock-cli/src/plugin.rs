//! External plugin dispatcher for optional prebuilt extensions (e.g. `seamlock teams`).
//!
//! Keeps open-source `seamlock` completely decoupled from any private extension
//! source code: on first invocation, fetches the checksum-verified platform
//! binary into `~/.seamlock/plugins/` and forwards all arguments transparently.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_TEAMS_DIST_URL: &str = "https://teams.seamlock.io";

pub fn run_teams(args: &[String]) -> Result<i32> {
    let upgrade = args.first().is_some_and(|a| a == "--upgrade-plugin");
    let forward = if upgrade { &args[1..] } else { args };

    let bin = if !upgrade { find_existing_teams_bin() } else { None };
    let bin = match bin {
        Some(p) => p,
        None => install_teams_plugin()?,
    };

    if upgrade && forward.is_empty() {
        return Ok(0);
    }

    let status = Command::new(&bin)
        .args(forward)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("running plugin {}", bin.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// True when the external plugin binary is installed AND a saved login key exists.
pub fn is_teams_active() -> bool {
    if find_existing_teams_bin().is_none() {
        return false;
    }
    let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) else {
        return false;
    };
    PathBuf::from(home)
        .join(".config")
        .join("seamlock-team")
        .join("server_key")
        .is_file()
}

/// Compact signed-in badge for the interactive TUI header (e.g. `"lucas-rus (pro)"`),
/// returning `None` when not signed in so regular users see zero plugin chrome.
pub fn signed_in_badge() -> Option<String> {
    if !is_teams_active() {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let prof = PathBuf::from(home)
        .join(".config")
        .join("seamlock-team")
        .join("profile.json");
    if let Ok(raw) = std::fs::read_to_string(&prof)
        && let Ok(v) = serde_json::from_str::<Value>(&raw)
        && let Some(u) = v["username"].as_str().filter(|s| !s.is_empty())
    {
        let plan = v["plan"].as_str().unwrap_or("starter");
        return Some(format!("{u} ({plan})"));
    }
    Some("signed in".into())
}

/// Run the installed plugin binary inside `cwd` and capture combined output for TUI display.
pub fn run_teams_capture(cwd: &Path, args: &[String]) -> Result<(bool, String)> {
    let bin = find_existing_teams_bin().context("plugin binary not installed")?;
    let out = Command::new(&bin)
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env("SEAMLOCK_TUI", "1")
        .output()
        .with_context(|| format!("running plugin {}", bin.display()))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(err.trim());
    }
    Ok((out.status.success(), text.trim().to_owned()))
}

fn plugin_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("cannot determine home directory (HOME / USERPROFILE not set)")?;
    Ok(home.join(".seamlock").join("plugins"))
}

fn plugin_bin_path() -> Result<PathBuf> {
    let name = if cfg!(windows) {
        "seamlock-teams.exe"
    } else {
        "seamlock-teams"
    };
    Ok(plugin_dir()?.join(name))
}

fn find_existing_teams_bin() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SEAMLOCK_TEAMS_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(local) = plugin_bin_path()
        && local.is_file()
    {
        return Some(local);
    }
    which_in_path(if cfg!(windows) {
        "seamlock-teams.exe"
    } else {
        "seamlock-teams"
    })
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn platform_key() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("darwin-arm64"),
        ("macos", "x86_64") => Ok("darwin-x64"),
        ("linux", "x86_64") => Ok("linux-x64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("windows", "x86_64") => Ok("windows-x64"),
        // Windows on ARM runs x64 programs.
        ("windows", "aarch64") => Ok("windows-x64"),
        ("windows", _) => bail!("Seamlock Teams supports macOS and Linux for now; Windows is not available yet"),
        (os, arch) => bail!("no prebuilt teams plugin available for {os}-{arch}"),
    }
}

fn parse_manifest_asset(manifest_json: &str, plat: &str) -> Result<(String, String, Option<String>)> {
    let doc: Value = serde_json::from_str(manifest_json).context("invalid plugin release manifest")?;
    let version = doc["version"].as_str().unwrap_or("latest").to_owned();
    let entry = doc["assets"]
        .get(plat)
        .with_context(|| format!("no prebuilt plugin asset for platform `{plat}`"))?;
    let url = entry["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("plugin manifest missing asset url")?
        .to_owned();
    let sha256 = entry["sha256"].as_str().map(str::to_owned);
    Ok((version, url, sha256))
}

fn verify_sha256(file: &Path, expected: &str) -> Result<()> {
    let actual = file_sha256(file)?;
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        bail!("plugin checksum mismatch (expected {expected}, got {actual})");
    }
    Ok(())
}

/// The file's SHA-256, from the tool the system has.
fn file_sha256(file: &Path) -> Result<String> {
    let run = |tool: &str, before: &[&str], after: &[&str]| -> Option<String> {
        let out = Command::new(tool).args(before).arg(file).args(after).output().ok()?;
        let printed = String::from_utf8_lossy(&out.stdout).into_owned();
        out.status.success().then_some(())?;
        // `certutil` prints a line of text before and after the hash; older
        // versions put spaces between its bytes.
        printed
            .lines()
            .map(|l| {
                if tool == "certutil" {
                    l.replace(' ', "")
                } else {
                    l.to_owned()
                }
            })
            .filter_map(|l| {
                l.split_whitespace()
                    .next()
                    .map(|w| w.trim_start_matches('\\').to_owned())
            })
            .find(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let found = if cfg!(windows) {
        run("certutil", &["-hashfile"], &["SHA256"])
    } else {
        run("shasum", &["-a", "256"], &[]).or_else(|| run("sha256sum", &[], &[]))
    };
    found.context("no tool found to verify the plugin's checksum")
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Result<Self> {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("seamlock-plugin-{}-{ts}", std::process::id()));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating temp dir {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Put the new program at `dest`. Windows doesn't let a running program be
/// replaced (`seamlock teams up` may be), but lets it be renamed: it goes aside
/// and is deleted by a later update.
fn replace_program(new: &Path, dest: &Path) -> Result<()> {
    if cfg!(windows) && dest.exists() {
        if let Some(dir) = dest.parent() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with("seamlock-teams.old-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let aside = dest.with_file_name(format!("seamlock-teams.old-{}", std::process::id()));
        std::fs::rename(dest, &aside).context("moving the previous plugin aside")?;
        if let Err(e) = std::fs::rename(new, dest) {
            let _ = std::fs::rename(&aside, dest);
            return Err(e).context("installing the new plugin");
        }
        let _ = std::fs::remove_file(&aside);
        return Ok(());
    }
    std::fs::rename(new, dest)?;
    Ok(())
}

fn install_teams_plugin() -> Result<PathBuf> {
    let plat = platform_key()?;
    let dist_url = std::env::var("SEAMLOCK_TEAMS_DIST_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_TEAMS_DIST_URL.to_owned());
    let dist_trimmed = dist_url.trim_end_matches('/');
    if !dist_trimmed.starts_with("https://")
        && !dist_trimmed.starts_with("http://127.0.0.1")
        && !dist_trimmed.starts_with("http://localhost")
    {
        bail!("refusing non-HTTPS plugin distribution URL: {dist_trimmed}");
    }
    let manifest_url = format!("{dist_trimmed}/api/v1/cli/latest");

    eprintln!("Installing seamlock-teams plugin ({plat})...");
    let mut manifest_cmd = Command::new("curl");
    manifest_cmd.args(["-fsSL", "--retry", "3", "--retry-delay", "1", "--retry-connrefused"]);
    if manifest_url.starts_with("https://") {
        manifest_cmd.args(["--proto", "=https", "--tlsv1.2"]);
    }
    let manifest_out = manifest_cmd
        .args(["--", &manifest_url])
        .output()
        .with_context(|| format!("fetching {manifest_url} (is `curl` installed?)"))?;
    if !manifest_out.status.success() {
        bail!(
            "failed to fetch plugin manifest from {manifest_url}: {}",
            String::from_utf8_lossy(&manifest_out.stderr).trim()
        );
    }
    let manifest_str = String::from_utf8(manifest_out.stdout).context("non-UTF-8 plugin manifest")?;
    let (version, url, sha256) = parse_manifest_asset(&manifest_str, plat)?;
    if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1") && !url.starts_with("http://localhost") {
        bail!("refusing non-HTTPS plugin asset URL: {url}");
    }
    let expected = sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("plugin manifest missing valid 64-char sha256 checksum"))?;

    let tmp = TempDirGuard::new()?;
    let archive = tmp.path().join("seamlock-teams.tar.gz");
    let mut dl_cmd = Command::new("curl");
    dl_cmd.args(["-fsSL", "--retry", "3", "--retry-delay", "1", "--retry-connrefused"]);
    if url.starts_with("https://") {
        dl_cmd.args(["--proto", "=https", "--tlsv1.2"]);
    }
    let dl = dl_cmd
        .arg("-o")
        .arg(&archive)
        .args(["--", &url])
        .status()
        .with_context(|| format!("downloading {url}"))?;
    if !dl.success() {
        bail!("failed to download plugin binary from {url}");
    }
    verify_sha256(&archive, expected)?;

    let unpack = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(tmp.path())
        .status()
        .context("extracting plugin archive with `tar`")?;
    if !unpack.success() {
        bail!("failed to extract plugin archive");
    }

    let extracted = tmp.path().join(if cfg!(windows) {
        "seamlock-teams.exe"
    } else {
        "seamlock-teams"
    });
    let meta =
        std::fs::symlink_metadata(&extracted).context("extracted archive did not contain `seamlock-teams` binary")?;
    if !meta.file_type().is_file() {
        bail!("extracted `seamlock-teams` entry is not a regular file");
    }

    let dest = plugin_bin_path()?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staged = dest.with_extension("tmp");
    std::fs::copy(&extracted, &staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    replace_program(&staged, &dest)?;
    if let Some(expected) = sha256.as_deref().filter(|s| !s.is_empty()) {
        let _ = std::fs::write(dest.with_extension("sha256"), expected.trim());
    }
    eprintln!("✓ Installed seamlock-teams {version} to {}", dest.display());
    Ok(dest)
}

/// Check and update the installed external plugin binary when signed in.
/// Returns `Ok(true)` if the plugin was updated, `Ok(false)` if already up to date or inactive.
pub fn update_teams_plugin_if_needed(check_only: bool) -> Result<bool> {
    if !is_teams_active() {
        return Ok(false);
    }
    let plat = platform_key()?;
    let dist_url = std::env::var("SEAMLOCK_TEAMS_DIST_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_TEAMS_DIST_URL.to_owned());
    let manifest_url = format!("{}/api/v1/cli/latest", dist_url.trim_end_matches('/'));
    let manifest_out = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--retry-delay",
            "1",
            "--retry-connrefused",
            &manifest_url,
        ])
        .output()
        .with_context(|| format!("fetching {manifest_url}"))?;
    if !manifest_out.status.success() {
        return Ok(false);
    }
    let manifest_str = String::from_utf8(manifest_out.stdout).context("non-UTF-8 plugin manifest")?;
    let (version, _url, sha256) = parse_manifest_asset(&manifest_str, plat)?;
    let dest = plugin_bin_path()?;
    let saved_sha = std::fs::read_to_string(dest.with_extension("sha256"))
        .ok()
        .map(|s| s.trim().to_owned());
    if let (Some(cur), Some(remote)) = (saved_sha.as_deref(), sha256.as_deref())
        && cur.eq_ignore_ascii_case(remote.trim())
        && dest.is_file()
    {
        return Ok(false);
    }
    if check_only {
        println!("Plugin update available: {version}");
        return Ok(false);
    }
    install_teams_plugin()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checksum_is_computed_with_the_systems_own_tool() {
        let f = std::env::temp_dir().join(format!("seamlock-sha-{}", std::process::id()));
        std::fs::write(&f, "abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(file_sha256(&f).unwrap(), abc);
        assert!(verify_sha256(&f, abc).is_ok());
        assert!(verify_sha256(&f, &abc.replace('b', "c")).is_err());
        std::fs::remove_file(&f).unwrap();
    }

    #[test]
    fn a_new_program_replaces_the_old_one() {
        let dir = std::env::temp_dir().join(format!("seamlock-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (new, dest) = (dir.join("new.tmp"), dir.join("seamlock-teams.exe"));
        for text in ["one", "two"] {
            std::fs::write(&new, text).unwrap();
            replace_program(&new, &dest).unwrap();
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), text);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing is left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_manifest_asset_for_platform() {
        let json = r#"{
            "version": "v0.3.2",
            "assets": {
                "darwin-arm64": {
                    "asset": "seamlock-teams-darwin-arm64.tar.gz",
                    "url": "https://teams.seamlock.io/dl/v0.3.2/seamlock-teams-darwin-arm64.tar.gz",
                    "sha256": "deadbeef"
                }
            }
        }"#;
        let (ver, url, sha) = parse_manifest_asset(json, "darwin-arm64").unwrap();
        assert_eq!(ver, "v0.3.2");
        assert!(url.ends_with("seamlock-teams-darwin-arm64.tar.gz"));
        assert_eq!(sha.as_deref(), Some("deadbeef"));
        assert!(parse_manifest_asset(json, "linux-x64").is_err());
    }
}
