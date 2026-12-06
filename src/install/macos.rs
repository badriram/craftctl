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
fn verify_signature(path: &Path, team: &str, bundle: bool) -> Result<()> {
    let mut check = Command::new("codesign");
    check.args(["--verify", "--deep"]);
    if !bundle {
        // --strict rejects the Finder metadata a mounted DMG exposes, so bundles skip it;
        // spctl below is the authoritative check for them.
        check.arg("--strict");
    }
    run(check.arg(path))?;
    let out = Command::new("codesign").arg("-dv").arg(path).output()?;
    let info = String::from_utf8_lossy(&out.stderr);
    let got = info.lines().find_map(|l| l.strip_prefix("TeamIdentifier=")).map(str::trim);
    if got != Some(team) {
        bail!("{} is signed by team {}, expected {team}", path.display(), got.unwrap_or("none"));
    }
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
    let asset = format!("{}-cli-{}-macos-universal.zip", app.id, rel.version);
    if rel.asset(&asset).is_none() {
        return Ok("cli: no macOS CLI in release".into());
    }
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
