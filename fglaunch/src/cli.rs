//! Non-interactive commands, for programs that launch FlightGear themselves:
//!
//! - `fglaunch run [--install NAME] [--vr] [FGFS_OPTION...]` starts FlightGear straight into
//!   the sim, without the launcher window. Unrecognised options go to fgfs, so a caller can
//!   pass `--airport=KASE --runway=33 --aircraft=c172p`. Like the menu, it starts OpenDeck
//!   on the FlightGear page if it isn't running, and stops it again when FlightGear exits.
//!   fglaunch waits for FlightGear and exits with its status; FlightGear's output goes to
//!   the caller. FlightGear shares fglaunch's process group, so the caller stops both by
//!   signalling the group (or Ctrl-C).
//! - `fglaunch info [--install NAME]` prints the chosen install as JSON.
//!
//! Without `--install`, both use the install flown last, or else the first one listed.

use crate::config::{Config, State};
use crate::installs::{self, Install};
use crate::process;

const USAGE: &str =
    "usage: fglaunch [run [--install NAME] [--vr] [FGFS_OPTION...] | info [--install NAME]]";

/// Runs a subcommand if one was given. Returns None when the menu should open instead.
pub fn dispatch(cfg: &Config, args: &[String]) -> Option<Result<(), String>> {
    let (command, rest) = args.split_first()?;
    Some(match command.as_str() {
        "run" => run(cfg, rest),
        "info" => info(cfg, rest),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other:?}\n{USAGE}")),
    })
}

struct Options {
    install: Option<String>,
    vr: bool,
    fgfs: Vec<String>,
}

fn parse(args: &[String], allow_fgfs: bool) -> Result<Options, String> {
    let mut opts = Options {
        install: None,
        vr: false,
        fgfs: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if let Some(name) = arg.strip_prefix("--install=") {
            opts.install = Some(name.to_string());
        } else if arg == "--install" {
            let name = args.next().ok_or("--install needs a name")?;
            opts.install = Some(name.clone());
        } else if arg == "--vr" && allow_fgfs {
            opts.vr = true;
        } else if arg == "--" && allow_fgfs {
            opts.fgfs.extend(args.by_ref().cloned());
        } else if allow_fgfs && arg.starts_with("--") {
            if arg == "--launcher" {
                return Err("run starts without the launcher; use the menu for that".into());
            }
            opts.fgfs.push(arg.clone());
        } else {
            return Err(format!("unexpected argument {arg:?}\n{USAGE}"));
        }
    }
    Ok(opts)
}

fn choose(cfg: &Config, name: Option<&str>) -> Result<Install, String> {
    let found = installs::scan(&cfg.installs_dir());
    let by_name = |name: &str| found.iter().find(|i| i.name == name).cloned();
    match name {
        Some(name) => by_name(name).ok_or_else(|| {
            let names: Vec<&str> = found.iter().map(|i| i.name.as_str()).collect();
            format!(
                "no install named {name:?} (installed: {})",
                names.join(", ")
            )
        }),
        // A remembered install that has since been removed falls back to the first one.
        None => State::load()
            .last_flown
            .and_then(|last| by_name(&last))
            .or_else(|| found.first().cloned())
            .ok_or_else(|| format!("no installs in {}", cfg.installs_dir().display())),
    }
}

fn run(cfg: &Config, args: &[String]) -> Result<(), String> {
    let opts = parse(args, true)?;
    if process::flightgear_running() {
        return Err("FlightGear is already running".into());
    }
    let install = choose(cfg, opts.install.as_deref())?;
    let mut cmd = process::flightgear_command(cfg, &install, opts.vr, false)?;
    cmd.args(&opts.fgfs);
    let opendeck = start_deck(cfg);
    let mut fgfs = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            if let Some(deck) = opendeck {
                process::stop_group(deck);
            }
            return Err(format!(
                "could not start {}: {err}",
                install.fgfs().display()
            ));
        }
    };
    let mut state = State::load();
    state.last_flown = Some(install.name.clone());
    state.save();
    // A signal to the group (Ctrl-C, or the caller stopping us) reaches FlightGear, which
    // shuts down; fglaunch stays to stop OpenDeck afterwards.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let status = fgfs.wait();
    if let Some(deck) = opendeck {
        process::stop_group(deck);
    }
    let code = status
        .map_err(|err| format!("lost track of FlightGear: {err}"))?
        .code();
    std::process::exit(code.unwrap_or(1));
}

/// Start OpenDeck on the configured page, as the menu does. Problems are reported but
/// don't stop the flight. Returns OpenDeck only if this call started it.
fn start_deck(cfg: &Config) -> Option<std::process::Child> {
    let path = cfg.opendeck.as_ref()?;
    if process::opendeck_running() {
        return None;
    }
    if let Some(profile) = &cfg.opendeck_profile
        && let Err(err) = process::select_opendeck_profile(&cfg.opendeck_config, profile)
    {
        eprintln!("fglaunch: Stream Deck page: {err}");
    }
    match process::start_opendeck(path) {
        Ok(child) => Some(child),
        Err(err) => {
            eprintln!("fglaunch: {err}");
            None
        }
    }
}

fn info(cfg: &Config, args: &[String]) -> Result<(), String> {
    let opts = parse(args, false)?;
    let install = choose(cfg, opts.install.as_deref())?;
    let json = serde_json::json!({
        "name": install.name,
        "kind": install.kind.label(),
        "version": install.data_version,
        "fgfs": install.fgfs(),
        "fgdata": install.fgdata(),
        "home": install.home(),
        "httpd_port": cfg.httpd_port,
        "terrasync": cfg.terrasync_dir(install.kind),
        "running": process::flightgear_running(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?
    );
    Ok(())
}
