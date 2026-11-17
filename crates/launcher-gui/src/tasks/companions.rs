//! Companion apps: an installer run in a game's prefix, and starting what
//! it put there; see [`lightforge_core::companion`].

use std::collections::BTreeSet;

use super::*;
use lightforge_core::companion::{self, Companion};
use lightforge_core::product::Kind;

/// A Windows program to run, an installer or the program itself, picked
/// through the desktop portal; see `update/report.rs` for why not `rfd`.
pub async fn pick_program() -> Option<PathBuf> {
    let request = ashpd::desktop::file_chooser::OpenFileRequest::default()
        .title("Choose a Windows installer or program")
        .modal(true)
        .multiple(false)
        .filter(ashpd::desktop::file_chooser::FileFilter::new("Windows programs").glob("*.exe"));
    let files = request.send().await.ok()?.response().ok()?;
    files.uris().first().and_then(|uri| uri.to_file_path().ok())
}

/// Start `installer` in `game`'s prefix and return the programs that were
/// there before it, for [`installed_programs`] to compare against.
///
/// Not waited on: Proton's `run` returns only once the whole prefix is
/// empty, and an installer often starts what it installed. The user says
/// when it is done.
pub async fn start_installer(
    config: Config,
    layout: Layout,
    game: ProductCode,
    installer: PathBuf,
) -> Result<BTreeSet<PathBuf>, Problem> {
    tokio::task::spawn_blocking(move || {
        let runner = companion_runner(&config, &layout, &game, None)?;
        let before = companion::programs(&drive_c(&layout));
        tracing::info!("running a companion installer for {}: {}", game.as_str(), installer.display());
        let child = runner.command("run", &installer, Vec::<String>::new()).spawn().map_err(|e| Problem::of(&e))?;
        reap_later(child);
        Ok(before)
    })
    .await
    .map_err(|e| Problem::of(&e))?
}

/// What an installer added since `before`, as paths on this machine.
pub async fn installed_programs(layout: Layout, before: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let drive_c = drive_c(&layout);
        let after = companion::programs(&drive_c);
        companion::installed(&before, &after).into_iter().map(|exe| drive_c.join(exe)).collect()
    })
    .await
    .unwrap_or_default()
}

/// Programs already in the prefix and not on the page yet.
pub async fn programs_in_prefix(layout: Layout, added: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let drive_c = drive_c(&layout);
        companion::found_in_prefix(&drive_c, &added).into_iter().map(|exe| drive_c.join(exe)).collect()
    })
    .await
    .unwrap_or_default()
}

/// Start a companion beside whatever runs in the prefix; not waited on.
pub async fn launch_companion(config: Config, layout: Layout, companion: Companion, runs: Option<Runs>) -> Result<String, Problem> {
    tokio::task::spawn_blocking(move || {
        let exe = companion.path(&drive_c(&layout));
        if !exe.is_file() {
            return Err(format!("{} is no longer at {}", companion.name, exe.display()).into());
        }
        let runner = companion_runner(&config, &layout, &companion.game, runs)?;
        tracing::info!("starting companion {} for {}", companion.name, companion.game.as_str());
        let child = runner.command("run", &exe, Vec::<String>::new()).spawn().map_err(|e| Problem::of(&e))?;
        reap_later(child);
        Ok(format!("{} started", companion.name))
    })
    .await
    .map_err(|e| Problem::of(&e))?
}

fn drive_c(layout: &Layout) -> PathBuf {
    layout.prefix().join("drive_c")
}

/// The game's Proton build: a companion shares the prefix's wineserver
/// with the game, and two builds cannot share one.
fn companion_runner(config: &Config, layout: &Layout, game: &ProductCode, runs: Option<Runs>) -> Result<lightforge_core::prefix::ProtonRunner, Problem> {
    let preferred = runs.unwrap_or_else(|| match config.kind_of(game) {
        Kind::Managed | Kind::Standalone => Runs::Game,
        Kind::HandOff => Runs::BattleNet,
    });
    let runner = runner_for(config, layout, game, preferred);
    let runner = match runs {
        Some(_) => runner,
        None => joining_runner(layout, runner, || {
            runner_for(config, layout, game, match preferred {
                Runs::Game => Runs::BattleNet,
                Runs::BattleNet | Runs::Beside => Runs::Game,
            })
        }),
    }?;
    // The game's MangoHud setting is for the game, not a companion's window.
    let runner = runner.with_env("MANGOHUD", "0");
    if !lightforge_core::preflight::served_by(&runner, layout) {
        return Err("the prefix is running under another Proton build; close what runs there first".to_owned().into());
    }
    Ok(runner)
}

fn joining_runner(
    layout: &Layout,
    preferred: Result<lightforge_core::prefix::ProtonRunner, String>,
    alternative: impl FnOnce() -> Result<lightforge_core::prefix::ProtonRunner, String>,
) -> Result<lightforge_core::prefix::ProtonRunner, String> {
    use lightforge_core::preflight::{ProcKind, scan, served_by};

    if preferred.as_ref().is_ok_and(|runner| served_by(runner, layout))
        || !scan(layout).iter().any(|process| process.kind == ProcKind::WineServer)
    {
        return preferred;
    }
    match alternative() {
        Ok(runner) if served_by(&runner, layout) => Ok(runner),
        _ => preferred,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightforge_core::proton::ProtonPin;

    #[test]
    fn automatic_companions_use_the_actual_launch_pin() {
        let scratch = tempfile::tempdir().unwrap();
        let layout = Layout::with_root(scratch.path());
        let config = Config {
            default_proton: ProtonPin::Pinned("lightforge-test-companion-direct-missing".to_owned()),
            battle_net_proton: ProtonPin::Pinned("lightforge-test-companion-handoff-missing".to_owned()),
            ..Config::default()
        };
        for (runs, pin) in [
            (None, "lightforge-test-companion-direct-missing"),
            (Some(Runs::Game), "lightforge-test-companion-direct-missing"),
            (Some(Runs::BattleNet), "lightforge-test-companion-handoff-missing"),
        ] {
            let error = companion_runner(&config, &layout, &ProductCode::Retail, runs).err().unwrap();
            assert!(error.message.contains(pin), "{}", error.message);
        }
    }

    #[test]
    fn manual_companions_join_the_running_build_and_keep_the_empty_prefix_default() {
        use lightforge_core::prefix::ProtonRunner;
        use lightforge_core::proton::{ProtonFlavor, ProtonRelease, ProtonSource};
        use std::process::{Command, Stdio};

        let scratch = tempfile::tempdir().unwrap();
        let layout = Layout::with_root(scratch.path().join("game"));
        let build = |name: &str| {
            let path = scratch.path().join(name);
            std::fs::create_dir_all(path.join("files/bin")).unwrap();
            std::fs::copy("/bin/cat", path.join("files/bin/wineserver")).unwrap();
            ProtonRunner::new(&ProtonRelease {
                version: name.into(),
                flavor: ProtonFlavor::GloriousEggroll,
                source: ProtonSource::Managed,
                path,
                built_at: None,
            }, &layout, scratch.path())
        };
        let direct = build("direct");
        let client = build("client");
        assert_eq!(joining_runner(&layout, Ok(direct.clone()), || panic!("empty prefix uses its default")).unwrap().wineserver(), direct.wineserver());
        assert!(joining_runner(&layout, Err("missing direct pin".into()), || panic!("empty prefix preserves the pin error")).is_err());

        for active in [&direct, &client] {
            let mut server = Command::new(active.wineserver())
                .env("WINEPREFIX", layout.prefix())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn().unwrap();
            let selected = joining_runner(&layout, Ok(direct.clone()), || Ok(client.clone()));
            let missing_direct = joining_runner(&layout, Err("missing direct pin".into()), || Ok(client.clone()));
            server.kill().unwrap();
            server.wait().unwrap();
            assert_eq!(selected.unwrap().wineserver(), active.wineserver());
            if active.wineserver() == client.wineserver() {
                assert_eq!(missing_direct.unwrap().wineserver(), client.wineserver());
            } else {
                assert!(missing_direct.is_err(), "an unrelated build is refused");
            }
        }
    }
}
