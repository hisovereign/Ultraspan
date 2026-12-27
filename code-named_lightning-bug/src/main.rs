use std::collections::HashSet;
use std::fs;
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use libmpv_sys::*;
use signal_hook::consts::signal::{SIGINT, SIGUSR1, SIGUSR2, SIGTERM};
use signal_hook::iterator::Signals;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_DEPTH_FROM_PARENT;
use zbus::blocking::{Connection as ZbusConnection, Proxy as ZbusProxy};

// ----------------------------------------------------------------------
// Constants
// ----------------------------------------------------------------------

const US_POSITION:  u32 = 1 << 0;
const US_SIZE:      u32 = 1 << 1;
const MOVE_FLAGS:   u32 = (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11);
const GRAVITY_NW:   u32 = 1;

const MAIN_LOOP_MAX_ITERATIONS: u64 = 10_000_000;
const MIN_CROP_DIMENSION: i32 = 16;

// ----------------------------------------------------------------------
// Types
// ----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
struct Monitor {
    x: i16,
    y: i16,
    w: u16,
    h: u16,
}

#[derive(Clone)]
struct Config {
    vo:                String,
    hwdec:             String,
    start:             u64,
    scale:             String,
    log_file:          String,
    tick_seconds:      u64,
    framedrop:         String,
    screensaver_pause: bool,
    suspend_pause:     bool,
    click_relower:     bool,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            vo:                "gpu-next".to_string(),
            hwdec:             "auto-safe".to_string(),
            start:             0,
            scale:             "bilinear".to_string(),
            log_file:          "/tmp/mpv.log".to_string(),
            tick_seconds:      15,
            framedrop:         "vo".to_string(),
            screensaver_pause: true,
            suspend_pause:     true,
            click_relower:     true,
        }
    }
}

struct VideoWindow {
    wid:    u32,
    monitor_index: usize,
    target: (u32, u32, u32, u32),
    mpv:    *mut mpv_handle,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum VideoMode {
    Span,
    PerMonitor,
    On,
}

enum VideoSource {
    Span { path: String, vw: u32, vh: u32 },
    PerMonitor { paths: Vec<String> },
    On(Vec<(usize, String)>),
}

enum Action {
    ListMonitors,
    Run { source: VideoSource },
}

#[derive(PartialEq)]
enum ArgMode {
    Normal,
    PerMonitor,
    On,
}

struct WindowPlan {
    monitor_index: usize,
    video_path:    String,
    crop:          Option<Crop>,
}

// ----------------------------------------------------------------------
// Entry point
// ----------------------------------------------------------------------

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (action, start_override) = parse_args()?;
    let mut cfg = load_config();
    if let Some(s) = start_override {
        cfg.start = s;
    }

    let monitors = get_monitors()?;
    assert!(!monitors.is_empty(), "monitor list must not be empty");
    let span = Span::from(&monitors);

    match action {
        Action::ListMonitors => {
            print_monitor_layout(&monitors, &span);
            Ok(())
        }
        Action::Run { source } => {
            let plan = build_plan(&source, &monitors, &span)?;
            validate_plan(&plan, &monitors)?;
            let mode = match &source {
                VideoSource::Span { .. }      => VideoMode::Span,
                VideoSource::PerMonitor { .. } => VideoMode::PerMonitor,
                VideoSource::On(..)           => VideoMode::On,
            };
            run_daemon(&monitors, &plan, mode, &cfg)
        }
    }
}

// ----------------------------------------------------------------------
// Argument parsing
// ----------------------------------------------------------------------

fn print_usage(prog: &str) {
    eprintln!(
        "lightning-bug {} — multi-monitor video wallpaper daemon\n\
         \n\
         Usage:\n\
         \x20 {p} [--split] [--start=SECONDS] <video>\n\
         \x20 {p} --per-monitor <v0> <v1> ... <vN>\n\
         \x20 {p} --on <idx:video> [<idx:video> ...]\n\
         \x20 {p} --list-monitors\n\
         \x20 {p} --version\n\
         \n\
         Flags:\n\
         \x20 --split, -s           Span one video across all monitors\n\
         \x20 --per-monitor         One video per monitor (all)\n\
         \x20 --on idx:path         Video on specific monitors only\n\
         \x20 --list-monitors       Print monitor layout and exit\n\
         \x20 --start=N             Start playback at N seconds\n\
         \x20 --version, -V         Print version\n\
         \x20 --help, -h            Print this message\n\
         \n\
         Signals:\n\
         \x20 SIGUSR1               Pause playback\n\
         \x20 SIGUSR2               Resume playback\n\
         \x20 SIGINT, SIGTERM       Stop cleanly\n\
         \n\
         Config: ~/.config/ultraspan/video-daemon.conf\n",
        env!("CARGO_PKG_VERSION"),
        p = prog
    );
}

fn parse_args() -> Result<(Action, Option<u64>), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut list_monitors = false;
    let mut video: Option<String> = None;
    let mut per_monitor: Vec<String> = Vec::new();
    let mut on_pairs: Vec<(usize, String)> = Vec::new();
    let mut start_override: Option<u64> = None;
    let mut mode = ArgMode::Normal;

    for a in args.iter().skip(1) {
        match mode {
            ArgMode::Normal => {
                if a == "--version" || a == "-V" {
                    println!("lightning-bug {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                } else if a == "--help" || a == "-h" {
                    print_usage(&args[0]);
                    std::process::exit(0);
                } else if a == "--list-monitors" || a == "--list" {
                    list_monitors = true;
                } else if a == "--split" || a == "-s" {
                    // no-op: span mode is now the default
                } else if a == "--per-monitor" {
                    mode = ArgMode::PerMonitor;
                } else if a == "--on" {
                    mode = ArgMode::On;
                } else if let Some(v) = a.strip_prefix("--start=") {
                    start_override = Some(v.parse()?);
                } else if a.starts_with("--") {
                    eprintln!("Unknown flag: {}", a);
                    print_usage(&args[0]);
                    std::process::exit(1);
                } else if video.is_none() {
                    video = Some(a.clone());
                }
            }
            ArgMode::PerMonitor => {
                per_monitor.push(a.clone());
            }
            ArgMode::On => {
                let Some((idx_str, path)) = a.split_once(':') else {
                    eprintln!("--on expects idx:path, got {:?}", a);
                    std::process::exit(1);
                };
                let idx: usize = idx_str.parse()?;
                on_pairs.push((idx, path.to_string()));
            }
        }
    }

    if list_monitors {
        return Ok((Action::ListMonitors, start_override));
    }

    if !on_pairs.is_empty() {
        return Ok((Action::Run { source: VideoSource::On(on_pairs) }, start_override));
    }

    if !per_monitor.is_empty() {
        return Ok((
            Action::Run { source: VideoSource::PerMonitor { paths: per_monitor } },
            start_override,
        ));
    }

    match video {
        Some(v) => {
            let (vw, vh) = get_video_dimensions(&v)?;
            Ok((
                Action::Run { source: VideoSource::Span { path: v, vw, vh } },
                start_override,
            ))
        }
        None => {
            print_usage(&args[0]);
            std::process::exit(1);
        }
    }
}

// ----------------------------------------------------------------------
// Plan construction and validation
// ----------------------------------------------------------------------

fn build_plan(
    source: &VideoSource,
    monitors: &[Monitor],
    span: &Span,
) -> Result<Vec<WindowPlan>, Box<dyn std::error::Error>> {
    let mut plan = Vec::new();
    match source {
        VideoSource::Span { path, vw, vh } => {
            for (i, mon) in monitors.iter().enumerate() {
                plan.push(WindowPlan {
                    monitor_index: i,
                    video_path: path.clone(),
                    crop: Some(compute_crop(mon, span, *vw, *vh)?),
                });
            }
        }
        VideoSource::PerMonitor { paths } => {
            if paths.len() != monitors.len() {
                return Err(format!(
                    "per-monitor mode needs exactly {} video(s); got {}",
                    monitors.len(),
                    paths.len()
                ).into());
            }
            for (i, path) in paths.iter().enumerate() {
                plan.push(WindowPlan {
                    monitor_index: i,
                    video_path: path.clone(),
                    crop: None,
                });
            }
        }
        VideoSource::On(pairs) => {
            let mut seen: HashSet<usize> = HashSet::new();
            for (idx, _) in pairs {
                if !seen.insert(*idx) {
                    return Err(format!("--on: duplicate monitor index {}", idx).into());
                }
            }
            for (idx, path) in pairs {
                plan.push(WindowPlan {
                    monitor_index: *idx,
                    video_path: path.clone(),
                    crop: None,
                });
            }
            plan.sort_by_key(|p| p.monitor_index);
        }
    }
    Ok(plan)
}

fn validate_plan(
    plan: &[WindowPlan],
    monitors: &[Monitor],
) -> Result<(), Box<dyn std::error::Error>> {
    for p in plan {
        if p.monitor_index >= monitors.len() {
            return Err(format!(
                "monitor index {} out of range (have {})",
                p.monitor_index,
                monitors.len()
            ).into());
        }
        if !Path::new(&p.video_path).exists() {
            return Err(format!("video not found: {}", p.video_path).into());
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Config file
// ----------------------------------------------------------------------

fn config_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    std::path::PathBuf::from(home)
        .join(".config")
        .join("ultraspan")
        .join("video-daemon.conf")
}

fn load_config() -> Config {
    let mut cfg = Config::default();
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return cfg,
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "vo"       => cfg.vo = value.to_string(),
            "hwdec"    => cfg.hwdec = value.to_string(),
            "scale"    => cfg.scale = value.to_string(),
            "log_file" => cfg.log_file = value.to_string(),
            "framedrop" => cfg.framedrop = value.to_string(),
            "screensaver_pause" => match value.parse::<bool>() {
                Ok(b) => cfg.screensaver_pause = b,
                Err(_) => eprintln!("config: 'screensaver_pause' must be true or false, got {:?}", value),
            },
            "suspend_pause" => match value.parse::<bool>() {
                Ok(b) => cfg.suspend_pause = b,
                Err(_) => eprintln!("config: 'suspend_pause' must be true or false, got {:?}", value),
            },
            "click_relower" => match value.parse::<bool>() {
                Ok(b) => cfg.click_relower = b,
                Err(_) => eprintln!("config: 'click_relower' must be true or false, got {:?}", value),
            },
            "start"    => match value.parse::<u64>() {
                Ok(n) => cfg.start = n,
                Err(_) => eprintln!("config: 'start' must be an integer, got {:?}", value),
            },
            "tick_seconds" => match value.parse::<u64>() {
                Ok(n) if n >= 1 => cfg.tick_seconds = n,
                _ => eprintln!("config: 'tick_seconds' must be a positive integer, got {:?}", value),
            },
            _ => eprintln!("config: unknown key {:?}", key),
        }
    }
    cfg
}

// ----------------------------------------------------------------------
// Monitor handling
// ----------------------------------------------------------------------

struct Span {
    min_x: i16,
    min_y: i16,
    total_w: u16,
    total_h: u16,
}

impl Span {
    fn from(monitors: &[Monitor]) -> Self {
        let min_x = monitors.iter().map(|m| m.x).min().unwrap_or(0);
        let min_y = monitors.iter().map(|m| m.y).min().unwrap_or(0);
        let max_x = monitors.iter().map(|m| m.x + m.w as i16).max().unwrap_or(0);
        let max_y = monitors.iter().map(|m| m.y + m.h as i16).max().unwrap_or(0);
        Span {
            min_x,
            min_y,
            total_w: (max_x - min_x) as u16,
            total_h: (max_y - min_y) as u16,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Crop {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn compute_crop(mon: &Monitor, span: &Span, vw: u32, vh: u32) -> Result<Crop, String> {
    let is_portrait = false;

    let (crop_x, crop_y, crop_w, crop_h) = if is_portrait {
        // --- Portrait / Phone Video: Slice Horizontally (Top to Bottom) ---
        let rel_x = (mon.x - span.min_x) as f64 / span.total_w as f64;
        let num_monitors = (span.total_w / mon.w).max(1) as f64;

        let c_w = vw as i32;
        let c_h = (vh as f64 / num_monitors) as i32;
        let c_x = 0;
        
        // Clamp so the final slice doesn't go past the bottom of the video
        let mut c_y = (rel_x * vh as f64) as i32;
        if c_y + c_h > vh as i32 {
            c_y = (vh as i32 - c_h).max(0);
        }

        (c_x, c_y, c_w, c_h)
    } else {
        // --- Landscape Video: Standard Vertical Slice (Left to Right) ---
        let mut c_x = ((mon.x - span.min_x) as f64 / span.total_w as f64 * vw as f64) as i32;
        let mut c_y = ((mon.y - span.min_y) as f64 / span.total_h as f64 * vh as f64) as i32;
        let c_w = (mon.w as f64 / span.total_w as f64 * vw as f64) as i32;
        let c_h = (mon.h as f64 / span.total_h as f64 * vh as f64) as i32;

        // Clamp to prevent going off the edge of the video
        if c_x + c_w > vw as i32 { c_x = (vw as i32 - c_w).max(0); }
        if c_y + c_h > vh as i32 { c_y = (vh as i32 - c_h).max(0); }

        (c_x, c_y, c_w, c_h)
    };

    if crop_w < MIN_CROP_DIMENSION {
        return Err(format!("crop width {} too small", crop_w));
    }
    if crop_h < MIN_CROP_DIMENSION {
        return Err(format!("crop height {} too small", crop_h));
    }

    Ok(Crop { x: crop_x, y: crop_y, w: crop_w, h: crop_h })
}

fn print_monitor_layout(monitors: &[Monitor], span: &Span) {
    println!("Span: {}x{}", span.total_w, span.total_h);
    println!("Monitors: {}", monitors.len());
    for (i, m) in monitors.iter().enumerate() {
        println!("  [{}] {}x{}+{}+{}", i, m.w, m.h, m.x, m.y);
    }
}

fn get_monitors() -> Result<Vec<Monitor>, Box<dyn std::error::Error>> {
    let out = Command::new("xrandr").arg("--listmonitors").output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let mut v = Vec::new();
    for l in s.lines() {
        if let Some(m) = parse_monitor_line(l) {
            v.push(m);
        }
    }
    if v.is_empty() {
        return Err("no monitors found".into());
    }
    // Sort monitors left-to-right based on X coordinate
    v.sort_by_key(|m| m.x);
    Ok(v)
}

fn parse_monitor_line(l: &str) -> Option<Monitor> {
    let parts: Vec<&str> = l.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let g = parts.iter().find(|t| t.contains('x') && t.contains('+'))?;
    let gp: Vec<&str> = g.split('+').collect();
    if gp.len() != 3 {
        return None;
    }
    let wh: Vec<&str> = gp[0].split('x').collect();
    if wh.len() != 2 {
        return None;
    }
    Some(Monitor {
        x: gp[1].parse().ok()?,
        y: gp[2].parse().ok()?,
        w: wh[0].split('/').next()?.parse().ok()?,
        h: wh[1].split('/').next()?.parse().ok()?,
    })
}

fn get_video_dimensions(f: &str) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    let out = Command::new("ffprobe")
        .args(&[
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height:stream_tags=rotate:stream_side_data=rotation",
            "-of", "default=noprint_wrappers=1",
            f,
        ])
        .output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    
    let mut width = 0;
    let mut height = 0;
    let mut rotation = 0;

    for line in s.lines() {
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            match key {
                "width" => width = val.parse().unwrap_or(0),
                "height" => height = val.parse().unwrap_or(0),
                "rotate" | "rotation" => rotation = val.parse().unwrap_or(0),
                _ => {}
            }
        }
    }

    if width == 0 || height == 0 {
        return Err("ffprobe dims missing".into());
    }

    // Normalize rotation to 0-359 (ffprobe can output -90)
    let rotation = (rotation + 360) % 360;

    // If rotated 90 or 270 degrees, swap width and height
    if rotation == 90 || rotation == 270 {
        Ok((height, width))
    } else {
        Ok((width, height))
    }
}

fn read_volume() -> i64 {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let path = std::path::PathBuf::from(home)
        .join(".config")
        .join("ultraspan")
        .join("config");
    if let Ok(text) = fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "video_volume" {
                    return v.trim().parse().unwrap_or(0);
                }
            }
        }
    }
    0
}

fn read_all_audio() -> bool {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let path = std::path::PathBuf::from(home)
        .join(".config")
        .join("ultraspan")
        .join("config");
    if let Ok(text) = fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "video_all_audio" {
                    let val = v.trim().to_lowercase();
                    return matches!(val.as_str(), "true" | "yes" | "1" | "on");
                }
            }
        }
    }
    false  // default: only the first instance plays audio
}

// ----------------------------------------------------------------------
// Daemon
// ----------------------------------------------------------------------

fn run_daemon(
    monitors: &[Monitor],
    plan: &[WindowPlan],
    mode: VideoMode,
    cfg: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "lightning-bug {} — {} video(s) on {} monitor(s)",
        env!("CARGO_PKG_VERSION"),
        plan.len(),
        monitors.len()
    );
    eprintln!(
        "Config: vo={} hwdec={} scale={} framedrop={} tick={}s screensaver_pause={} suspend_pause={} click_relower={} log={}",
        cfg.vo, cfg.hwdec, cfg.scale, cfg.framedrop, cfg.tick_seconds,
        cfg.screensaver_pause, cfg.suspend_pause, cfg.click_relower, cfg.log_file
    );

    let span = Span::from(monitors);
    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;

    let atoms = Atoms::intern(&conn)?;
    let state_values = [atoms.below, atoms.sticky, atoms.skip_tb, atoms.skip_pg];

    let mut videos: Vec<VideoWindow> = Vec::with_capacity(plan.len());

    for p in plan {
        let mon = &monitors[p.monitor_index];

        match &p.crop {
            Some(c) => eprintln!(
                "Monitor {} {},{} {}x{} -> span crop {}x{}+{}+{}",
                p.monitor_index, mon.x, mon.y, mon.w, mon.h, c.w, c.h, c.x, c.y
            ),
            None => eprintln!(
                "Monitor {} {},{} {}x{} -> video: {}",
                p.monitor_index, mon.x, mon.y, mon.w, mon.h, p.video_path
            ),
        }

        let window = create_and_place_window(&conn, root, mon, &atoms, &state_values)?;

        let mpv = unsafe { mpv_create() };
        if mpv.is_null() {
            return Err("mpv_create failed".into());
        }
        
        if let Err(e) = configure_mpv(mpv, p.crop.as_ref(), mon.w, mon.h, window, p.monitor_index, cfg) {
            unsafe { mpv_terminate_destroy(mpv); }
            return Err(e);
        }
        if let Err(e) = load_video(mpv, &p.video_path) {
            unsafe { mpv_terminate_destroy(mpv); }
            return Err(e);
        }

        videos.push(VideoWindow {
            wid: window,
            monitor_index: p.monitor_index,
            target: (mon.x as u32, mon.y as u32, mon.w as u32, mon.h as u32),
            mpv,
        });
    }

fn reload_video_in_place(
    videos: &[VideoWindow],
    monitors: &[Monitor],
    span: &Span,
    new_path: &str,
    mode: VideoMode,
    target_monitor: Option<usize>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !Path::new(new_path).exists() {
        return Err(format!("new video not found: {}", new_path).into());
    }

    match mode {
        VideoMode::Span => {
            // Span: single file split across monitors. All windows must
            // reload together with recomputed crops for new dimensions.
            let (vw, vh) = get_video_dimensions(new_path)?;
            for v in videos {
                let mon = monitors.iter().find(|m| {
                    m.x as u32 == v.target.0 && m.y as u32 == v.target.1
                }).ok_or("could not match video window to monitor")?;
                let crop = compute_crop(mon, span, vw, vh)?;
                let new_vf = format!(
                    "crop={}:{}:{}:{},scale={}:{}",
                    crop.w, crop.h, crop.x, crop.y, mon.w, mon.h
                );
                set_mpv_property_string(v.mpv, "vf", &new_vf)?;
                let cmd = format!("loadfile \"{}\" replace", new_path.replace('"', "\\\""));
                let c = std::ffi::CString::new(cmd)?;
                unsafe { check_mpv_error(mpv_command_string(v.mpv, c.as_ptr()))?; }
            }
        }
        VideoMode::PerMonitor | VideoMode::On => {
            // Each monitor has its own file. Change only the targeted
            // window(s), or all if target_monitor is None.
            for v in videos {
                if let Some(t) = target_monitor {
                    if v.monitor_index != t { continue; }
                }
                let cmd = format!("loadfile \"{}\" replace", new_path.replace('"', "\\\""));
                let c = std::ffi::CString::new(cmd)?;
                unsafe { check_mpv_error(mpv_command_string(v.mpv, c.as_ptr()))?; }
            }
        }
    }

    Ok(())
}

    // ---- Click watcher ----
    // Re-lower windows if the WM raises them on click.
    if cfg.click_relower {
        let window_ids: Vec<u32> = videos.iter().map(|v| v.wid).collect();
        if let Err(e) = spawn_click_watcher(window_ids) {
            eprintln!("click watcher failed (non-fatal): {}", e);
        }
    } else {
        eprintln!("click watcher disabled by config");
    }

    // ---- Audio policy ----
    // By default only the first instance plays audio; the rest get aid=no.
    // GUI toggle video_all_audio enables all instances.
    apply_audio_policy(&videos, read_all_audio());

    // ---- Sync ----
    eprintln!("All windows ready — syncing playback");
    for v in &videos {
        let cmd = std::ffi::CString::new("seek 0 absolute")?;
        unsafe { mpv_command_string(v.mpv, cmd.as_ptr()); }
    }
    for v in &videos {
        set_mpv_property_string(v.mpv, "pause", "no")?;
    }
    eprintln!("Playback synced");

    // ---- PID file ----
    let pid = std::process::id();
    let uid = unsafe { libc::getuid() };
    let pid_dir = format!("/run/user/{}/ultraspan", uid);
    fs::create_dir_all(&pid_dir)?;
    let pid_file = format!("{}/video-daemon.pid", pid_dir);
    fs::write(&pid_file, pid.to_string())?;

    // Write the video window IDs so the GUI popup can set opacity on them
    // without needing xdotool or a WM query.
    let wid_file = format!("{}/video-windows", pid_dir);
    // Write the current mode so the GUI popup can enable/disable
    // Change Video accordingly.
    let mode_file = format!("{}/video-mode", pid_dir);
    let mode_str = match mode {
        VideoMode::Span       => "span",
        VideoMode::PerMonitor => "per-monitor",
        VideoMode::On         => "on",
    };
    fs::write(&mode_file, mode_str)?;
    let wid_list: Vec<String> = videos.iter()
        .map(|v| format!("{}:{}", v.wid, v.monitor_index))
        .collect();
    fs::write(&wid_file, wid_list.join("\n"))?;

    // ---- Signal handling via channel ----
    let (sig_tx, sig_rx) = mpsc::channel::<i32>();
    let sig_tx_dbus = sig_tx.clone();   // <-- clone before the OS signal thread consumes it
    let sig_rtmin = libc::SIGRTMIN();
    let sig_rtmin_change = sig_rtmin + 1;
    let sig_rtmin_volume = sig_rtmin + 2;
    let sig_rtmin_audio = sig_rtmin + 3;
    let mut signals = Signals::new([SIGINT, sig_rtmin, sig_rtmin_change, sig_rtmin_volume, sig_rtmin_audio, SIGUSR1, SIGUSR2, SIGTERM])?;
    thread::spawn(move || {
        for sig in signals.forever() {
            if sig_tx.send(sig).is_err() {
                break;
            }
        }
    });

    // ---- D-Bus watchers (screensaver + suspend) ----
    // They push SIGUSR1/SIGUSR2 into the same channel, so the refcount
    // below treats them the same as signals from the script.
    spawn_dbus_watchers(cfg, sig_tx_dbus);

    // ---- Main loop ----
    // `pause_count` is a refcount: each pause source adds 1, each resume
    // subtracts 1. Wallpaper is paused whenever count > 0. This means
    // overlapping sources (fullscreen + screensaver, etc.) don't clobber
    // each other.
    let mut pause_count: i32 = 0;
    let mut iterations: u64 = 0;
    loop {
        iterations += 1;
        if iterations > MAIN_LOOP_MAX_ITERATIONS {
            eprintln!("main loop exceeded {} iterations; exiting", MAIN_LOOP_MAX_ITERATIONS);
            break;
        }

        match sig_rx.recv_timeout(Duration::from_secs(cfg.tick_seconds)) {
            Ok(SIGUSR1) => {
                pause_count += 1;
                eprintln!("pause requested (count={})", pause_count);
            }
            Ok(SIGUSR2) => {
                pause_count = (pause_count - 1).max(0);
                eprintln!("resume requested (count={})", pause_count);
            }
            Ok(sig) if sig == sig_rtmin => {
                // Toggle: if paused for any reason, resume; otherwise pause.
                if pause_count > 0 {
                    pause_count = 0;
                    eprintln!("toggle → resume");
                } else {
                    pause_count = 1;
                    eprintln!("toggle → pause");
                }
            }
            Ok(sig) if sig == sig_rtmin_change => {
                let base = format!("/run/user/{}/ultraspan", uid);
                let control_file = format!("{}/change-video", base);
                let target_file = format!("{}/change-video-target", base);

                let target_monitor: Option<usize> = fs::read_to_string(&target_file)
                    .ok()
                    .and_then(|s| s.trim().parse().ok());
                let _ = fs::remove_file(&target_file);

                match fs::read_to_string(&control_file) {
                    Ok(raw) => {
                        let new_path = raw.trim().to_string();
                        if !new_path.is_empty() {
                            match reload_video_in_place(
                                &videos, monitors, &span, &new_path, mode, target_monitor,
                            ) {
                                Ok(()) => eprintln!("changed video to {} (target={:?})",
                                                    new_path, target_monitor),
                                Err(e) => eprintln!("change-video failed: {}", e),
                            }
                        }
                    }
                    Err(e) => eprintln!("change-video: cannot read: {}", e),
                }
            }
            Ok(sig) if sig == sig_rtmin_volume => {
                let vol = read_volume();
                if videos.is_empty() {
                    eprintln!("volume signal received but no videos");
                } else {
                    let mut ok = 0usize;
                    for v in &videos {
                        match set_mpv_property_int64(v.mpv, "volume", vol) {
                            Ok(()) => ok += 1,
                            Err(e) => eprintln!(
                                "volume set failed on monitor {}: {}",
                                v.monitor_index, e
                            ),
                        }
                    }
                    eprintln!(
                        "volume set to {}% on {}/{} video(s)",
                        vol, ok, videos.len()
                    );
                }
            }
            Ok(sig) if sig == sig_rtmin_audio => {
                let all_audio = read_all_audio();
                apply_audio_policy(&videos, all_audio);
            }
            Ok(SIGINT) | Ok(SIGTERM) => {
                eprintln!("stop requested (SIGINT/SIGTERM)");
                break;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("signal channel disconnected; exiting");
                break;
            }
        }

        let paused = pause_count > 0;
        if let Err(e) = tick(&conn, &videos, &atoms, &state_values, paused) {
            eprintln!("tick error (non-fatal): {}", e);
        }
    }

    // ---- Cleanup ----
    for v in &videos {
        unsafe {
            mpv_command_string(v.mpv, "quit\0".as_ptr() as *const c_char);
            mpv_terminate_destroy(v.mpv);
        }
    }
    let _ = fs::remove_file(pid_file);
    let _ = fs::remove_file(&wid_file);
    let _ = fs::remove_file(&mode_file);
    Ok(())
}

fn tick(
    conn: &impl Connection,
    videos: &[VideoWindow],
    atoms: &Atoms,
    state_values: &[u32; 4],
    paused: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let value = if paused { "yes" } else { "no" };
    let cv = std::ffi::CString::new(value)?;
    for v in videos {
        unsafe {
            check_mpv_error(mpv_set_property_string(
                v.mpv,
                "pause\0".as_ptr() as *const c_char,
                cv.as_ptr(),
            ))?;
        }
    }

    for v in videos {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            v.wid,
            atoms.state,
            AtomEnum::ATOM,
            state_values,
        );

        let (tx, ty, tw, th) = v.target;
        let _ = conn.configure_window(
            v.wid,
            &ConfigureWindowAux::new()
                .x(tx as i32)
                .y(ty as i32)
                .width(tw)
                .height(th),
        );
    }
    conn.flush()?;
    Ok(())
}

// ----------------------------------------------------------------------
// X11 window creation & placement
// ----------------------------------------------------------------------

struct Atoms {
    state:       u32,
    window_type: u32,
    desktop:     u32,
    below:       u32,
    sticky:      u32,
    skip_tb:     u32,
    skip_pg:     u32,
    moveresize:  u32,
    wm_prot:     u32,
    wm_del:      u32,
    motif:       u32,
}

impl Atoms {
    fn intern(conn: &impl Connection) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Atoms {
            state:       conn.intern_atom(false, b"_NET_WM_STATE\0")?.reply()?.atom,
            window_type: conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE\0")?.reply()?.atom,
            desktop:     conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP\0")?.reply()?.atom,
            below:       conn.intern_atom(false, b"_NET_WM_STATE_BELOW\0")?.reply()?.atom,
            sticky:      conn.intern_atom(false, b"_NET_WM_STATE_STICKY\0")?.reply()?.atom,
            skip_tb:     conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR\0")?.reply()?.atom,
            skip_pg:     conn.intern_atom(false, b"_NET_WM_STATE_SKIP_PAGER\0")?.reply()?.atom,
            moveresize:  conn.intern_atom(false, b"_NET_MOVERESIZE_WINDOW\0")?.reply()?.atom,
            wm_prot:     conn.intern_atom(false, b"WM_PROTOCOLS\0")?.reply()?.atom,
            wm_del:      conn.intern_atom(false, b"WM_DELETE_WINDOW\0")?.reply()?.atom,
            motif:       conn.intern_atom(false, b"_MOTIF_WM_HINTS\0")?.reply()?.atom,
        })
    }
}

fn create_and_place_window(
    conn: &impl Connection,
    root: u32,
    mon: &Monitor,
    atoms: &Atoms,
    state_values: &[u32; 4],
) -> Result<u32, Box<dyn std::error::Error>> {
    let window = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        mon.x, mon.y, mon.w, mon.h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(0)
            .event_mask(EventMask::default()),
    )?;

    conn.change_property32(PropMode::REPLACE, window, atoms.state, AtomEnum::ATOM, state_values)?;
    conn.change_property32(PropMode::REPLACE, window, atoms.wm_prot, AtomEnum::ATOM, &[atoms.wm_del])?;

    let motif: [u32; 5] = [2, 0, 0, 0, 0];
    conn.change_property32(PropMode::REPLACE, window, atoms.motif, AtomEnum::CARDINAL, &motif)?;

    // WM_CLASS — all three windows share the same class so Cinnamon's
    // window list can group them into a single icon.
    let mut wm_class: Vec<u8> = Vec::new();
    wm_class.extend_from_slice(b"lightning-bug");
    wm_class.push(0);
    wm_class.extend_from_slice(b"Lightning-bug");
    wm_class.push(0);
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        &wm_class,
    )?;

    let hints: [u32; 5] = [US_POSITION | US_SIZE,
        mon.x as u32, mon.y as u32, mon.w as u32, mon.h as u32];
    conn.change_property32(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::CARDINAL,
        &hints,
    )?;

    conn.map_window(window)?;
    conn.flush()?;
    thread::sleep(Duration::from_millis(150));

    let _ = conn.configure_window(window, &ConfigureWindowAux::new()
        .x(mon.x as i32)
        .y(mon.y as i32)
        .width(mon.w as u32)
        .height(mon.h as u32));
    conn.flush()?;
    thread::sleep(Duration::from_millis(80));

    let data: [u32; 5] = [
        GRAVITY_NW | MOVE_FLAGS,
        mon.x as u32, mon.y as u32, mon.w as u32, mon.h as u32,
    ];
    for _ in 0..3 {
        let ev = ClientMessageEvent::new(32, window, atoms.moveresize, data);
        let _ = conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        conn.flush()?;
        thread::sleep(Duration::from_millis(80));
    }

    let _ = conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .x(mon.x as i32)
            .y(mon.y as i32)
            .width(mon.w as u32)
            .height(mon.h as u32),
    );
    conn.flush()?;
    thread::sleep(Duration::from_millis(150));

    // Promote to DESKTOP type only after geometry has settled.
    conn.change_property32(PropMode::REPLACE, window, atoms.window_type, AtomEnum::ATOM, &[atoms.desktop])?;
    conn.flush()?;
    thread::sleep(Duration::from_millis(150));

    // Re-assert state after the type change — some WMs re-read properties
    // when window_type is modified and lose SKIP_TASKBAR/SKIP_PAGER.
    conn.change_property32(PropMode::REPLACE, window, atoms.state, AtomEnum::ATOM, state_values)?;
    conn.flush()?;

    Ok(window)
}

// ----------------------------------------------------------------------
// D-Bus watchers (screensaver + suspend)
// ----------------------------------------------------------------------
// These run in separate threads and send SIGUSR1/SIGUSR2 into the main
// signal channel. The main loop's pause refcount aggregates them with
// whatever the script sends, so fullscreen/screensaver/suspend pauses
// can overlap without one prematurely resuming the other.

fn spawn_dbus_watchers(cfg: &Config, tx: mpsc::Sender<i32>) {
    if !cfg.screensaver_pause && !cfg.suspend_pause {
        eprintln!("D-Bus watchers disabled by config");
        return;
    }

    if cfg.screensaver_pause {
        let tx = tx.clone();
        thread::spawn(move || {
            if let Err(e) = watch_screensaver(tx) {
                eprintln!("screensaver watcher exited: {}", e);
            }
        });
    }

    if cfg.suspend_pause {
        let tx = tx.clone();
        thread::spawn(move || {
            if let Err(e) = watch_suspend(tx) {
                eprintln!("suspend watcher exited: {}", e);
            }
        });
    }
}

fn watch_screensaver(tx: mpsc::Sender<i32>) -> Result<(), Box<dyn std::error::Error>> {
    let conn = ZbusConnection::session()?;
    let proxy = ZbusProxy::new(
        &conn,
        "org.cinnamon.ScreenSaver",
        "/org/cinnamon/ScreenSaver",
        "org.cinnamon.ScreenSaver",
    )?;
    let stream = proxy.receive_signal("ActiveChanged")?;
    eprintln!("screensaver watcher ready");
    for msg in stream {
        let active: bool = match msg.body().deserialize() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let sig = if active { SIGUSR1 } else { SIGUSR2 };
        eprintln!("screensaver {}", if active { "active" } else { "inactive" });
        if tx.send(sig).is_err() {
            break;
        }
    }
    Ok(())
}

fn watch_suspend(tx: mpsc::Sender<i32>) -> Result<(), Box<dyn std::error::Error>> {
    let conn = ZbusConnection::system()?;
    let proxy = ZbusProxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let stream = proxy.receive_signal("PrepareForSleep")?;
    eprintln!("suspend watcher ready");
    for msg in stream {
        let going_to_sleep: bool = match msg.body().deserialize() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let sig = if going_to_sleep { SIGUSR1 } else { SIGUSR2 };
        eprintln!("suspend {}", if going_to_sleep { "preparing" } else { "resumed" });
        if tx.send(sig).is_err() {
            break;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Click watcher
// ----------------------------------------------------------------------
// Managed windows get raised on click by the WM regardless of
// _NET_WM_STATE_BELOW. We open a second X11 connection, subscribe to
// ButtonPress on every wallpaper window, and immediately re-lower any
// window the WM raises. ~1ms latency, imperceptible to the user.
fn spawn_click_watcher(window_ids: Vec<u32>) -> Result<(), Box<dyn std::error::Error>> {
    if window_ids.is_empty() {
        return Ok(());
    }

    let (conn, _screen) = x11rb::connect(None)?;

    // Map from any watched X window (client or its WM frame) to the
    // client window id we should re-lower. Needed because the WM raises
    // the frame, not the client.
    let mut watcher_to_client: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::new();

    for &wid in &window_ids {
        // Client itself: catch ButtonPress (video surface clicks) and
        // ConfigureNotify (WM resizes/moves the client).
        conn.change_window_attributes(
            wid,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::BUTTON_PRESS | EventMask::STRUCTURE_NOTIFY),
        )?;
        watcher_to_client.insert(wid, wid);

        // Frame: the WM reparents our client into a frame window it owns.
        // Subscribing to StructureNotify on it gets us restack events
        // (title bar clicks, maximize, raise-from-elsewhere).
        if let Ok(tree) = conn.query_tree(wid)?.reply() {
            let parent = tree.parent;
            if parent != 0 && parent != tree.root {
                // Best-effort; if the WM refuses we fall back to client-only.
                let cookie = conn.change_window_attributes(
                    parent,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::STRUCTURE_NOTIFY),
                )?;
                if cookie.check().is_ok() {
                    watcher_to_client.insert(parent, wid);
                }
            }
        }
    }
    conn.flush()?;

    let watched = watcher_to_client.len();
    thread::spawn(move || {
        eprintln!("click watcher ready ({} window(s), {} watched id(s))",
                  window_ids.len(), watched);

        // Per-window debounce so a lower on one monitor doesn't suppress
        // a raise on another.
        let mut last_lower: std::collections::HashMap<u32, std::time::Instant> =
            std::collections::HashMap::new();

        loop {
            match conn.wait_for_event() {
                Ok(x11rb::protocol::Event::ButtonPress(ev)) => {
                    let wid = ev.event;

                    // Right-click (button 3) → spawn the popup menu
                    if ev.detail == 3 {
                        std::thread::spawn(|| {
                            let _ = std::process::Command::new("systemd-run")
                                .args(&["--user", "--no-block", "--quiet",
                                        "--collect",
                                        "ultraspan-gui", "--popup"])
                                .spawn();
                        });
                    }
                    // Re-lower on any click (existing behavior)
                    let _ = conn.configure_window(
                        wid,
                        &ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
                    );
                    let _ = conn.flush();
                    last_lower.insert(wid, std::time::Instant::now());
                }
                Ok(x11rb::protocol::Event::ConfigureNotify(ev)) => {
                    // ev.window is the actual window that got reconfigured
                    // (could be the frame). Map back to the client.
                    let target = watcher_to_client
                        .get(&ev.window)
                        .copied()
                        .unwrap_or(ev.window);

                    let now = std::time::Instant::now();
                    let recent = last_lower
                        .get(&target)
                        .map(|t| now.duration_since(*t) < Duration::from_millis(500))
                        .unwrap_or(false);
                    if !recent {
                        let _ = conn.configure_window(
                            target,
                            &ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
                        );
                        let _ = conn.flush();
                        last_lower.insert(target, now);
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    eprintln!("click watcher: connection closed");
                    break;
                }
            }
        }
    });

    Ok(())
}

// ----------------------------------------------------------------------
// mpv helpers
// ----------------------------------------------------------------------

fn apply_audio_policy(videos: &[VideoWindow], all_audio: bool) {
    for (i, v) in videos.iter().enumerate() {
        let aid = if all_audio || i == 0 { "auto" } else { "no" };
        if let Err(e) = set_mpv_property_string(v.mpv, "aid", aid) {
            eprintln!(
                "audio policy failed on monitor {} (non-fatal): {}",
                v.monitor_index, e
            );
        }
    }
    eprintln!(
        "audio policy: all_audio={} on {} instance(s)",
        all_audio, videos.len()
    );
}

fn configure_mpv(
    mpv: *mut mpv_handle,
    crop: Option<&Crop>,
    win_w: u16,
    win_h: u16,
    wid: u32,
    monitor_index: usize,
    cfg: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!mpv.is_null(), "mpv handle must be non-null");
    assert!(wid != 0, "window id must be non-zero");
    if let Some(c) = crop {
        assert!(c.w > 0 && c.h > 0, "crop dims must be positive");
    }

    set_mpv_option_string(mpv, "vo", &cfg.vo)?;
    set_mpv_option_string(mpv, "hwdec", &cfg.hwdec)?;
    set_mpv_option_string(mpv, "scale", &cfg.scale)?;
    set_mpv_option_string(mpv, "panscan", "1.0")?;
    set_mpv_option_string(mpv, "video-sync", "display-resample")?;
    set_mpv_option_string(mpv, "framedrop", &cfg.framedrop)?;
    set_mpv_option_string(mpv, "dscale", &cfg.scale)?;
    set_mpv_option_string(mpv, "cscale", &cfg.scale)?;
    set_mpv_option_string(mpv, "osc", "no")?;
    set_mpv_option_string(mpv, "input-default-bindings", "no")?;
    set_mpv_option_string(mpv, "cursor-autohide", "no")?;
    set_mpv_option_string(mpv, "input-vo-keyboard", "no")?;
    set_mpv_option_string(mpv, "input-cursor", "no")?;
    set_mpv_option_string(mpv, "pause", "yes")?;
    set_mpv_option_string(mpv, "stop-screensaver", "no")?;
    set_mpv_option_string(mpv, "loop-file", "inf")?;
    if cfg.start > 0 {
        set_mpv_option_string(mpv, "start", &cfg.start.to_string())?;
    }
    if cfg.log_file != "none" {
        set_mpv_option_string(mpv, "log-file", &cfg.log_file)?;
    }

    match crop {
        Some(c) => {
            // Crop the slice, then force-scale it to the monitor's exact dimensions
            let vf = format!("crop={}:{}:{}:{},scale={}:{}", c.w, c.h, c.x, c.y, win_w, win_h);
            set_mpv_option_string(mpv, "vf", &vf)?;
        }
        None => {
            set_mpv_option_string(mpv, "panscan", "1.0")?;
        }
    }

    unsafe { check_mpv_error(mpv_initialize(mpv))?; }
    set_mpv_property_int64(mpv, "wid", wid as i64)?;
     // Initial volume — applied to every mpv instance so span,
     // per-monitor, and --on modes all start at the configured level.
     // Best-effort: if audio can't init (sandbox blocks the pulse
     // socket etc), don't fail the whole daemon.
     let vol = read_volume();
     if let Err(e) = set_mpv_property_int64(mpv, "volume", vol) {
         eprintln!(
             "volume init failed on monitor {} (non-fatal): {}",
             monitor_index, e
         );
     }
     Ok(())
 }

fn load_video(mpv: *mut mpv_handle, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let cl = std::ffi::CString::new("loadfile")?;
    let cp = std::ffi::CString::new(path)?;
    let mut argv: Vec<*const c_char> = vec![cl.as_ptr(), cp.as_ptr(), std::ptr::null()];
    unsafe { check_mpv_error(mpv_command(mpv, argv.as_mut_ptr()))?; }
    Ok(())
}

fn set_mpv_option_string(
    m: *mut mpv_handle,
    n: &str,
    v: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let cn = std::ffi::CString::new(n)?;
    let cv = std::ffi::CString::new(v)?;
    unsafe {
        check_mpv_error(mpv_set_option_string(m, cn.as_ptr(), cv.as_ptr()))?;
    }
    Ok(())
}

fn set_mpv_property_int64(
    m: *mut mpv_handle,
    n: &str,
    v: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let cn = std::ffi::CString::new(n)?;
    unsafe {
        check_mpv_error(mpv_set_property(
            m,
            cn.as_ptr(),
            mpv_format_MPV_FORMAT_INT64,
            &v as *const i64 as *mut c_void,
        ))?;
    }
    Ok(())
}

fn set_mpv_property_string(
    m: *mut mpv_handle,
    n: &str,
    v: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let cn = std::ffi::CString::new(n)?;
    let cv = std::ffi::CString::new(v)?;
    unsafe {
        check_mpv_error(mpv_set_property_string(m, cn.as_ptr(), cv.as_ptr()))?;
    }
    Ok(())
}

fn check_mpv_error(code: c_int) -> Result<(), Box<dyn std::error::Error>> {
    if code < 0 {
        return Err(format!("mpv error {}", code).into());
    }
    Ok(())
}
// ----------------------------------------------------------------------
// Tests — Tier 2 (pure logic, no display, no mpv, no X11)
// ----------------------------------------------------------------------
//
// Run with: cargo test
// These are compiled ONLY for test builds (`#[cfg(test)]`) and never
// included in the release binary.
//
// Note: `compute_crop` has `is_portrait = false` hardcoded — the portrait
// branch is dead code (kept for future portrait video support). All
// compute_crop tests below exercise the landscape path only.

#[cfg(test)]
mod tests {
    use super::*;

    // ---- helpers ----

    fn mon(x: i16, y: i16, w: u16, h: u16) -> Monitor {
        Monitor { x, y, w, h }
    }

    fn span_of(mons: &[Monitor]) -> Span {
        Span::from(mons)
    }

    /// Path that always exists — the test binary itself.
    fn existing_path() -> String {
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    // --------------------------------------------------------------
    // Span::from
    // --------------------------------------------------------------

    #[test]
    fn span_single_monitor() {
        let mons = vec![mon(0, 0, 1920, 1080)];
        let s = span_of(&mons);
        assert_eq!(s.min_x, 0);
        assert_eq!(s.min_y, 0);
        assert_eq!(s.total_w, 1920);
        assert_eq!(s.total_h, 1080);
    }

    #[test]
    fn span_two_monitors_side_by_side() {
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);
        assert_eq!(s.total_w, 3840);
        assert_eq!(s.total_h, 1080);
    }

    #[test]
    fn span_offset_monitors_min_x_not_zero() {
        // Primary monitor not at origin — min_x should still be found
        let mons = vec![mon(100, 0, 1920, 1080), mon(2020, 0, 1920, 1080)];
        let s = span_of(&mons);
        assert_eq!(s.min_x, 100);
        assert_eq!(s.total_w, 3840);
    }

    #[test]
    fn span_user_actual_layout() {
        // User's real setup (post sort by x):
        //   [0] 2560x1440+0+1080
        //   [1] 1920x1080+640+0
        //   [2] 1920x1080+2560+1080
        let mons = vec![
            mon(0, 1080, 2560, 1440),
            mon(640, 0, 1920, 1080),
            mon(2560, 1080, 1920, 1080),
        ];
        let s = span_of(&mons);
        assert_eq!(s.min_x, 0);
        assert_eq!(s.min_y, 0);
        assert_eq!(s.total_w, 4480);   // max_x = 2560 + 1920
        assert_eq!(s.total_h, 2520);   // max_y = 1080 + 1440
    }

    #[test]
    fn span_empty_list() {
        let s = span_of(&[]);
        assert_eq!(s.total_w, 0);
        assert_eq!(s.total_h, 0);
    }

    // --------------------------------------------------------------
    // parse_monitor_line
    // --------------------------------------------------------------

    #[test]
    fn parse_first_monitor_line() {
        // xrandr typical line
        let line = " 0: +*DisplayPort-0 2560/597x1440/336+0+1080  DisplayPort-0";
        let m = parse_monitor_line(line).expect("should parse");
        assert_eq!(m.x, 0);
        assert_eq!(m.y, 1080);
        assert_eq!(m.w, 2560);
        assert_eq!(m.h, 1440);
    }

    #[test]
    fn parse_second_monitor_line() {
        let line = " 1: +DisplayPort-1 1920/527x1080/296+640+0  DisplayPort-1";
        let m = parse_monitor_line(line).expect("should parse");
        assert_eq!(m.x, 640);
        assert_eq!(m.y, 0);
        assert_eq!(m.w, 1920);
        assert_eq!(m.h, 1080);
    }

    #[test]
    fn parse_rejects_header_line() {
        assert!(parse_monitor_line("Monitors: 3").is_none());
    }

    #[test]
    fn parse_rejects_too_few_tokens() {
        assert!(parse_monitor_line(" 0: DisplayPort-0").is_none());
    }

    #[test]
    fn parse_rejects_no_plus_offsets() {
        // Geometry token must have '+' for x/y offsets
        assert!(parse_monitor_line(" 0: +*DisplayPort-0 2560x1440  DisplayPort-0").is_none());
    }

    #[test]
    fn parse_rejects_non_numeric() {
        let line = " 0: +DisplayPort-0 foo/barxbaz/qux+not+numbers  DP";
        assert!(parse_monitor_line(line).is_none());
    }

    // --------------------------------------------------------------
    // compute_crop — landscape path
    // --------------------------------------------------------------

    #[test]
    fn crop_single_monitor_matches_video_1to1() {
        let mons = vec![mon(0, 0, 1920, 1080)];
        let s = span_of(&mons);
        let c = compute_crop(&mons[0], &s, 1920, 1080).unwrap();
        assert_eq!(c, Crop { x: 0, y: 0, w: 1920, h: 1080 });
    }

    #[test]
    fn crop_two_monitors_side_by_side_1to1() {
        // Span 3840x1080 matches video 3840x1080 — each monitor gets
        // the exact half it sits over
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);

        let c0 = compute_crop(&mons[0], &s, 3840, 1080).unwrap();
        assert_eq!(c0, Crop { x: 0, y: 0, w: 1920, h: 1080 });

        let c1 = compute_crop(&mons[1], &s, 3840, 1080).unwrap();
        assert_eq!(c1, Crop { x: 1920, y: 0, w: 1920, h: 1080 });
    }

    #[test]
    fn crop_two_monitors_video_smaller_than_span() {
        // Video is 1920x1080 — half the span width. Each monitor gets
        // half of the video (scaled), full height
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);

        let c0 = compute_crop(&mons[0], &s, 1920, 1080).unwrap();
        assert_eq!(c0.x, 0);
        assert_eq!(c0.w, 960);   // 1920 * (1920/3840)
        assert_eq!(c0.h, 1080);  // full height

        let c1 = compute_crop(&mons[1], &s, 1920, 1080).unwrap();
        assert_eq!(c1.x, 960);
        assert_eq!(c1.w, 960);
    }

    #[test]
    fn crop_user_actual_3mon_layout_middle_monitor() {
        // The user's real mixed-dimension setup:
        //   [0] 2560x1440+0+1080    left-bottom
        //   [1] 1920x1080+640+0     middle-top
        //   [2] 1920x1080+2560+1080 right-bottom
        // Video 4480x2520 matches span 1:1
        let mons = vec![
            mon(0, 1080, 2560, 1440),
            mon(640, 0, 1920, 1080),
            mon(2560, 1080, 1920, 1080),
        ];
        let s = span_of(&mons);

        // Middle-top monitor: crop starts at (640, 0), size 1920x1080
        let c = compute_crop(&mons[1], &s, 4480, 2520).unwrap();
        assert_eq!(c, Crop { x: 640, y: 0, w: 1920, h: 1080 });
    }

    #[test]
    fn crop_rejects_video_too_small_for_span() {
        // 10 monitors spanning 19200 wide; video only 100 wide
        // Crop width per monitor = 1920/19200 * 100 = 10 → below 16 (MIN_CROP_DIMENSION)
        let mons: Vec<Monitor> = (0..10).map(|i| mon(i * 1920, 0, 1920, 1080)).collect();
        let s = span_of(&mons);
        let r = compute_crop(&mons[0], &s, 100, 1080);
        assert!(r.is_err(), "expected error for crop too small, got {:?}", r);
    }

    // --------------------------------------------------------------
    // build_plan
    // --------------------------------------------------------------

    #[test]
    fn build_plan_span_produces_one_window_per_monitor() {
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);
        let src = VideoSource::Span {
            path: "/tmp/a.mp4".to_string(),
            vw: 3840,
            vh: 1080,
        };
        let plan = build_plan(&src, &mons, &s).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].monitor_index, 0);
        assert_eq!(plan[1].monitor_index, 1);
        assert!(plan[0].crop.is_some());
        assert!(plan[1].crop.is_some());
        assert_eq!(plan[0].video_path, "/tmp/a.mp4");
        assert_eq!(plan[1].video_path, "/tmp/a.mp4");
    }

    #[test]
    fn build_plan_per_monitor_matches_count() {
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);
        let src = VideoSource::PerMonitor {
            paths: vec!["/tmp/a.mp4".to_string(), "/tmp/b.mp4".to_string()],
        };
        let plan = build_plan(&src, &mons, &s).unwrap();
        assert_eq!(plan.len(), 2);
        assert!(plan[0].crop.is_none());    // per-monitor has no crop
        assert!(plan[1].crop.is_none());
        assert_eq!(plan[0].video_path, "/tmp/a.mp4");
        assert_eq!(plan[1].video_path, "/tmp/b.mp4");
    }

    #[test]
    fn build_plan_per_monitor_count_mismatch_errors() {
        let mons = vec![
            mon(0, 0, 1920, 1080),
            mon(1920, 0, 1920, 1080),
            mon(3840, 0, 1920, 1080),
        ];
        let s = span_of(&mons);
        // Only 1 path for 3 monitors → error
        let src = VideoSource::PerMonitor {
            paths: vec!["/tmp/a.mp4".to_string()],
        };
        assert!(build_plan(&src, &mons, &s).is_err());
    }

    #[test]
    fn build_plan_on_sorts_by_monitor_index() {
        let mons = vec![
            mon(0, 0, 1920, 1080),
            mon(1920, 0, 1920, 1080),
            mon(3840, 0, 1920, 1080),
        ];
        let s = span_of(&mons);
        // Input deliberately out of order
        let src = VideoSource::On(vec![
            (2, "/tmp/c.mp4".to_string()),
            (0, "/tmp/a.mp4".to_string()),
        ]);
        let plan = build_plan(&src, &mons, &s).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].monitor_index, 0);
        assert_eq!(plan[0].video_path, "/tmp/a.mp4");
        assert_eq!(plan[1].monitor_index, 2);
        assert_eq!(plan[1].video_path, "/tmp/c.mp4");
    }

    #[test]
    fn build_plan_on_rejects_duplicate_index() {
        let mons = vec![mon(0, 0, 1920, 1080), mon(1920, 0, 1920, 1080)];
        let s = span_of(&mons);
        let src = VideoSource::On(vec![
            (0, "/tmp/a.mp4".to_string()),
            (0, "/tmp/b.mp4".to_string()),   // duplicate index 0
        ]);
        assert!(build_plan(&src, &mons, &s).is_err());
    }

    // --------------------------------------------------------------
    // validate_plan
    // --------------------------------------------------------------

    #[test]
    fn validate_plan_rejects_out_of_range_monitor() {
        let mons = vec![mon(0, 0, 1920, 1080)];
        let plan = vec![WindowPlan {
            monitor_index: 5,       // only 1 monitor exists
            video_path: existing_path(),
            crop: None,
        }];
        assert!(validate_plan(&plan, &mons).is_err());
    }

    #[test]
    fn validate_plan_rejects_missing_video() {
        let mons = vec![mon(0, 0, 1920, 1080)];
        let plan = vec![WindowPlan {
            monitor_index: 0,
            video_path: "/nonexistent/path/to/video.mp4".to_string(),
            crop: None,
        }];
        assert!(validate_plan(&plan, &mons).is_err());
    }

    #[test]
    fn validate_plan_accepts_valid() {
        let mons = vec![mon(0, 0, 1920, 1080)];
        let plan = vec![WindowPlan {
            monitor_index: 0,
            video_path: existing_path(),
            crop: None,
        }];
        assert!(validate_plan(&plan, &mons).is_ok());
    }
}
