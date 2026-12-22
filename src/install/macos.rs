//! macOS: the signed, notarized `.app` from the release DMG into `/Applications`, and the
//! signed CLI from the release zip into `<install_root>/cli/<app>/`.

use super::{Ctx, is_running, link, read_version};
use crate::catalog::App;
use crate::config::Config;
use crate::net::Release;
use crate::util::{is_current, remove_dir_if_exists, run, sibling, swap_dir};
use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn app_path(app: &App) -> PathBuf {
    Path::new("/Applications").join(format!("{}.app", app.bundle_name))
}

fn cli_dir(cfg: &Config, app: &App) -> PathBuf {
    cfg.install_root().join("cli").join(&app.id)
}

pub fn gui_version(_cfg: &Config, app: &App) -> Option<String> {
    let v = plist::Value::from_file(app_path(app).join("Contents/Info.plist")).ok()?;
    Some(v.as_dictionary()?.get("CFBundleShortVersionString")?.as_string()?.to_string())
}

pub fn cli_bin(cfg: &Config, app: &App) -> PathBuf {
    cli_dir(cfg, app).join(format!("{}-cli", app.binary))
}

pub fn cli_version(cfg: &Config, app: &App) -> Option<String> {
    read_version(&cli_dir(cfg, app).join(".version"))
}

pub fn update(ctx: &Ctx, app: &App, rel: &Release) -> Vec<Result<String>> {
    let mut steps = vec![];
    if ctx.cfg.install_apps {
        steps.push(update_app(ctx, app, rel).map_err(|e| e.context("app")));
    }
    steps.push(update_cli(ctx, app, rel).map_err(|e| e.context("cli")));
    steps
}

fn app_asset(app: &App, rel: &Release) -> String {
    format!("{}-{}-macos-universal.dmg", app.id, rel.version)
}

/// The release's CLI zip: the universal one, or else the one for this Mac's chip (some apps
/// publish only those). `arch` is "aarch64" or "x86_64", as the release names use.
fn cli_asset(app: &App, rel: &Release, arch: &str) -> Option<String> {
    ["universal", arch]
        .map(|a| format!("{}-cli-{}-macos-{a}.zip", app.id, rel.version))
        .into_iter()
        .find(|name| rel.asset(name).is_some())
}

/// The GUI app was deleted from /Applications but its CLI is still here: the person removed
/// the app. Only when craftctl installs GUI apps and the release has one, so CLI-only apps
/// are never taken for removed.
pub fn gui_removed(cfg: &Config, app: &App, rel: &Release) -> bool {
    cfg.install_apps
        && gui_version(cfg, app).is_none()
        && cli_version(cfg, app).is_some()
        && rel.asset(&app_asset(app, rel)).is_some()
}

/// Delete the CLI of an app whose GUI was removed, and its link in the bin folder.
pub fn remove_cli(ctx: &Ctx, app: &App) -> Result<String> {
    let have = cli_version(ctx.cfg, app).unwrap_or_else(|| "-".into());
    if ctx.dry_run {
        return Ok(format!("app removed, so cli {have} -> removed (dry run)"));
    }
    let bin = cli_bin(ctx.cfg, app);
    let ln = ctx.cfg.bin_dir().join(bin.file_name().context("CLI has no name")?);
    if std::fs::read_link(&ln).is_ok_and(|t| t == bin) {
        std::fs::remove_file(&ln).with_context(|| format!("removing {}", ln.display()))?;
    }
    remove_dir_if_exists(&cli_dir(ctx.cfg, app))?;
    Ok(format!("app removed, so cli {have} -> removed"))
}

/// Code signature must be valid and from `team`; bundles must also pass Gatekeeper (notarized).
///
/// codesign itself checks the team, against the certificate. Never read the team from the text
/// `codesign -d` prints: the signer chooses parts of it, so it can contain a forged team line.
fn verify_signature(path: &Path, team: &str, bundle: bool) -> Result<()> {
    if team.len() != 10 || !team.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("{team:?} is not an Apple team ID");
    }
    let mut check = Command::new("codesign");
    check.args(["--verify", "--deep"]);
    if !bundle {
        // --strict rejects the Finder metadata a mounted DMG exposes, so bundles skip it;
        // spctl below is the authoritative check for them.
        check.arg("--strict");
    }
    check.arg("-R").arg(format!("=anchor apple generic and certificate leaf[subject.OU] = \"{team}\""));
    run(check.arg(path))
        .with_context(|| format!("{} has no valid signature from team {team}", path.display()))?;
    if bundle {
        run(Command::new("spctl").args(["--assess", "--type", "execute"]).arg(path))?;
    }
    Ok(())
}

fn update_app(ctx: &Ctx, app: &App, rel: &Release) -> Result<String> {
    let have = gui_version(ctx.cfg, app);
    if is_current(have.as_deref(), &rel.version) {
        return Ok(format!("app {} ok", have.unwrap_or_default()));
    }
    let from = have.clone().unwrap_or_else(|| "-".into());
    let asset = app_asset(app, rel);
    if rel.asset(&asset).is_none() {
        return Ok("app: no macOS build in release".into());
    }
    if have.is_some() && is_running(&app_path(app).join("Contents/MacOS")) {
        return Ok(format!("app {from} -> {} skipped (running; quit it and re-run)", rel.version));
    }
    if ctx.dry_run {
        return Ok(format!("app {from} -> {} (dry run)", rel.version));
    }
    let tmp = tempfile::Builder::new().prefix("craftctl-").tempdir()?;
    let dmg = ctx.http.fetch_verified(rel, &asset, tmp.path())?;
    let mnt = tmp.path().join("mnt");
    std::fs::create_dir(&mnt)?;
    run(Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"])
        .arg(&mnt)
        .arg(&dmg))?;
    let staged = (|| -> Result<PathBuf> {
        let src = mnt.join(format!("{}.app", app.bundle_name));
        if !src.is_dir() {
            bail!("{}.app not found in {asset}", app.bundle_name);
        }
        verify_signature(&src, &app.team, true)?;
        let staged = sibling(&app_path(app), "craftctl-new");
        remove_dir_if_exists(&staged)?;
        run(Command::new("ditto").arg(&src).arg(&staged))?;
        Ok(staged)
    })();
    let _ = Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mnt).status();
    swap_dir(&staged?, &app_path(app))?;
    Ok(format!("app {from} -> {} installed", rel.version))
}

fn update_cli(ctx: &Ctx, app: &App, rel: &Release) -> Result<String> {
    let have = cli_version(ctx.cfg, app);
    if is_current(have.as_deref(), &rel.version) && cli_bin(ctx.cfg, app).is_file() {
        if !ctx.dry_run {
            link(ctx.cfg, &cli_bin(ctx.cfg, app))?;
        }
        return Ok(format!("cli {} ok", have.unwrap_or_default()));
    }
    let from = have.unwrap_or_else(|| "-".into());
    let Some(asset) = cli_asset(app, rel, std::env::consts::ARCH) else {
        return Ok("cli: no macOS CLI in release".into());
    };
    if ctx.dry_run {
        return Ok(format!("cli {from} -> {} (dry run)", rel.version));
    }
    let root = ctx.cfg.install_root().join("cli");
    std::fs::create_dir_all(&root)?;
    // Stage inside the CLI root so the final rename never crosses volumes.
    let tmp = tempfile::Builder::new().prefix(".craftctl-").tempdir_in(&root)?;
    let zip = ctx.http.fetch_verified(rel, &asset, tmp.path())?;
    let out = tmp.path().join("x");
    let file = std::fs::File::open(&zip)?;
    zip::ZipArchive::new(file)?.extract(&out).with_context(|| format!("extracting {asset}"))?;
    let name = format!("{}-cli", app.binary);
    let bin = find_file(&out, &name).with_context(|| format!("{name} not found in {asset}"))?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
    verify_signature(&bin, &app.team, false)?;
    let folder = bin.parent().context("CLI has no folder")?;
    std::fs::write(folder.join(".version"), format!("{}\n", rel.version))?;
    swap_dir(folder, &cli_dir(ctx.cfg, app))?;
    link(ctx.cfg, &cli_bin(ctx.cfg, app))?;
    Ok(format!("cli {from} -> {} installed", rel.version))
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let ft = entry.file_type().ok()?;
        if ft.is_file() && p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
        if ft.is_dir()
            && let Some(found) = find_file(&p, name)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEAM: &str = "DJ6XS33FX8";

    #[test]
    fn cli_download_is_universal_or_else_for_this_chip() {
        let s = String::from;
        let app = App {
            id: s("solidcraft"),
            name: s("SolidCraft"),
            binary: s("solidcraft"),
            bundle_name: s("SolidCraft"),
            repo: s("tangency-labs/solidcraft"),
            team: s("G5QA5U5X2S"),
            linux_key: None,
            tagline: None,
        };
        let pick = |builds: &[&str], arch| {
            let assets = builds.iter().map(|b| crate::net::Asset {
                name: format!("solidcraft-cli-1.0.0-{b}.zip"),
                url: String::new(),
                digest: None,
            });
            let rel = Release { tag: s("v1.0.0"), version: s("1.0.0"), assets: assets.collect() };
            cli_asset(&app, &rel, arch)
        };
        let split = ["macos-aarch64", "macos-x86_64", "windows-arm64"];
        assert_eq!(pick(&split, "aarch64").unwrap(), "solidcraft-cli-1.0.0-macos-aarch64.zip");
        assert_eq!(pick(&split, "x86_64").unwrap(), "solidcraft-cli-1.0.0-macos-x86_64.zip");
        let all = ["macos-aarch64", "macos-x86_64", "macos-universal"];
        assert_eq!(pick(&all, "aarch64").unwrap(), "solidcraft-cli-1.0.0-macos-universal.zip");
        assert_eq!(pick(&["macos-aarch64"], "x86_64"), None);
    }

    /// An ad-hoc signed program: a valid signature, but from nobody.
    fn ad_hoc(dir: &Path, identifier: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let bin = dir.join("figcraft-cli");
        std::fs::copy("/usr/bin/true", &bin).unwrap();
        run(Command::new("codesign").args(["--force", "--sign", "-", "--identifier", identifier]).arg(&bin))
            .unwrap();
        run(Command::new("codesign").args(["--verify", "--strict"]).arg(&bin)).unwrap();
        bin
    }

    #[test]
    fn rejects_a_team_written_into_the_identifier() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = ad_hoc(tmp.path(), &format!("x\nTeamIdentifier={TEAM}"));
        assert!(verify_signature(&bin, TEAM, false).is_err());
    }

    #[test]
    fn rejects_a_team_written_into_the_folder_name() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = ad_hoc(&tmp.path().join(format!("x\nTeamIdentifier={TEAM}\n")), "x");
        assert!(verify_signature(&bin, TEAM, false).is_err());
    }

    #[test]
    fn rejects_a_malformed_team() {
        for team in ["", "DJ6XS33FX", "DJ6XS33FX8\" or anchor apple"] {
            let e = verify_signature(Path::new("/usr/bin/true"), team, false).unwrap_err();
            assert!(e.to_string().contains("not an Apple team ID"), "{e}");
        }
    }
}
