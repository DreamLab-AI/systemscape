//! SystemScape — 3D system telemetry and agent work history in the terminal.
//!
//! `telemetry` draws one labelled ridge per channel over a two-hour window,
//! for this machine and any listed in a hosts file (`hosts`);
//! `activity` draws recorded agent work as a city of sessions. This module owns the terminal guard,
//! the row-diffing frame buffer and the helpers both views share.

pub(crate) use gemini_engine::{
    core::{ColChar, Colour, Modifier, Vec2D},
    mesh3d::{Face, Mesh3D, Transform3D, Vec3D},
    view3d::{DisplayMode, Viewport},
};
mod activity;
mod activity_data;
mod alerts;
mod hosts;
mod insight;
mod mcp;
mod metrics;
mod pixels;
mod report;
mod sensors;
mod telemetry;
#[cfg(feature = "tgk")]
mod tgk;

/// Restore terminal state on normal exit, errors and unwinding.
struct Terminal;
impl Terminal {
    fn enter() -> std::io::Result<Self> {
        use crossterm::{
            cursor::Hide,
            event::{EnableFocusChange, EnableMouseCapture},
            execute,
            terminal::{enable_raw_mode, EnterAlternateScreen},
        };
        enable_raw_mode()?;
        let guard = Self;
        // Focus reports let a view stop working while its tab is in the background.
        execute!(
            std::io::stdout(),
            EnterAlternateScreen,
            Hide,
            EnableFocusChange,
            EnableMouseCapture
        )?;
        Ok(guard)
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        use crossterm::{
            cursor::Show,
            event::{DisableFocusChange, DisableMouseCapture},
            execute,
            terminal::{disable_raw_mode, LeaveAlternateScreen},
        };
        #[cfg(feature = "tgk")]
        tgk::finish();
        let _ = disable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableFocusChange,
            Show,
            LeaveAlternateScreen
        );
    }
}

/// Whether a view is on screen, and whether it has the keyboard.
///
/// In tmux, "visible" means the pane's window is the current window of an
/// attached session: a pane beside the active one in a split is visible but
/// not focused. tmux is asked every two seconds; focus reports from the
/// terminal update the state at once in between. Outside tmux a view is
/// always treated as visible, and focus reports only change its pace.
pub(crate) struct Sight {
    pane: Option<std::ffi::OsString>,
    visible: bool,
    focused: bool,
    checked: std::time::Instant,
    #[cfg(feature = "tgk")]
    probed: bool,
}

impl Sight {
    pub(crate) fn new() -> Self {
        let mut sight = Self {
            pane: std::env::var_os("TMUX_PANE"),
            visible: true,
            focused: true,
            checked: std::time::Instant::now(),
            #[cfg(feature = "tgk")]
            probed: false,
        };
        sight.ask_tmux();
        sight
    }

    // tmux discards passthrough from hidden tabs. Defer the one-shot probe
    // until this pane can receive the client response, between input polls.
    #[cfg(feature = "tgk")]
    fn probe_graphics(&mut self) -> std::io::Result<()> {
        if self.focused() && !self.probed {
            self.probed = true;
            tgk::start()?;
        }
        Ok(())
    }

    /// On screen: keep data current and draw it.
    pub(crate) fn visible(&self) -> bool {
        self.visible
    }

    /// On screen and receiving keys: animate at full rate.
    pub(crate) fn focused(&self) -> bool {
        self.visible && self.focused
    }

    /// Re-ask tmux when the last answer is two seconds old. Returns true
    /// when the view has just come back on screen.
    pub(crate) fn tick(&mut self) -> bool {
        if self.pane.is_none() || self.checked.elapsed() < std::time::Duration::from_secs(2) {
            return false;
        }
        let was = self.visible;
        self.ask_tmux();
        !was && self.visible
    }

    /// Apply a focus report. Returns true when the view has just come back on screen.
    pub(crate) fn focus(&mut self, gained: bool) -> bool {
        let was = self.visible;
        self.focused = gained;
        if gained {
            self.visible = true; // only a visible pane can take focus
        }
        !was && self.visible
    }

    fn ask_tmux(&mut self) {
        self.checked = std::time::Instant::now();
        let Some(pane) = &self.pane else { return };
        let answer = std::process::Command::new("tmux")
            .arg("display-message")
            .arg("-p")
            .arg("-t")
            .arg(pane)
            .arg("#{window_active} #{pane_active} #{session_attached}")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        // If tmux cannot answer, keep the last state rather than guess.
        if let Some((visible, focused)) = answer.as_deref().and_then(parse_tmux_sight) {
            self.visible = visible;
            self.focused = focused;
        }
    }
}

/// Parse `"<window_active> <pane_active> <session_attached>"`.
fn parse_tmux_sight(answer: &str) -> Option<(bool, bool)> {
    let mut fields = answer.split_whitespace();
    let (window, pane, clients) = (fields.next()?, fields.next()?, fields.next()?);
    let visible = window == "1" && clients.parse::<u32>().ok()? > 0;
    Some((visible, visible && pane == "1"))
}

fn term_dims() -> (usize, usize) {
    let (w, h) = terminal_size::terminal_size()
        .map(|(tw, th)| (i64::from(tw.0), i64::from(th.0)))
        .unwrap_or((110, 32));
    (w.clamp(1, 512) as usize, (h - 1).clamp(1, 180) as usize)
}

/// Front/back row buffers avoid erasing the terminal between completed frames.
#[derive(Default)]
struct FrameBuffer {
    front: Vec<String>,
    dims: (usize, usize),
}
impl FrameBuffer {
    /// Write only the rows that changed, inside one synchronized update.
    fn present_rows(&mut self, back: Vec<String>, dims: (usize, usize)) -> std::io::Result<()> {
        use std::io::Write;
        let resized = self.dims != dims;
        let mut output = String::from("\x1b[?2026h");
        if resized {
            output.push_str("\x1b[0m\x1b[2J");
        }
        for (y, row) in back.iter().enumerate() {
            if resized || self.front.get(y) != Some(row) {
                output.push_str(&format!("\x1b[{};1H\x1b[0m{row}", y + 1));
            }
        }
        #[cfg(feature = "tgk")]
        if let Some(status) = crate::tgk::status(&back, dims) {
            output.push_str(&format!("\x1b[{};1H\x1b[0;2m\x1b[K{status}", dims.1 + 1));
        }
        output.push_str("\x1b[0m\x1b[?2026l");
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(output.as_bytes())?;
        stdout.flush()?;
        self.front = back;
        self.dims = dims;
        Ok(())
    }
}

/// What a telemetry command line asks for.
#[derive(Debug, PartialEq)]
enum TelemetryMode {
    View {
        demo: bool,
        hosts: Option<std::path::PathBuf>,
        federation_dir: Option<std::path::PathBuf>,
        extras: sensors::Extras,
        alerts: Option<std::path::PathBuf>,
    },
    Probe {
        interval: std::time::Duration,
        gpu_interval: std::time::Duration,
    },
}

/// Parse the telemetry options (everything except `--activity` runs).
fn telemetry_mode(args: &[String]) -> Result<TelemetryMode, String> {
    let (mut demo, mut probe, mut hosts, mut federation_dir, mut alerts) =
        (false, false, None, None, None);
    let (mut interval, mut gpu_interval) = (None, None);
    let mut extras = sensors::Extras::default();
    let mut rest = args.iter().skip(1);
    let seconds = |flag: &str, value: Option<&String>| -> Result<f64, String> {
        value
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && (0.5..=600.0).contains(v))
            .ok_or_else(|| format!("{flag} needs a number of seconds from 0.5 to 600"))
    };
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--probe" => probe = true,
            "--hosts" => {
                let path = rest.next().ok_or("--hosts needs a file path")?;
                hosts = Some(std::path::PathBuf::from(path));
            }
            "--federation" => {
                let path = rest.next().ok_or("--federation needs a directory path")?;
                federation_dir = Some(std::path::PathBuf::from(path));
            }
            "--alerts" => alerts = Some(rest.next().ok_or("--alerts needs a file path")?.into()),
            "--interval" => interval = Some(seconds(arg, rest.next())?),
            "--gpu-interval" => gpu_interval = Some(seconds(arg, rest.next())?),
            "--containers" => extras.containers = true,
            "--llama-metrics" => {
                let url = rest.next().ok_or("--llama-metrics needs an http:// URL")?;
                extras.llama = Some(sensors::HttpUrl::parse(url)?);
            }
            other => return Err(format!("unknown telemetry option {other}; see --help")),
        }
    }
    if probe {
        if demo || hosts.is_some() || alerts.is_some() || extras != sensors::Extras::default() {
            return Err("--probe takes only --interval, --gpu-interval and --record".into());
        }
        let interval = interval.unwrap_or(2.0);
        let gpu_interval = gpu_interval.unwrap_or(10.0).max(interval);
        return Ok(TelemetryMode::Probe {
            interval: std::time::Duration::from_secs_f64(interval),
            gpu_interval: std::time::Duration::from_secs_f64(gpu_interval),
        });
    }
    if interval.is_some() || gpu_interval.is_some() {
        return Err(
            "--interval and --gpu-interval apply to --probe; set a host's in its hosts file".into(),
        );
    }
    if demo && (hosts.is_some() || federation_dir.is_some()) {
        return Err(
            "--demo is synthetic and cannot be combined with --hosts or --federation".into(),
        );
    }
    if demo && extras != sensors::Extras::default() {
        return Err("--demo is synthetic and runs neither docker nor network requests".into());
    }
    Ok(TelemetryMode::View {
        demo,
        hosts,
        federation_dir,
        extras,
        alerts,
    })
}

/// Modes other than telemetry: the first flag present on the command line
/// picks the mode, which then parses the whole command line itself. A new
/// mode is one line here.
/// `--help`, after the version line.
const HELP: &str = "\
Usage: systemscape [--demo | --hosts FILE] [--alerts FILE] [--record] [--no-marks]
                   [--containers] [--llama-metrics URL]
       systemscape --probe [--interval SECS] [--gpu-interval SECS] [--record]
       systemscape --activity [--demo] [--alerts FILE] [--text|--json|--snapshot]
                              [--home PATH] [--workspace PATH] [--archive PATH]
       systemscape --activity --summary [--day YYYY-MM-DD] [--json]
       systemscape --activity --cast [--day YYYY-MM-DD] [--size WxH] [--length SECS]
       systemscape --status [--tmux] [--gpu] [--no-sensors]
       systemscape --mcp
       systemscape --metrics ADDR [--metrics-allow-remote] [--gpu]

Telemetry: one labelled 3D ridge per channel, GPUs split per card; older left, now right.
           Space holds/resumes flight, arrows steer, +/- zoom, 0 reset, f flat view, q quits.
           ,/. (or [/]) scrubs a vertical time slice, a auto-ranges channels, j/k spotlights a ridge,
           w cycles time window (2h/6h/24h/7d from --record), m toggles activity marks.
           A label pulses with a triangle when its value rises above its own 2 h band.
           With a hosts file, Tab or 1-9 picks the host shown; v compares all hosts at once.
Activity: a city of recorded work. District = project, tower = session, floor = action.
          Space follows live work or holds, j/k session, Enter or f detail view (j/k record,
          n/N next error/commit/prompt, Enter source), / search, x filter (all/active/errors),
          t height mode (actions/tokens/time), z timezone (UTC/local/24h), [/] day, arrows steer,
          +/- zoom, 0 reset, h strip, ? sources, q quits.
          b delegation arcs, c shared-file roads, g yesterday's skyline, e heat from a
          recorded history. r replays the day: Space play/pause, ,/. record, </> speed,
          Home/End, Esc or r back to live.
Both views: C cycles colour theme (Midnight/Obsidian/Amber/Frost), ! lists alert rules.
            They pause while their tmux window is not on screen, and slow down while visible
            but unfocused.

  --demo     synthetic fixture; activity demo never opens agent histories
  --hosts    hosts file to watch (default $XDG_CONFIG_HOME/systemscape/hosts.toml, if present)
  --federation DIR  watch the hosts whose frames a Stratum telemetry daemon keeps in DIR
                    set SYSTEMSCAPE_FEDERATION_VIEW=3d to start on ridges, v toggles comparison
             (<name>.json, <name>.history.jsonl); read only while on screen, which is
             what tells the daemon someone is watching
  --alerts   alert rules file (default $XDG_CONFIG_HOME/systemscape/alerts.toml, if present)
  --record   append this machine's 150 s slots to $XDG_STATE_HOME/systemscape/telemetry.jsonl
             (the only file SystemScape writes; 14 days kept)
  --no-marks telemetry: do not read agent histories for time-axis marks
  --containers  ridges for the busiest containers' CPU and memory (docker stats; on screen only)
  --llama-metrics URL  a llama.cpp server's /metrics over plain http:// (a network request)
  --probe    print this machine's readings as JSON lines, for a viewer elsewhere
  --interval / --gpu-interval  probe sensor and nvidia-smi periods (default 2 and 10 s)
  --text     bounded activity tree, also the default when stdout is redirected
  --json     bounded activity records and coverage
  --snapshot one 120x38 ANSI activity frame (requires a terminal)
  --summary  one day's digest: projects, sessions, stuck sessions, contended files
  --cast     asciicast v2 recording of a replay of one day, to stdout
             (record text included; use --demo for anything shared)
  --status   one short line for a tmux status bar or prompt (--tmux adds colour)
  --mcp      read-only MCP server on stdio for agents
  --metrics  OpenMetrics endpoint at ADDR (loopback unless --metrics-allow-remote)
  --help     show this help
  --renderers  list compiled renderers
  --version  print version";

type Mode = fn(&[String]) -> std::io::Result<()>;
const MODES: &[(&str, Mode)] = &[
    // Insight outputs come before `--activity`, which they also accept.
    ("--summary", report::summary),
    ("--status", report::status),
    ("--mcp", mcp::run),
    ("--metrics", metrics::run),
    ("--cast", activity::cast),
    ("--activity", activity::run),
];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("systemscape {}\n\n{}", env!("CARGO_PKG_VERSION"), HELP);
        return;
    }
    if args.len() == 2 && args[1] == "--renderers" {
        println!(
            "{}",
            if cfg!(feature = "tgk") {
                "ansi tgk"
            } else {
                "ansi"
            }
        );
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("systemscape {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some((_, run)) = MODES
        .iter()
        .find(|(flag, _)| args.iter().any(|a| a == flag))
    {
        if let Err(error) = run(&args) {
            eprintln!("systemscape: {error}");
            std::process::exit(1);
        }
        return;
    }
    let (args, join) = match telemetry::join::split_flags(&args) {
        Ok(split) => split,
        Err(error) => {
            eprintln!("systemscape: {error}");
            std::process::exit(2);
        }
    };
    let result = match telemetry_mode(&args) {
        Err(error) => {
            eprintln!("systemscape: {error}");
            std::process::exit(2);
        }
        Ok(TelemetryMode::Probe {
            interval,
            gpu_interval,
        }) => match telemetry::probe(interval, gpu_interval, join.record) {
            // The viewer went away: that is how a probe is meant to end.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        },
        Ok(TelemetryMode::View {
            demo,
            hosts,
            federation_dir,
            extras,
            alerts,
        }) => telemetry::run(telemetry::Options {
            demo,
            hosts,
            federation_dir,
            extras,
            alerts,
            join,
        }),
    };
    if let Err(error) = result {
        eprintln!("systemscape: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tmux_sight_separates_visible_from_focused() {
        use super::parse_tmux_sight as parse;
        assert_eq!(parse("1 1 1\n"), Some((true, true)));
        assert_eq!(
            parse("1 0 2"),
            Some((true, false)),
            "split pane beside the active one"
        );
        assert_eq!(
            parse("0 1 1"),
            Some((false, false)),
            "another window is current"
        );
        assert_eq!(parse("1 1 0"), Some((false, false)), "no client attached");
        assert_eq!(parse("garbage"), None);
    }

    #[test]
    fn telemetry_flags_parse_and_conflicts_are_refused() {
        use super::{telemetry_mode as mode, TelemetryMode};
        use std::time::Duration;
        let argv = |line: &str| {
            std::iter::once("systemscape")
                .chain(line.split_whitespace())
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            mode(&argv("")),
            Ok(TelemetryMode::View {
                demo: false,
                hosts: None,
                federation_dir: None,
                extras: Default::default(),
                alerts: None,
            })
        );
        assert_eq!(
            mode(&argv("--hosts /etc/h.toml")),
            Ok(TelemetryMode::View {
                demo: false,
                hosts: Some("/etc/h.toml".into()),
                federation_dir: None,
                extras: Default::default(),
                alerts: None,
            })
        );
        assert_eq!(
            mode(&argv("--federation /run/telemetry")),
            Ok(TelemetryMode::View {
                demo: false,
                hosts: None,
                federation_dir: Some("/run/telemetry".into()),
                extras: Default::default(),
                alerts: None,
            })
        );
        assert_eq!(
            mode(&argv("--alerts /etc/a.toml")),
            Ok(TelemetryMode::View {
                demo: false,
                hosts: None,
                federation_dir: None,
                extras: Default::default(),
                alerts: Some("/etc/a.toml".into()),
            })
        );
        assert_eq!(
            mode(&argv("--probe --interval 5")),
            Ok(TelemetryMode::Probe {
                interval: Duration::from_secs(5),
                gpu_interval: Duration::from_secs(10)
            })
        );
        assert_eq!(
            mode(&argv("--probe --interval 20 --gpu-interval 3")),
            Ok(TelemetryMode::Probe {
                interval: Duration::from_secs(20),
                gpu_interval: Duration::from_secs(20)
            }),
            "the GPU is never asked more often than the sensors"
        );
        for bad in [
            "--hosts",
            "--probe --demo",
            "--probe --hosts x",
            "--probe --alerts x",
            "--alerts",
            "--interval 2",
            "--demo --hosts x",
            "--probe --interval 0",
            "--probe --interval soon",
            "--bogus",
        ] {
            assert!(mode(&argv(bad)).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn sensor_flags_parse_and_senseless_combinations_are_refused() {
        use super::{sensors, telemetry_mode as mode, TelemetryMode};
        let argv = |line: &str| {
            std::iter::once("systemscape")
                .chain(line.split_whitespace())
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let url = sensors::HttpUrl::parse("http://127.0.0.1:8085/metrics").unwrap();
        assert_eq!(
            mode(&argv(
                "--containers --llama-metrics http://127.0.0.1:8085/metrics --hosts h.toml"
            )),
            Ok(TelemetryMode::View {
                demo: false,
                hosts: Some("h.toml".into()),
                federation_dir: None,
                extras: sensors::Extras {
                    containers: true,
                    llama: Some(url),
                },
                alerts: None,
            })
        );
        for bad in [
            "--llama-metrics",
            "--llama-metrics https://host/metrics",
            "--llama-metrics host:8085",
            "--probe --containers",
            "--probe --llama-metrics http://host/metrics",
            "--demo --containers",
            "--demo --llama-metrics http://host/metrics",
        ] {
            assert!(mode(&argv(bad)).is_err(), "{bad} should be refused");
        }
    }
}
