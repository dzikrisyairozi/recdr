use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::control;
use crate::error::{Error, Result};
use crate::request::{self, DisplayRequest, ExportRequest, RecordRequest};

#[derive(Parser)]
#[command(name = "recdr", version, about = "Screen recorder for AI agents")]
struct Cli {
    /// X display to work on, such as :99, instead of DISPLAY (Linux). For `display`, the
    /// display to manage [default: :99]
    #[arg(long, global = true)]
    display: Option<String>,
    #[command(subcommand)]
    command: Command,
}

// Parsed once per process, so the size of the largest variant does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// List visible top-level windows
    Windows,
    /// List monitors
    Monitors,
    /// List the tabs of a browser
    Tabs(TabsCmd),
    /// Record for a fixed time or while a command runs, then print the result
    Record(RecordCmd),
    /// Start recording in the background and print its id
    Start(StartCmd),
    /// Stop a background recording and print the result
    Stop(IdCmd),
    /// Label the current moment of a background recording
    Mark(MarkCmd),
    /// Show one recording, or every recording under the output root
    Status(StatusCmd),
    /// Print paths of stored frames of a finished recording
    Frames(FramesCmd),
    /// Write a GIF or an MP4 from part of a finished recording
    Export(ExportCmd),
    /// Run the MCP server on stdio
    Mcp,
    /// Open the recorder window
    Gui(GuiCmd),
    /// Install the newest release over this binary
    Update(UpdateCmd),
    /// Run an X display of recdr's own for an agent, and watch it (Linux)
    #[command(subcommand)]
    Display(DisplayCmd),
    /// The background recorder that `start` spawns
    #[command(name = "_recorder", hide = true)]
    Recorder { dir: PathBuf },
}

/// Exactly one of these picks what to record.
#[derive(Args)]
struct TargetFlags {
    /// Window id from `recdr windows`
    #[arg(long)]
    window_id: Option<u64>,
    /// Window whose title contains this text, ignoring case
    #[arg(long)]
    window: Option<String>,
    /// Window owned by a process with this executable name, e.g. chrome.exe
    #[arg(long)]
    process: Option<String>,
    /// Rectangle x,y,width,height in physical pixels, inside one monitor
    #[arg(long, allow_hyphen_values = true)]
    region: Option<String>,
    /// Monitor index from `recdr monitors`, starting at 0
    #[arg(long)]
    monitor: Option<usize>,
    /// Browser to attach to: a port, an http:// or ws:// URL, or chrome
    #[arg(long)]
    cdp: Option<String>,
    /// Tab id from `recdr tabs`
    #[arg(long)]
    tab_id: Option<String>,
    /// Tab whose title or URL contains this text, ignoring case
    #[arg(long)]
    tab: Option<String>,
}

#[derive(Args)]
struct RecordFlags {
    #[command(flatten)]
    target: TargetFlags,
    /// Capture rate limit, 1 to 60 [default: 15]
    #[arg(long)]
    fps: Option<u32>,
    /// The recording stops itself at this length [default: 5m]
    #[arg(long)]
    max_duration: Option<String>,
    /// The recording stops itself at this directory size [default: 2GB]
    #[arg(long)]
    max_size: Option<String>,
    /// gif, mp4, gif,mp4 or none [default: gif]
    #[arg(long)]
    format: Option<String>,
    /// Leave the mouse cursor out of the frames
    #[arg(long)]
    no_cursor: bool,
    /// Do not record clicks or draw click rings
    #[arg(long)]
    no_click_highlight: bool,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct RecordCmd {
    #[command(flatten)]
    flags: RecordFlags,
    /// Stop after this long, e.g. 10s
    #[arg(long)]
    duration: Option<String>,
    /// Record while this command runs, e.g. -- npm test
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct StartCmd {
    #[command(flatten)]
    flags: RecordFlags,
}

#[derive(Args)]
struct TabsCmd {
    /// Browser to attach to: a port, an http:// or ws:// URL, or chrome
    #[arg(long)]
    cdp: String,
}

#[derive(Args)]
struct IdCmd {
    /// Recording id
    id: String,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct MarkCmd {
    /// Recording id
    id: String,
    /// Text shown under the frame on the contact sheet
    label: String,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct StatusCmd {
    /// Recording id; every recording when left out
    id: Option<String>,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct FramesCmd {
    /// Recording id
    id: String,
    /// Times such as 500ms,1s; each gives the frame on screen then
    #[arg(long, value_delimiter = ',')]
    at: Vec<String>,
    /// One frame per interval, e.g. 500ms
    #[arg(long)]
    every: Option<String>,
    /// The frames where the screen changed
    #[arg(long)]
    keyframes: bool,
    /// Scale wider frames down to this width into samples/
    #[arg(long)]
    max_width: Option<u32>,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct ExportCmd {
    /// Recording id
    id: String,
    /// Where to write; the extension picks the format, .gif or .mp4. An existing file is replaced
    #[arg(long)]
    file: PathBuf,
    /// Start of the part to keep, e.g. 2s or 1500ms [default: the start of the recording]
    #[arg(long)]
    from: Option<String>,
    /// End of the part to keep [default: the end of the recording]
    #[arg(long)]
    until: Option<String>,
    /// Rectangle x,y,width,height to keep, in pixels from the top-left corner [default: the whole picture]
    #[arg(long, allow_hyphen_values = true)]
    crop: Option<String>,
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct GuiCmd {
    /// Output root [default: .recdr]
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Subcommand)]
enum DisplayCmd {
    /// Start Xvfb, openbox and a view-only VNC server on 127.0.0.1
    Up(DisplayUpCmd),
    /// Stop a display that `display up` started
    Down,
    /// List the displays that `display up` started
    Status,
    /// Open a view-only VNC viewer on your own screen
    Watch,
}

#[derive(Args)]
struct DisplayUpCmd {
    /// Width x height [default: 1280x800]
    #[arg(long)]
    size: Option<String>,
    /// VNC server port on 127.0.0.1 [default: 5900 + the display's number]
    #[arg(long)]
    vnc_port: Option<u16>,
    /// Start no VNC server
    #[arg(long)]
    no_vnc: bool,
}

#[derive(Args)]
struct UpdateCmd {
    /// Only report whether a newer release exists
    #[arg(long)]
    check: bool,
}

impl ExportCmd {
    fn into_request(self) -> ExportRequest {
        ExportRequest {
            id: self.id,
            file: self.file,
            from: self.from,
            until: self.until,
            crop: self.crop,
            out: self.out,
        }
    }
}

impl RecordFlags {
    fn into_request(self) -> RecordRequest {
        RecordRequest {
            window_id: self.target.window_id,
            window: self.target.window,
            process: self.target.process,
            region: self.target.region,
            monitor: self.target.monitor,
            cdp: self.target.cdp,
            tab_id: self.target.tab_id,
            tab: self.target.tab,
            fps: self.fps,
            max_duration: self.max_duration,
            max_size: self.max_size,
            format: self.format,
            no_cursor: self.no_cursor,
            no_click_highlight: self.no_click_highlight,
            out: self.out,
            duration: None,
            command: None,
        }
    }
}

/// Parses the command line, runs the command and prints its JSON. Returns the exit code.
/// The MCP server and the app are passed in, so front ends do not import each other.
pub fn run(serve_mcp: fn() -> Result<()>, open_gui: fn(PathBuf) -> Result<()>) -> i32 {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
            let _ = e.print();
            return 0;
        }
        Err(e) => return fail(&Error::Usage(e.to_string().trim().to_owned())),
    };
    let display = cli.display;
    if let Some(name) = &display
        && !matches!(cli.command, Command::Display(_))
    {
        let chosen = request::parse_display(name).and_then(|(d, _)| control::use_display(&d));
        if let Err(e) = chosen {
            return fail(&e);
        }
    }
    // Some(json) is printed on stdout; None prints nothing.
    let outcome: Result<Option<String>> = match cli.command {
        Command::Windows => text(control::list_windows()),
        Command::Monitors => text(control::list_monitors()),
        Command::Tabs(cmd) => text(
            request::parse_endpoint(&cmd.cdp).and_then(|endpoint| control::list_tabs(&endpoint)),
        ),
        Command::Record(cmd) => {
            let request = RecordRequest {
                duration: cmd.duration,
                command: (!cmd.command.is_empty()).then_some(cmd.command),
                ..cmd.flags.into_request()
            };
            text(request.into_options().and_then(control::record))
        }
        Command::Start(cmd) => text(
            cmd.flags
                .into_request()
                .into_options()
                .and_then(control::start),
        ),
        Command::Stop(cmd) => {
            text(request::resolve_out(cmd.out).and_then(|out| control::stop(&out, &cmd.id)))
        }
        Command::Mark(cmd) => text(
            request::resolve_out(cmd.out).and_then(|out| control::mark(&out, &cmd.id, &cmd.label)),
        ),
        Command::Status(cmd) => text(
            request::resolve_out(cmd.out).and_then(|out| control::status(&out, cmd.id.as_deref())),
        ),
        // The recorder reports its own failure into the log; JSON there would bury it.
        Command::Recorder { dir } => return i32::from(control::run_recorder(dir).is_err()),
        Command::Frames(cmd) => text(
            request::parse_selection(&cmd.at, cmd.every.as_deref(), cmd.keyframes).and_then(
                |selection| {
                    let out = request::resolve_out(cmd.out)?;
                    control::frames(&out, &cmd.id, &selection, cmd.max_width, None, None)
                },
            ),
        ),
        Command::Export(cmd) => text(cmd.into_request().into_options().and_then(control::export)),
        Command::Mcp => serve_mcp().map(|()| None),
        Command::Gui(cmd) => request::resolve_out(cmd.out)
            .and_then(open_gui)
            .map(|()| None),
        Command::Update(cmd) if cmd.check => text(control::update_check()),
        Command::Update(_) => text(control::update()),
        Command::Display(DisplayCmd::Up(cmd)) => text(
            DisplayRequest {
                display,
                size: cmd.size,
                vnc_port: cmd.vnc_port,
                no_vnc: cmd.no_vnc,
            }
            .into_options()
            .and_then(|options| control::display_up(&options)),
        ),
        Command::Display(DisplayCmd::Status) => text(control::display_status()),
        Command::Display(DisplayCmd::Down) => text(
            request::parse_display(display.as_deref().unwrap_or(request::DEFAULT_DISPLAY))
                .and_then(|(d, n)| control::display_down(&d, n)),
        ),
        Command::Display(DisplayCmd::Watch) => text(
            request::parse_display(display.as_deref().unwrap_or(request::DEFAULT_DISPLAY))
                .and_then(|(d, n)| control::display_watch(&d, n)),
        ),
    };
    match outcome {
        Ok(Some(text)) => {
            println!("{text}");
            0
        }
        Ok(None) => 0,
        Err(e) => fail(&e),
    }
}

fn text<T: Serialize>(value: Result<T>) -> Result<Option<String>> {
    Ok(Some(serde_json::to_string(&value?)?))
}

fn fail(error: &Error) -> i32 {
    eprintln!("{}", error.to_json());
    error.exit_code()
}
