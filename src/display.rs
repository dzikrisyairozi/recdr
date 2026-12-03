//! X displays of recdr's own, for an agent to work on without touching the user's
//! screen: Xvfb, a window manager (openbox) so windows can be listed, and a view-only
//! VNC server (x11vnc) on 127.0.0.1 to watch it. recdr starts the three programs
//! detached and keeps their ids in a small file per display, so `down` and `status` in
//! a later process find them again.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::capture;
use crate::error::{Error, Result};
use crate::model::{DisplayInfo, DisplayList, DisplayOptions};
use crate::platform;

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a window manager or VNC server must stay up to count as started: both exit
/// at once on a display or port they cannot use.
const SETTLE: Duration = Duration::from_millis(700);
const POLL: Duration = Duration::from_millis(50);

const SERVER: &str = "Xvfb";
const WINDOW_MANAGER: &str = "openbox";
const VNC: &str = "x11vnc";
/// TigerVNC's viewer, under the names Debian and Fedora give it.
const VIEWERS: [&str; 2] = ["xtigervncviewer", "vncviewer"];

/// What is kept about a display between processes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    display: String,
    width: u32,
    height: u32,
    vnc_port: Option<u16>,
    processes: Vec<Process>,
}

/// A started program: its id, and when it started, so a later process given the same id
/// is not taken for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Process {
    program: String,
    pid: u32,
    started: u64,
}

impl Process {
    fn alive(&self) -> bool {
        platform::process_started(self.pid) == Some(self.started)
    }
}

impl Saved {
    fn process(&self, program: &str) -> Option<&Process> {
        self.processes.iter().find(|p| p.program == program)
    }

    fn alive(&self, program: &str) -> bool {
        self.process(program).is_some_and(Process::alive)
    }

    fn info(&self) -> DisplayInfo {
        let running = self.alive(SERVER);
        DisplayInfo {
            display: self.display.clone(),
            size: format!("{}x{}", self.width, self.height),
            vnc: self
                .vnc_port
                .filter(|_| running && self.alive(VNC))
                .map(|port| format!("127.0.0.1:{port}")),
            running,
        }
    }
}

/// Starts the display, or the parts of it that are not running. A display that is up
/// keeps the size and port it was started with.
pub fn up(options: &DisplayOptions) -> Result<DisplayInfo> {
    supported()?;
    let file = state_file(options.number)?;
    let mut saved = match read(&file)? {
        Some(saved) if saved.alive(SERVER) => saved,
        _ => {
            let saved = Saved {
                display: options.display.clone(),
                width: options.width,
                height: options.height,
                vnc_port: options.vnc_port,
                processes: Vec::new(),
            };
            check_programs(saved.vnc_port.is_some())?;
            if capture::display_ready(&saved.display) || lock_file(options.number).exists() {
                return Err(Error::DisplayFailed(format!(
                    "display {} is in use by another X server; pick another with --display",
                    saved.display
                )));
            }
            saved
        }
    };
    let started = start_missing(&mut saved, options.number);
    // Written before an error is returned, so `down` can stop what did start.
    write(&file, &saved)?;
    started?;
    Ok(saved.info())
}

fn start_missing(saved: &mut Saved, number: u32) -> Result<()> {
    let display = saved.display.clone();
    if !saved.alive(SERVER) {
        let screen = format!("{}x{}x24", saved.width, saved.height);
        let args = [
            &*display,
            "-screen",
            "0",
            &screen,
            "-dpi",
            "96",
            "-nolisten",
            "tcp",
        ];
        let process = spawn(SERVER, &args, &[], number)?;
        wait_ready(&display, &process, number)?;
        replace(saved, process);
    }
    if !saved.alive(WINDOW_MANAGER) {
        let process = spawn(WINDOW_MANAGER, &[], &[("DISPLAY", &display)], number)?;
        settled(&process, number)?;
        replace(saved, process);
    }
    if let Some(port) = saved.vnc_port
        && !saved.alive(VNC)
    {
        let port = port.to_string();
        let args = [
            "-display",
            &display,
            "-localhost",
            "-rfbport",
            &port,
            "-viewonly",
            "-shared",
            "-forever",
            "-nopw",
            "-quiet",
        ];
        let process = spawn(VNC, &args, &[], number)?;
        settled(&process, number)?;
        replace(saved, process);
    }
    Ok(())
}

fn replace(saved: &mut Saved, process: Process) {
    saved.processes.retain(|p| p.program != process.program);
    saved.processes.push(process);
}

/// Stops the display's programs, the server last. A display that is not running is
/// reported as stopped.
pub fn down(display: &str, number: u32) -> Result<DisplayInfo> {
    supported()?;
    let file = state_file(number)?;
    let Some(saved) = read(&file)? else {
        return Ok(DisplayInfo {
            display: display.to_owned(),
            size: String::new(),
            vnc: None,
            running: false,
        });
    };
    for program in [VNC, WINDOW_MANAGER, SERVER] {
        if let Some(process) = saved.process(program) {
            stop(process);
        }
    }
    if saved.alive(SERVER) {
        return Err(Error::DisplayFailed(format!(
            "{SERVER} for {display} did not stop"
        )));
    }
    std::fs::remove_file(&file)?;
    Ok(saved.info())
}

/// Every display recdr started that is still running. Files of displays that are gone
/// are removed.
pub fn status() -> Result<DisplayList> {
    supported()?;
    let dir = state_dir()?;
    let mut displays = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DisplayList { displays });
        }
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        match read(&path)? {
            Some(saved) if saved.alive(SERVER) => displays.push(saved.info()),
            _ => std::fs::remove_file(&path)?,
        }
    }
    displays.sort_by(|a, b| a.display.cmp(&b.display));
    Ok(DisplayList { displays })
}

/// Opens a view-only VNC viewer on the caller's own display.
pub fn watch(display: &str, number: u32) -> Result<DisplayInfo> {
    supported()?;
    let saved = read(&state_file(number)?)?
        .filter(|s| s.alive(SERVER))
        .ok_or_else(|| {
            Error::DisplayFailed(format!("{display} is not up; run recdr display up"))
        })?;
    let info = saved.info();
    let (Some(port), Some(_)) = (saved.vnc_port, &info.vnc) else {
        return Err(Error::DisplayFailed(format!(
            "{display} has no VNC server; start it without --no-vnc"
        )));
    };
    let Some((viewer, path)) = VIEWERS.iter().find_map(|v| find(v).map(|p| (*v, p))) else {
        return Err(Error::DisplayFailed(format!(
            "no VNC viewer was found; install tigervnc-viewer, or point any viewer at 127.0.0.1:{port}"
        )));
    };
    let target = format!("127.0.0.1::{port}");
    let args = ["-ViewOnly", "-Shared", "-RemoteResize=0", &target];
    let log = log_file(viewer, number)?;
    platform::spawn_detached(&path, &os(&args), &[], log)?;
    Ok(info)
}

fn supported() -> Result<()> {
    if capture::X11 {
        Ok(())
    } else {
        Err(Error::UnsupportedPlatform)
    }
}

/// Every program `up` needs, named at once with the package to install.
fn check_programs(vnc: bool) -> Result<()> {
    let mut wanted = vec![(SERVER, "xvfb"), (WINDOW_MANAGER, "openbox")];
    if vnc {
        wanted.push((VNC, "x11vnc"));
    }
    let missing: Vec<_> = wanted
        .into_iter()
        .filter(|(p, _)| find(p).is_none())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let programs: Vec<_> = missing.iter().map(|(p, _)| *p).collect();
    let packages: Vec<_> = missing.iter().map(|(_, p)| *p).collect();
    let hint = if vnc && programs == [VNC] {
        ", or start the display with --no-vnc"
    } else {
        ""
    };
    Err(Error::DisplayFailed(format!(
        "{} not found on PATH; on Debian or Ubuntu: sudo apt install {}{hint}",
        programs.join(", "),
        packages.join(" ")
    )))
}

fn spawn(program: &str, args: &[&str], env: &[(&str, &str)], number: u32) -> Result<Process> {
    let path = find(program)
        .ok_or_else(|| Error::DisplayFailed(format!("{program} not found on PATH")))?;
    let env: Vec<(&str, &OsStr)> = env.iter().map(|(k, v)| (*k, OsStr::new(*v))).collect();
    let pid = platform::spawn_detached(&path, &os(args), &env, log_file(program, number)?)?;
    Ok(Process {
        program: program.to_owned(),
        pid,
        started: platform::process_started(pid).unwrap_or(0),
    })
}

fn os<'a>(args: &[&'a str]) -> Vec<&'a OsStr> {
    args.iter().map(|arg| OsStr::new(*arg)).collect()
}

/// Waits until the new server takes connections.
fn wait_ready(display: &str, process: &Process, number: u32) -> Result<()> {
    let begun = Instant::now();
    while begun.elapsed() < READY_TIMEOUT {
        if capture::display_ready(display) {
            return Ok(());
        }
        if !process.alive() {
            break;
        }
        std::thread::sleep(POLL);
    }
    stop(process);
    Err(failed_to_start(process, number))
}

fn settled(process: &Process, number: u32) -> Result<()> {
    std::thread::sleep(SETTLE);
    if process.alive() {
        Ok(())
    } else {
        Err(failed_to_start(process, number))
    }
}

fn failed_to_start(process: &Process, number: u32) -> Error {
    let log = log_path(&process.program, number).ok();
    let last = log
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| {
            text.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let place = log.map_or_else(String::new, |p| format!("; its log is {}", p.display()));
    Error::DisplayFailed(format!("{} did not start: {last}{place}", process.program))
}

fn stop(process: &Process) {
    if !process.alive() {
        return;
    }
    platform::terminate(process.pid, false);
    let begun = Instant::now();
    while process.alive() && begun.elapsed() < STOP_TIMEOUT {
        std::thread::sleep(POLL);
    }
    if process.alive() {
        platform::terminate(process.pid, true);
        std::thread::sleep(POLL);
    }
}

/// The program's path on PATH.
fn find(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// The file an X server holds while it runs on display `number`.
fn lock_file(number: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{number}-lock"))
}

/// `$XDG_STATE_HOME/recdr/displays`, or `~/.local/state/recdr/displays`.
fn state_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| Error::DisplayFailed("HOME is not set".into()))?;
            PathBuf::from(home).join(".local/state")
        }
    };
    Ok(base.join("recdr/displays"))
}

fn state_file(number: u32) -> Result<PathBuf> {
    Ok(state_dir()?.join(format!("{number}.json")))
}

fn log_path(program: &str, number: u32) -> Result<PathBuf> {
    Ok(state_dir()?.join(format!("{number}-{program}.log")))
}

fn log_file(program: &str, number: u32) -> Result<std::fs::File> {
    let path = log_path(program, number)?;
    std::fs::create_dir_all(state_dir()?)?;
    Ok(std::fs::File::create(path)?)
}

fn read(file: &Path) -> Result<Option<Saved>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write(file: &Path, saved: &Saved) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = file.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(saved)?)?;
    std::fs::rename(temporary, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(processes: Vec<Process>) -> Saved {
        Saved {
            display: ":97".into(),
            width: 1280,
            height: 800,
            vnc_port: Some(5997),
            processes,
        }
    }

    fn this_process(program: &str) -> Process {
        let pid = std::process::id();
        Process {
            program: program.into(),
            pid,
            started: platform::process_started(pid).unwrap(),
        }
    }

    #[test]
    fn a_display_runs_while_its_server_does() {
        let gone = saved(vec![]);
        assert_eq!(
            gone.info(),
            DisplayInfo {
                display: ":97".into(),
                size: "1280x800".into(),
                vnc: None,
                running: false,
            }
        );
        let up = saved(vec![this_process(SERVER), this_process(VNC)]);
        assert!(up.info().running);
        assert_eq!(up.info().vnc.as_deref(), Some("127.0.0.1:5997"));
        let no_vnc = saved(vec![this_process(SERVER)]);
        assert_eq!(no_vnc.info().vnc, None);
    }

    #[test]
    fn a_reused_process_id_is_not_ours() {
        let mut process = this_process(SERVER);
        assert!(process.alive());
        process.started += 1;
        assert!(!process.alive());
    }

    #[test]
    fn the_state_file_survives_a_round_trip() {
        let dir = std::env::temp_dir().join(format!("recdr-unit-{}-display", std::process::id()));
        let file = dir.join("97.json");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read(&file).unwrap(), None);
        let value = saved(vec![this_process(SERVER)]);
        write(&file, &value).unwrap();
        assert_eq!(read(&file).unwrap(), Some(value));
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(read(&file).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn programs_are_found_on_path() {
        // A display needs X11, and only there is `sh` sure to be on PATH.
        if !capture::X11 {
            return;
        }
        assert!(find("sh").is_some());
        assert!(find("no-such-program-recdr").is_none());
    }
}
