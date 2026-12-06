//! craftctl: install, update and register MCP servers for the ArtCraft Crafting Apps.
//! Unofficial; not affiliated with ArtCraft.

mod catalog;
mod clients;
mod config;
mod install;
mod net;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod pgp;
mod probe;
mod util;

use anyhow::{Result, bail};
use catalog::App;
use clap::{Parser, Subcommand};
use config::Config;
use install::Ctx;
use net::{Http, Release};
use probe::Confinement;
use std::process::ExitCode;
use util::first_line;

#[derive(Parser)]
#[command(
    name = "craftctl",
    version,
    about = "Install, update and register MCP servers for the ArtCraft Crafting Apps (unofficial)"
)]
struct Cli {
    /// Show what would change without downloading or writing anything
    #[arg(long, short = 'n', global = true)]
    dry_run: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Installed versions vs. the latest releases
    Status {
        apps: Vec<String>,
        /// Print JSON (for scripts and AI agents): every app's description, state and versions
        #[arg(long)]
        json: bool,
    },
    /// Update installed apps; name apps (or pass --all) to install new ones
    Update {
        apps: Vec<String>,
        /// Also install every app not yet installed (except excluded ones)
        #[arg(long, conflicts_with = "apps")]
        all: bool,
    },
    /// Register MCP servers with the configured clients
    Mcp {
        apps: Vec<String>,
        /// Unregister these apps' servers instead
        #[arg(long, requires = "apps")]
        remove: bool,
    },
    /// update, then mcp: what topgrade runs
    Sync {
        apps: Vec<String>,
        /// Also install every app not yet installed (except excluded ones)
        #[arg(long, conflicts_with = "apps")]
        all: bool,
    },
    /// Print the config file path and the apps the catalog offers
    Config,
}

/// Which apps a command acts on when no app is named.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    /// Every app the catalog offers (status, `--all`).
    Every,
    /// Only apps with a GUI or CLI already installed, so a plain `sync` never adds new apps.
    Installed,
}

fn installed(cfg: &Config, app: &App) -> bool {
    install::cli_version(cfg, app).is_some() || install::gui_version(cfg, app).is_some()
}

/// The not-excluded apps, narrowed to installed ones unless `Every` is asked for.
fn defaults(apps: &[App], exclude: &[String], scope: Scope, installed: impl Fn(&App) -> bool) -> Vec<App> {
    apps.iter()
        .filter(|a| !exclude.contains(&a.id))
        .filter(|a| scope == Scope::Every || installed(a))
        .cloned()
        .collect()
}

fn select(cat: &catalog::Catalog, cfg: &Config, names: &[String], scope: Scope) -> Result<Vec<App>> {
    if names.is_empty() {
        let apps = defaults(&cat.apps, &cfg.exclude, scope, |a| installed(cfg, a));
        if apps.is_empty() && scope == Scope::Installed {
            println!(
                "no ArtCraft apps installed yet: name the ones you want (craftctl sync figcraft) \
                 or install them all with --all; `craftctl status` lists them"
            );
        }
        return Ok(apps);
    }
    let mut out = vec![];
    for n in names {
        match cat.apps.iter().find(|a| &a.id == n) {
            Some(a) => out.push(a.clone()),
            None => match cat.rejected.iter().find(|(id, _)| id == n) {
                Some((_, why)) => bail!("{n} is in the catalog but refused: {why}"),
                None if cat.unreleased.contains(n) => bail!("{n} has no stable release yet"),
                None => bail!("unknown app {n} (see `craftctl config`)"),
            },
        }
    }
    Ok(out)
}

/// Look up every app's latest release in parallel.
fn releases(http: &Http, apps: &[App]) -> Vec<Result<Release>> {
    std::thread::scope(|s| {
        let handles: Vec<_> = apps.iter().map(|a| s.spawn(|| http.latest_release(&a.repo))).collect();
        handles.into_iter().map(|h| h.join().expect("lookup thread panicked")).collect()
    })
}

/// Where one app stands, for `status`.
struct Row<'a> {
    app: &'a App,
    gui: Option<String>,
    cli: Option<String>,
    latest: Option<String>,
    error: Option<String>,
    state: &'static str,
    update: bool,
}

fn rows<'a>(ctx: &Ctx, apps: &'a [App]) -> Vec<Row<'a>> {
    apps.iter()
        .zip(releases(ctx.http, apps))
        .map(|(app, rel)| {
            let gui = install::gui_version(ctx.cfg, app);
            let cli = install::cli_version(ctx.cfg, app);
            let removed = rel.as_ref().is_ok_and(|r| install::gui_removed(ctx.cfg, app, r));
            let state = match (&gui, &cli) {
                (None, None) => "not_installed",
                _ if removed => "app_removed",
                _ => "installed",
            };
            let update = state == "installed"
                && rel.as_ref().is_ok_and(|r| {
                    let gui_ok = !ctx.cfg.install_apps || util::is_current(gui.as_deref(), &r.version);
                    !(gui_ok && util::is_current(cli.as_deref(), &r.version))
                });
            let (latest, error) = match rel {
                Ok(r) => (Some(r.version), None),
                Err(e) => (None, Some(first_line(&e))),
            };
            Row { app, gui, cli, latest, error, state, update }
        })
        .collect()
}

fn status(ctx: &Ctx, apps: &[App], unreleased: &[String], json: bool) -> u32 {
    let rows = rows(ctx, apps);
    let failures = rows.iter().filter(|r| r.error.is_some()).count() as u32;
    if json {
        let apps: Vec<_> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.app.id,
                    "name": r.app.name,
                    "description": r.app.tagline,
                    "state": r.state,
                    "gui": r.gui,
                    "cli": r.cli,
                    "latest": r.latest,
                    "update_available": r.update,
                    "error": r.error,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "install_command": "craftctl sync <id>...",
            "states": {
                "installed": "app present; plain `craftctl sync` keeps it updated",
                "not_installed": "available; install with `craftctl sync <id>`",
                "app_removed": "GUI deleted; the next plain sync removes its CLI and MCP server",
            },
            "apps": apps,
            "unreleased": unreleased,
        });
        println!("{}", serde_json::to_string_pretty(&doc).expect("JSON of plain values"));
        return failures;
    }
    println!("{:<15} {:>9} {:>9} {:>9}", "app", "gui", "cli", "latest");
    for r in &rows {
        let note = match (&r.error, r.state) {
            (Some(e), _) => format!("  {e}"),
            (None, "not_installed") => "  (not installed)".into(),
            (None, "app_removed") => "  (app removed: sync removes its cli)".into(),
            (None, _) if r.update => "  <- update".into(),
            _ => String::new(),
        };
        let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        let latest = r.latest.clone().unwrap_or_else(|| "?".into());
        println!("{:<15} {:>9} {:>9} {:>9}{note}", r.app.id, show(&r.gui), show(&r.cli), latest);
    }
    failures
}

/// Install or update `apps`. On a plain run (no apps named), an app whose GUI the person
/// deleted has its CLI removed instead of its GUI reinstalled. Returns the failure count and
/// the ids of the apps removed that way.
fn update(ctx: &Ctx, apps: &[App], plain: bool) -> (u32, Vec<String>) {
    let mut failures = 0;
    let mut removed = vec![];
    for (app, rel) in apps.iter().zip(releases(ctx.http, apps)) {
        let rel = match rel {
            Ok(r) => r,
            Err(e) => {
                failures += 1;
                println!("{:<15} ERROR release lookup: {}", app.id, first_line(&e));
                continue;
            }
        };
        if plain && install::gui_removed(ctx.cfg, app, &rel) {
            match install::remove_cli(ctx, app) {
                Ok(s) => println!("{:<15} {s}", app.id),
                Err(e) => {
                    failures += 1;
                    println!("{:<15} ERROR {}", app.id, first_line(&e));
                }
            }
            removed.push(app.id.clone());
            continue;
        }
        let mut parts = vec![];
        for step in install::update(ctx, app, &rel) {
            match step {
                Ok(s) => parts.push(s),
                Err(e) => {
                    failures += 1;
                    parts.push(format!("ERROR {}", first_line(&e)));
                }
            }
        }
        println!("{:<15} {}", app.id, parts.join(" | "));
    }
    (failures, removed)
}

fn mcp(ctx: &Ctx, apps: &[App], full_run: bool, remove: bool) -> u32 {
    let mut desired = vec![];
    let mut unconfined = vec![];
    if !remove {
        for app in apps.iter().filter(|a| !ctx.cfg.mcp_exclude.contains(&a.id)) {
            let bin = install::cli_bin(ctx.cfg, app);
            if !bin.is_file() {
                continue;
            }
            let (args, how) = probe::mcp_args(ctx.cfg, app, &bin);
            if how == Confinement::None {
                unconfined.push(app.id.as_str());
            }
            desired.push(clients::Server {
                name: app.id.clone(),
                command: bin.to_string_lossy().into(),
                args,
            });
        }
    }
    if !unconfined.is_empty() {
        println!(
            "note: no file-confinement option, so these servers have your full file access: {}",
            unconfined.join(", ")
        );
    }
    let names: Vec<String> = if remove { apps.iter().map(|a| a.id.clone()).collect() } else { vec![] };
    let prefix = ctx.cfg.install_root();
    let plan = clients::Plan {
        desired: &desired,
        remove: &names,
        prune: full_run && !remove,
        managed_prefix: &prefix,
    };
    let log = clients::apply(&ctx.cfg.mcp_targets, &plan, ctx.dry_run);
    let failures = log.iter().filter(|l| l.contains("ERROR") || l.contains("FAILED")).count() as u32;
    for line in log {
        println!("  {line}");
    }
    failures
}

fn scope(all: bool) -> Scope {
    if all { Scope::Every } else { Scope::Installed }
}

fn real_main() -> Result<u32> {
    let cli = Cli::parse();
    let cfg = config::load()?;
    let http = Http::new();
    let cat = catalog::load(&http)?;
    let ctx = Ctx { cfg: &cfg, http: &http, dry_run: cli.dry_run };
    if cli.dry_run {
        eprintln!("(dry run: nothing will be downloaded or written)");
    }
    Ok(match cli.cmd {
        Cmd::Status { apps, json } => {
            status(&ctx, &select(&cat, &cfg, &apps, Scope::Every)?, &cat.unreleased, json)
        }
        Cmd::Update { apps, all } => {
            let plain = apps.is_empty() && !all;
            update(&ctx, &select(&cat, &cfg, &apps, scope(all))?, plain).0
        }
        Cmd::Mcp { apps, remove } => {
            mcp(&ctx, &select(&cat, &cfg, &apps, Scope::Installed)?, apps.is_empty(), remove)
        }
        Cmd::Sync { apps, all } => {
            let mut selected = select(&cat, &cfg, &apps, scope(all))?;
            let (failures, removed) = update(&ctx, &selected, apps.is_empty() && !all);
            // Removed apps drop out of the registration, so the prune unregisters them.
            selected.retain(|a| !removed.contains(&a.id));
            failures + mcp(&ctx, &selected, apps.is_empty(), false)
        }
        Cmd::Config => {
            println!("config: {}", config::path().display());
            println!("install folder: {}", cfg.install_root().display());
            println!("allowed folders: {}", cfg.roots().join(", "));
            println!("\navailable apps:");
            for a in &cat.apps {
                let note = if cfg.exclude.contains(&a.id) { " (excluded)" } else { "" };
                println!("  {:<15} {:<28} {}{note}", a.id, a.repo, a.name);
            }
            for (id, why) in &cat.rejected {
                println!("  {id:<15} refused: {why}");
            }
            for id in &cat.unreleased {
                println!("  {id:<15} no stable release yet");
            }
            0
        }
    })
}

fn main() -> ExitCode {
    // Exit quietly when the reader goes away (`craftctl status | head`) instead of panicking.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    match real_main() {
        Ok(0) => ExitCode::SUCCESS,
        Ok(n) => {
            eprintln!("{n} step(s) failed");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("craftctl: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> App {
        App {
            id: id.into(),
            name: id.into(),
            binary: id.into(),
            bundle_name: id.into(),
            repo: format!("storytold/{id}"),
            team: "T".into(),
            linux_key: None,
            tagline: None,
        }
    }

    #[test]
    fn plain_runs_touch_only_installed_apps() {
        let apps = [app("figcraft"), app("cadcraft"), app("mailcraft")];
        let exclude = vec!["mailcraft".to_string()];
        let have = |a: &App| a.id == "figcraft" || a.id == "mailcraft";
        let ids = |v: Vec<App>| v.into_iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(defaults(&apps, &exclude, Scope::Installed, have)), ["figcraft"]);
        assert_eq!(ids(defaults(&apps, &exclude, Scope::Every, have)), ["figcraft", "cadcraft"]);
    }
}
