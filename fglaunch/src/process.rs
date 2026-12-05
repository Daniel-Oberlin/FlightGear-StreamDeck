use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::installs::Install;

/// A running FlightGear session started from the menu.
pub struct Flight {
    pub child: Child,
    pub install: String,
    pub vr: bool,
    pub started: Instant,
    /// FlightGear's own log, watched for runaway growth.
    pub log: PathBuf,
    /// Where FlightGear's stdout/stderr go, so they don't draw over the menu.
    pub console_log: PathBuf,
    /// Set only when this session started OpenDeck, so it is stopped afterwards.
    pub opendeck: Option<Child>,
    /// Stopped from the menu, so a signal exit is expected rather than a crash.
    pub stop_requested: bool,
}

pub fn start_flightgear(cfg: &Config, install: &Install, vr: bool) -> Result<Child, String> {
    let home = install.home();
    let console_log = home.join("launch.log");
    let mut cmd = flightgear_command(cfg, install, vr, true)?;
    let out =
        File::create(&console_log).map_err(|err| format!("{}: {err}", console_log.display()))?;
    let err_out = out.try_clone().map_err(|err| err.to_string())?;
    cmd.stdin(Stdio::null())
        .stdout(out)
        .stderr(err_out)
        // Own process group, so stopping it also stops the AppImage's child processes.
        .process_group(0);
    cmd.spawn()
        .map_err(|err| format!("could not start {}: {err}", install.fgfs().display()))
}

/// The fgfs command for one install, with its folders prepared. With `launcher`, FlightGear
/// opens its own launcher window; without it, it starts straight into the sim.
pub fn flightgear_command(
    cfg: &Config,
    install: &Install,
    vr: bool,
    launcher: bool,
) -> Result<Command, String> {
    let home = install.home();
    fs::create_dir_all(home.join("Input")).map_err(|err| format!("{}: {err}", home.display()))?;
    link_joysticks(cfg, &home)?;
    let terrasync = cfg.terrasync_dir(install.kind);
    fs::create_dir_all(&terrasync).map_err(|err| format!("{}: {err}", terrasync.display()))?;

    let mut cmd = Command::new(install.fgfs());
    if launcher {
        cmd.arg("--launcher");
    }
    cmd.arg(format!("--fg-root={}", install.fgdata().display()))
        .arg(format!("--terrasync-dir={}", terrasync.display()))
        .arg(format!("--httpd={}", cfg.httpd_port))
        .arg(format!("--addon={}", cfg.addon_dir().display()));
    if install.aircraft().is_dir() {
        cmd.arg(format!("--fg-aircraft={}", install.aircraft().display()));
    }
    if vr {
        cmd.args(["--enable-vr", "--prop:/sim/current-view/y-offset-m=0.2"]);
        if let Some(runtime) = &cfg.vr_runtime_json {
            cmd.env("XR_RUNTIME_JSON", runtime);
        }
    } else {
        cmd.args(["--disable-vr", "--prop:/sim/current-view/y-offset-m=0.0"]);
    }
    cmd.args(extra_args(install));
    prefer_nvidia(&mut cmd);
    cmd.env("FG_HOME", &home).current_dir(&install.dir);
    Ok(cmd)
}

/// PRIME render offload variables: render on the NVIDIA card even when the desktop
/// renders on another GPU (an integrated one), the way "Launch using NVIDIA" does.
const NVIDIA_OFFLOAD: [(&str, &str); 3] = [
    ("__NV_PRIME_RENDER_OFFLOAD", "1"),
    ("__GLX_VENDOR_LIBRARY_NAME", "nvidia"),
    ("__VK_LAYER_NV_optimus", "NVIDIA_only"),
];

/// Render FlightGear on the NVIDIA card when its driver is loaded. Without this, a
/// machine whose desktop runs on an integrated GPU starts FlightGear there too.
/// `FGLAUNCH_GPU=default` leaves the choice to the system; variables already set win.
fn prefer_nvidia(cmd: &mut Command) {
    let choice = std::env::var("FGLAUNCH_GPU").unwrap_or_default();
    if choice.eq_ignore_ascii_case("default") || !Path::new("/proc/driver/nvidia/version").exists()
    {
        return;
    }
    for (var, value) in offload_env(|var| std::env::var_os(var).is_some()) {
        cmd.env(var, value);
    }
}

fn offload_env(is_set: impl Fn(&str) -> bool) -> Vec<(&'static str, &'static str)> {
    if is_set("__NV_PRIME_RENDER_OFFLOAD") || is_set("__GLX_VENDOR_LIBRARY_NAME") {
        return Vec::new(); // someone chose already
    }
    NVIDIA_OFFLOAD.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offload_env_respects_an_earlier_choice() {
        assert_eq!(offload_env(|_| false).len(), 3);
        assert!(offload_env(|v| v == "__GLX_VENDOR_LIBRARY_NAME").is_empty());
    }
}

/// Extra fgfs options for one install, from an optional `args` file in its folder:
/// one option per line, blank lines and lines starting with # ignored. Useful for
/// nightlies, e.g. exposure or debug properties.
fn extra_args(install: &Install) -> Vec<String> {
    fs::read_to_string(install.dir.join("args"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Share the repo's joystick bindings with every install. A real directory is left alone.
fn link_joysticks(cfg: &Config, home: &Path) -> Result<(), String> {
    let link = home.join("Input").join("Joysticks");
    if link.symlink_metadata().is_err() {
        symlink(cfg.joysticks_dir(), &link).map_err(|err| format!("{}: {err}", link.display()))?;
    }
    Ok(())
}

/// Make OpenDeck open on `profile` for every device that has it, by setting the device's
/// selected profile before OpenDeck starts (it reads this only at startup).
/// Returns how many devices were set.
pub fn select_opendeck_profile(opendeck_config: &Path, profile: &str) -> Result<usize, String> {
    let profiles = opendeck_config.join("profiles");
    let entries =
        fs::read_dir(&profiles).map_err(|err| format!("{}: {err}", profiles.display()))?;
    let mut set = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let (Some(device), Some("json")) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|e| e.to_str()),
        ) else {
            continue;
        };
        if !profiles
            .join(device)
            .join(format!("{profile}.json"))
            .is_file()
        {
            continue;
        }
        let mut config: serde_json::Value = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let Some(fields) = config.as_object_mut() else {
            continue;
        };
        fields.insert("selected_profile".into(), profile.into());
        let text = serde_json::to_string_pretty(&config).map_err(|err| err.to_string())?;
        fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))?;
        set += 1;
    }
    if set == 0 {
        return Err(format!("no OpenDeck device has a profile named {profile}"));
    }
    Ok(set)
}

pub fn start_opendeck(appimage: &Path) -> Result<Child, String> {
    let mut cmd = Command::new(appimage);
    cmd.arg("--hide")
        .current_dir(appimage.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // OpenDeck stalls during startup when it is attached to the menu's terminal, so
    // give it its own session. That also makes it its own process group for stopping.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|err| format!("could not start OpenDeck: {err}"))
}

/// Ask a process group to exit, escalating to SIGKILL if it hasn't after a few seconds.
pub fn stop_group(mut child: Child) {
    let pgid = child.id() as libc::pid_t;
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let _ = child.wait();
}

/// stop_group, in the background so the menu stays responsive.
pub fn stop_group_in_background(child: Child) {
    thread::spawn(move || stop_group(child));
}

pub fn signal_group(child: &Child, signal: libc::c_int) {
    unsafe { libc::kill(-(child.id() as libc::pid_t), signal) };
}

/// Any FlightGear running, whether started from here or not.
pub fn flightgear_running() -> bool {
    processes().any(|p| p.comm == "fgfs")
}

/// OpenDeck runs as its AppImage plus the real binary; either one counts.
pub fn opendeck_running() -> bool {
    processes().any(|p| {
        p.exe
            .as_deref()
            .and_then(|exe| exe.file_name())
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("opendeck"))
    })
}

struct Proc {
    comm: String,
    exe: Option<PathBuf>,
}

fn processes() -> impl Iterator<Item = Proc> {
    let me = std::process::id().to_string();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(move |entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.chars().all(|c| c.is_ascii_digit()) && name != me
        })
        .filter_map(|entry| {
            let dir = entry.path();
            let comm = fs::read_to_string(dir.join("comm"))
                .ok()?
                .trim()
                .to_string();
            let exe = fs::read_link(dir.join("exe")).ok();
            Some(Proc { comm, exe })
        })
}
