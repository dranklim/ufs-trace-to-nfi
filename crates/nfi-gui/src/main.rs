use std::fs::{self, File};
use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use nfi_core::config::SimConfig;
use nfi_core::export::csv_exporter::CsvExporter;
use nfi_core::export::split_csv_exporter::SplitCsvExporter;
use nfi_core::export::{NullExporter, PreviewTeeExporter};
use nfi_core::flow_control::{TimelineSpan, TimingCorner};
use nfi_core::nfi::cmd_gen::NfiCommand;
use nfi_core::run_pipeline_with_progress_and_timeline;
use nfi_core::segment::{parse_manual_ranges_str, SplitMode, TimeUnit};
use nfi_core::stats::SimStats;
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const INDEX_HTML: &str = include_str!("../assets/index.html");

#[derive(Debug, Parser)]
#[command(
    name = "nfi-gui",
    version,
    about = "UFS Host-to-NFI local interactive web dashboard (single-binary Rust GUI)"
)]
struct Cli {
    /// Host interface to bind (localhost recommended)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Preferred port (auto-increments if occupied)
    #[arg(short, long, default_value_t = 7878)]
    port: u16,

    /// Project root containing profiles/ and samples/
    #[arg(short, long)]
    root: Option<PathBuf>,

    /// Do not automatically open the browser
    #[arg(long)]
    no_open: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
enum JobPhase {
    Idle,
    Running,
    Done,
    Error,
}

#[derive(Debug, Clone, Serialize)]
struct JobState {
    job_id: u64,
    phase: JobPhase,
    host_events: u64,
    nfi_cmds: u64,
    bytes_read: u64,
    total_bytes: Option<u64>,
    progress_pct: Option<f64>,
    elapsed_ms: f64,
    mode: String,
    input_label: String,
    output_csv_path: Option<String>,
    segment_csv_files: Vec<String>,
    stats_json_path: Option<String>,
    error_message: Option<String>,
    stats: Option<SimStats>,
    preview_cmds: Vec<NfiCommand>,
    fc_timeline: Vec<TimelineSpan>,
}

impl Default for JobState {
    fn default() -> Self {
        Self {
            job_id: 0,
            phase: JobPhase::Idle,
            host_events: 0,
            nfi_cmds: 0,
            bytes_read: 0,
            total_bytes: None,
            progress_pct: None,
            elapsed_ms: 0.0,
            mode: "csv".into(),
            input_label: String::new(),
            output_csv_path: None,
            segment_csv_files: Vec::new(),
            stats_json_path: None,
            error_message: None,
            stats: None,
            preview_cmds: Vec::new(),
            fc_timeline: Vec::new(),
        }
    }
}

struct AppState {
    root_dir: PathBuf,
    job: Mutex<JobState>,
}

#[derive(Debug, Serialize)]
struct ProfileEntry {
    filename: String,
    path: String,
    toml_raw: String,
    config: Option<SimConfig>,
    parse_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct SampleEntry {
    filename: String,
    path: String,
    size_bytes: u64,
}

#[derive(Debug, Serialize)]
struct WorkspaceBootstrap {
    root_dir: String,
    profiles: Vec<ProfileEntry>,
    samples: Vec<SampleEntry>,
}

#[derive(Debug, Deserialize)]
struct SaveProfileReq {
    filename: String,
    toml_raw: String,
}

#[derive(Debug, Deserialize)]
struct ValidateProfileReq {
    toml_raw: String,
}

#[derive(Debug, Deserialize)]
struct PickFileReq {
    kind: String, // "input" | "output_csv" | "output_stats"
}

#[derive(Debug, Deserialize)]
struct RunJobReq {
    profile_toml: String,
    #[serde(default)]
    trace_path: Option<String>,
    #[serde(default)]
    trace_inline: Option<String>,
    #[serde(default)]
    trace_filename: Option<String>,
    #[serde(default = "default_mode")]
    mode: String, // "csv" | "stats_only"
    #[serde(default)]
    output_csv_path: Option<String>,
    #[serde(default)]
    stats_json_path: Option<String>,
    #[serde(default = "default_preview_limit")]
    preview_limit: usize,
    #[serde(default)]
    split_mode: Option<String>,
    #[serde(default)]
    time_unit: Option<String>,
    #[serde(default)]
    idle_gap_ms: Option<f64>,
    #[serde(default)]
    manual_ranges: Option<String>,
    #[serde(default)]
    split_csv_files: Option<bool>,
    #[serde(default)]
    enable_partial_read: Option<bool>,
    #[serde(default)]
    enable_cache_program: Option<bool>,
    #[serde(default)]
    fc_enabled: Option<bool>,
    #[serde(default)]
    fc_array_timing_blocks_issue: Option<bool>,
    #[serde(default)]
    fc_max_global_cmds: Option<usize>,
    #[serde(default)]
    fc_max_die_channel_depth: Option<usize>,
    #[serde(default)]
    fc_max_die_cmds: Option<usize>,
    #[serde(default)]
    fc_bypass_blocked_die: Option<bool>,
    #[serde(default)]
    fc_use_send_time: Option<bool>,
    #[serde(default)]
    fc_timing_corner: Option<String>,
    #[serde(default)]
    fc_t_r_typ_us: Option<f64>,
    #[serde(default)]
    fc_t_r_max_us: Option<f64>,
    #[serde(default)]
    fc_t_r_partial_typ_us: Option<f64>,
    #[serde(default)]
    fc_t_r_partial_max_us: Option<f64>,
    #[serde(default)]
    fc_t_prog_typ_us: Option<f64>,
    #[serde(default)]
    fc_t_prog_max_us: Option<f64>,
    #[serde(default)]
    fc_t_cbsy_typ_us: Option<f64>,
    #[serde(default)]
    fc_t_cbsy_max_us: Option<f64>,
    #[serde(default)]
    fc_t_bers_typ_us: Option<f64>,
    #[serde(default)]
    fc_t_bers_max_us: Option<f64>,
    #[serde(default)]
    fc_bus_xfer_read_us: Option<f64>,
    #[serde(default)]
    fc_bus_xfer_prog_us: Option<f64>,
    #[serde(default)]
    fc_bus_xfer_erase_us: Option<f64>,
}

fn default_mode() -> String {
    "csv".into()
}

fn default_preview_limit() -> usize {
    1000
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root_dir = resolve_root_dir(cli.root)?;

    let (server, bound_port) = bind_server(&cli.host, cli.port)?;
    let url = format!("http://{}:{}", cli.host, bound_port);
    println!("UFS Host-to-NFI GUI running at {url}");
    println!("Workspace root: {}", root_dir.display());
    println!("Press Ctrl+C to stop.");

    if !cli.no_open {
        let _ = open_browser(&url);
    }

    let state = Arc::new(AppState {
        root_dir,
        job: Mutex::new(JobState::default()),
    });

    for request in server.incoming_requests() {
        let state_ref = Arc::clone(&state);
        thread::spawn(move || {
            handle_request(request, state_ref);
        });
    }

    Ok(())
}

fn resolve_root_dir(override_root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(r) = override_root {
        return Ok(r);
    }
    let cwd = std::env::current_dir()?;
    if cwd.join("profiles").is_dir() {
        return Ok(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            if anc.join("profiles").is_dir() {
                return Ok(anc.to_path_buf());
            }
        }
    }
    Ok(cwd)
}

fn bind_server(host: &str, start_port: u16) -> Result<(Server, u16)> {
    for offset in 0..25u16 {
        let port = start_port.saturating_add(offset);
        let addr = format!("{host}:{port}");
        if let Ok(server) = Server::http(&addr) {
            return Ok((server, port));
        }
    }
    anyhow::bail!("could not bind any port in range {start_port}..{}", start_port + 24)
}

fn open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
    }
    Ok(())
}

fn handle_request(mut req: Request, state: Arc<AppState>) {
    let raw_url = req.url().to_string();
    let (url, query) = match raw_url.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_url, String::new()),
    };
    let method = req.method().clone();

    match (method, url.as_str()) {
        (Method::Get, "/") | (Method::Get, "/index.html") => {
            let resp = Response::from_string(INDEX_HTML)
                .with_header(content_type("text/html; charset=utf-8"));
            let _ = req.respond(resp);
        }
        (Method::Get, "/api/workspace") => {
            let boot = build_workspace_bootstrap(&state.root_dir);
            respond_json(req, 200, &boot);
        }
        (Method::Get, "/api/status") => {
            let snapshot = state.job.lock().unwrap().clone();
            respond_json(req, 200, &snapshot);
        }
        (Method::Post, "/api/profiles/validate") => {
            match read_json::<ValidateProfileReq>(&mut req) {
                Ok(body) => match SimConfig::from_toml_str(&body.toml_raw) {
                    Ok(cfg) => {
                        let total_wls = cfg.default_total_wls().unwrap_or(0);
                        respond_json(
                            req,
                            200,
                            &serde_json::json!({ "ok": true, "config": cfg, "total_wls": total_wls }),
                        );
                    }
                    Err(e) => respond_json(
                        req,
                        400,
                        &serde_json::json!({ "ok": false, "error": e.to_string() }),
                    ),
                },
                Err(e) => respond_error(req, 400, &e.to_string()),
            }
        }
        (Method::Post, "/api/profiles/save") => match read_json::<SaveProfileReq>(&mut req) {
            Ok(body) => match save_profile(&state.root_dir, &body) {
                Ok(saved_path) => respond_json(
                    req,
                    200,
                    &serde_json::json!({ "ok": true, "path": saved_path.display().to_string() }),
                ),
                Err(e) => respond_error(req, 400, &e.to_string()),
            },
            Err(e) => respond_error(req, 400, &e.to_string()),
        },
        (Method::Post, "/api/pick-file") => match read_json::<PickFileReq>(&mut req) {
            Ok(body) => match pick_native_file(&body.kind) {
                Ok(Some(path)) => respond_json(
                    req,
                    200,
                    &serde_json::json!({ "ok": true, "path": path }),
                ),
                Ok(None) => respond_json(
                    req,
                    200,
                    &serde_json::json!({ "ok": false, "canceled": true }),
                ),
                Err(e) => respond_error(req, 500, &e.to_string()),
            },
            Err(e) => respond_error(req, 400, &e.to_string()),
        },
        (Method::Post, "/api/run") => match read_json::<RunJobReq>(&mut req) {
            Ok(body) => match start_simulation_job(Arc::clone(&state), body) {
                Ok(job_id) => respond_json(
                    req,
                    200,
                    &serde_json::json!({ "ok": true, "job_id": job_id }),
                ),
                Err(e) => respond_error(req, 400, &e.to_string()),
            },
            Err(e) => respond_error(req, 400, &e.to_string()),
        },
        (Method::Get, "/api/download/stats") => {
            let (stats_opt, dl_name) = {
                let guard = state.job.lock().unwrap();
                let name = derive_stats_download_name(
                    guard.stats_json_path.as_deref(),
                    &guard.input_label,
                );
                (guard.stats.clone(), name)
            };
            match stats_opt {
                Some(stats) => match stats.to_json_pretty() {
                    Ok(json) => {
                        let resp = Response::from_string(json)
                            .with_header(content_type("application/json; charset=utf-8"))
                            .with_header(header(
                                "Content-Disposition",
                                &format!("attachment; filename=\"{dl_name}\""),
                            ));
                        let _ = req.respond(resp);
                    }
                    Err(e) => respond_error(req, 500, &e.to_string()),
                },
                None => respond_error(req, 404, "no completed simulation stats yet"),
            }
        }
        (Method::Get, "/api/download/csv") => {
            let csv_path_opt = state.job.lock().unwrap().output_csv_path.clone();
            match csv_path_opt {
                Some(path) => match File::open(&path) {
                    Ok(file) => {
                        let fname = Path::new(&path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("nfi_cmds.csv");
                        let resp = Response::from_file(file)
                            .with_header(content_type("text/csv; charset=utf-8"))
                            .with_header(header(
                                "Content-Disposition",
                                &format!("attachment; filename=\"{fname}\""),
                            ));
                        let _ = req.respond(resp);
                    }
                    Err(e) => respond_error(req, 404, &format!("cannot open CSV '{path}': {e}")),
                },
                None => respond_error(req, 404, "no CSV output generated in last run"),
            }
        }
        (Method::Get, "/api/download/segment") => {
            let seg_id_opt = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("id="))
                .and_then(|v| v.parse::<usize>().ok());
            let Some(seg_id) = seg_id_opt else {
                respond_error(req, 400, "missing or invalid query parameter 'id'");
                return;
            };
            let suffix = format!("_seg_{seg_id:03}.");
            let path_opt = state
                .job
                .lock()
                .unwrap()
                .segment_csv_files
                .iter()
                .find(|p| p.contains(&suffix))
                .cloned();
            match path_opt {
                Some(path) => match File::open(&path) {
                    Ok(file) => {
                        let fname = Path::new(&path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("segment.csv");
                        let resp = Response::from_file(file)
                            .with_header(content_type("text/csv; charset=utf-8"))
                            .with_header(header(
                                "Content-Disposition",
                                &format!("attachment; filename=\"{fname}\""),
                            ));
                        let _ = req.respond(resp);
                    }
                    Err(e) => respond_error(req, 404, &format!("cannot open segment CSV '{path}': {e}")),
                },
                None => respond_error(req, 404, &format!("segment CSV for id={seg_id} not found")),
            }
        }
        _ => respond_error(req, 404, "not found"),
    }
}

fn build_workspace_bootstrap(root_dir: &Path) -> WorkspaceBootstrap {
    let mut profiles = Vec::new();
    let prof_dir = root_dir.join("profiles");
    if let Ok(entries) = fs::read_dir(&prof_dir) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        files.sort();
        for p in files {
            if let Ok(raw) = fs::read_to_string(&p) {
                let (config, parse_error) = match SimConfig::from_toml_str(&raw) {
                    Ok(c) => (Some(c), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                profiles.push(ProfileEntry {
                    filename: p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("profile.toml")
                        .to_string(),
                    path: p.display().to_string(),
                    toml_raw: raw,
                    config,
                    parse_error,
                });
            }
        }
    }

    let mut samples = Vec::new();
    let sample_dir = root_dir.join("samples");
    if let Ok(entries) = fs::read_dir(&sample_dir) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.is_file()
                    && !is_generated_output_name(
                        p.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                    )
            })
            .collect();
        files.sort();
        for p in files {
            let size_bytes = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            samples.push(SampleEntry {
                filename: p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sample")
                    .to_string(),
                path: p.display().to_string(),
                size_bytes,
            });
        }
    }

    WorkspaceBootstrap {
        root_dir: root_dir.display().to_string(),
        profiles,
        samples,
    }
}

fn save_profile(root_dir: &Path, req: &SaveProfileReq) -> Result<PathBuf> {
    // Validate TOML before writing to disk
    SimConfig::from_toml_str(&req.toml_raw).context("TOML profile validation failed")?;

    let stem = req
        .filename
        .trim()
        .strip_suffix(".toml")
        .unwrap_or(req.filename.trim());
    if stem.is_empty()
        || !stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        anyhow::bail!("profile filename must use only letters, digits, '_' or '-'");
    }

    let prof_dir = root_dir.join("profiles");
    fs::create_dir_all(&prof_dir)?;
    let target = prof_dir.join(format!("{stem}.toml"));
    fs::write(&target, &req.toml_raw)?;
    Ok(target)
}

#[cfg(any(target_os = "macos", test))]
fn parse_picked_path(raw: &str) -> Option<String> {
    const SENTINEL: &str = "@@NFI_PATH@@";
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed.strip_prefix(SENTINEL).map(str::trim)
        })
        .rfind(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn pick_native_file(kind: &str) -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        let script = match kind {
            "output_csv" => {
                r#"activate
try
  return "@@NFI_PATH@@" & POSIX path of (choose file name with prompt "Choose output NFI CSV path" default name "out_nfi_cmds.csv")
end try"#
            }
            "output_stats" => {
                r#"activate
try
  return "@@NFI_PATH@@" & POSIX path of (choose file name with prompt "Choose output stats JSON path" default name "out_stats.json")
end try"#
            }
            _ => {
                r#"activate
try
  return "@@NFI_PATH@@" & POSIX path of (choose file with prompt "Select UFS Host Trace (CSV/TXT)")
end try"#
            }
        };
        let out = Command::new("osascript").args(["-e", script]).output()?;
        if out.status.success() {
            Ok(parse_picked_path(&String::from_utf8_lossy(&out.stdout)))
        } else {
            Ok(None)
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = std::env::temp_dir().join(format!(
            "nfi_pick_{}_{}.tmp",
            std::process::id(),
            nanos
        ));

        let dialog_setup = match kind {
            "output_csv" => {
                "$d = New-Object System.Windows.Forms.SaveFileDialog; $d.Title = 'Choose output NFI CSV path'; $d.Filter = 'CSV files (*.csv)|*.csv|All files (*.*)|*.*'; $d.FileName = 'out_nfi_cmds.csv';"
            }
            "output_stats" => {
                "$d = New-Object System.Windows.Forms.SaveFileDialog; $d.Title = 'Choose output stats JSON path'; $d.Filter = 'JSON files (*.json)|*.json|All files (*.*)|*.*'; $d.FileName = 'out_stats.json';"
            }
            _ => {
                "$d = New-Object System.Windows.Forms.OpenFileDialog; $d.Title = 'Select UFS Host Trace (CSV/TXT)'; $d.Filter = 'Trace files (*.csv;*.txt;*.log)|*.csv;*.txt;*.log|All files (*.*)|*.*';"
            }
        };

        // Use a hidden TopMost owner Form so the dialog always opens IN FRONT of the browser,
        // and write the selected path to a UTF-8 temp file so stdout warnings (e.g. "[WARNING] Ignore caches")
        // can never corrupt the returned file path.
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
             [System.Windows.Forms.Application]::EnableVisualStyles(); \
             $owner = New-Object System.Windows.Forms.Form; \
             $owner.TopMost = $true; \
             $owner.StartPosition = 'CenterScreen'; \
             $owner.FormBorderStyle = 'None'; \
             $owner.Size = New-Object System.Drawing.Size(1,1); \
             $owner.Opacity = 0; \
             $owner.ShowInTaskbar = $false; \
             $owner.Show(); $owner.BringToFront(); $owner.Activate(); \
             {dialog_setup} \
             try {{ \
               if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) {{ \
                 [System.IO.File]::WriteAllText($env:NFI_PICK_OUT, $d.FileName, [System.Text.UTF8Encoding]::new($false)); \
               }} \
             }} finally {{ \
               $d.Dispose(); $owner.Close(); $owner.Dispose(); \
             }}"
        );

        let out = Command::new("powershell")
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
            .env("NFI_PICK_OUT", &tmp_path)
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        let result = match out {
            Ok(o) if o.status.success() => match fs::read_to_string(&tmp_path) {
                Ok(content) => {
                    let trimmed = content.trim().trim_start_matches('\u{feff}').to_string();
                    if trimmed.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(trimmed))
                    }
                }
                Err(_) => Ok(None),
            },
            Ok(o) => {
                // Fallback: if temp file wasn't written and stdout had anything unexpected, treat as cancel/error
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if stderr.is_empty() {
                    Ok(None)
                } else {
                    Err(anyhow::anyhow!("file dialog failed: {stderr}"))
                }
            }
            Err(e) => Err(e.into()),
        };

        let _ = fs::remove_file(&tmp_path);
        result
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = kind;
        anyhow::bail!("native file picker is currently implemented for macOS and Windows; please enter the file path directly")
    }
}

fn start_simulation_job(state: Arc<AppState>, req: RunJobReq) -> Result<u64> {
    let mut cfg = SimConfig::from_toml_str(&req.profile_toml)
        .context("invalid TOML profile configuration")?;

    let mut seg_overridden = false;
    if let Some(ref m) = req.split_mode {
        cfg.trace.segmentation.mode = match m.trim().to_ascii_lowercase().as_str() {
            "none" | "" => SplitMode::None,
            "idle_gap" | "idle-gap" => SplitMode::IdleGap,
            "manual_ranges" | "manual-ranges" => SplitMode::ManualRanges,
            other => anyhow::bail!("unsupported split_mode: {other}"),
        };
        seg_overridden = true;
    }
    if let Some(ref u) = req.time_unit {
        cfg.trace.segmentation.time_unit = match u.trim().to_ascii_lowercase().as_str() {
            "s" | "sec" | "second" | "seconds" => TimeUnit::Seconds,
            "ms" | "msec" | "millisecond" | "milliseconds" => TimeUnit::Milliseconds,
            "us" | "usec" | "microsecond" | "microseconds" => TimeUnit::Microseconds,
            "ns" | "nsec" | "nanosecond" | "nanoseconds" => TimeUnit::Nanoseconds,
            other => anyhow::bail!("unsupported time_unit: {other}"),
        };
        seg_overridden = true;
    }
    if let Some(gap) = req.idle_gap_ms {
        cfg.trace.segmentation.idle_gap_ms = gap;
        seg_overridden = true;
    }
    if let Some(ref raw_ranges) = req.manual_ranges {
        let trimmed = raw_ranges.trim();
        if !trimmed.is_empty() || cfg.trace.segmentation.mode == SplitMode::ManualRanges {
            cfg.trace.segmentation.manual_ranges =
                parse_manual_ranges_str(trimmed).context("invalid manual_ranges format")?;
            seg_overridden = true;
        }
    }
    if let Some(split_csv) = req.split_csv_files {
        cfg.trace.segmentation.split_csv_files = split_csv;
        seg_overridden = true;
    }
    if seg_overridden {
        cfg.trace
            .segmentation
            .validate()
            .context("invalid segmentation configuration")?;
    }

    if let Some(en) = req.enable_partial_read {
        cfg.ftl.enable_partial_read = en;
    }
    if let Some(en) = req.enable_cache_program {
        cfg.ftl.enable_cache_program = en;
    }

    let mut fc_overridden = false;
    if let Some(en) = req.fc_enabled {
        cfg.nfi.flow_control.enabled = en;
        fc_overridden = true;
    }
    if let Some(blk) = req.fc_array_timing_blocks_issue {
        cfg.nfi.flow_control.array_timing_blocks_issue = blk;
        fc_overridden = true;
    }
    if let Some(cap) = req.fc_max_global_cmds {
        cfg.nfi.flow_control.max_global_cmds = cap;
        fc_overridden = true;
    }
    if let Some(depth) = req.fc_max_die_channel_depth {
        cfg.nfi.flow_control.max_die_channel_depth = depth;
        fc_overridden = true;
    }
    if let Some(cap) = req.fc_max_die_cmds {
        cfg.nfi.flow_control.max_die_cmds = cap;
        fc_overridden = true;
    }
    if let Some(bp) = req.fc_bypass_blocked_die {
        cfg.nfi.flow_control.bypass_blocked_die = bp;
        fc_overridden = true;
    }
    if let Some(ust) = req.fc_use_send_time {
        cfg.nfi.flow_control.use_send_time = ust;
        fc_overridden = true;
    }
    if let Some(ref corner) = req.fc_timing_corner {
        cfg.nfi.flow_control.timing_corner = match corner.trim().to_ascii_lowercase().as_str() {
            "typical" | "typ" | "" => TimingCorner::Typical,
            "max" | "worst" => TimingCorner::Max,
            other => anyhow::bail!("unsupported fc_timing_corner: {other}"),
        };
        fc_overridden = true;
    }
    for (opt, target) in [
        (req.fc_t_r_typ_us, &mut cfg.nfi.flow_control.t_r_typ_us),
        (req.fc_t_r_max_us, &mut cfg.nfi.flow_control.t_r_max_us),
        (req.fc_t_r_partial_typ_us, &mut cfg.nfi.flow_control.t_r_partial_typ_us),
        (req.fc_t_r_partial_max_us, &mut cfg.nfi.flow_control.t_r_partial_max_us),
        (req.fc_t_prog_typ_us, &mut cfg.nfi.flow_control.t_prog_typ_us),
        (req.fc_t_prog_max_us, &mut cfg.nfi.flow_control.t_prog_max_us),
        (req.fc_t_cbsy_typ_us, &mut cfg.nfi.flow_control.t_cbsy_typ_us),
        (req.fc_t_cbsy_max_us, &mut cfg.nfi.flow_control.t_cbsy_max_us),
        (req.fc_t_bers_typ_us, &mut cfg.nfi.flow_control.t_bers_typ_us),
        (req.fc_t_bers_max_us, &mut cfg.nfi.flow_control.t_bers_max_us),
        (req.fc_bus_xfer_read_us, &mut cfg.nfi.flow_control.bus_xfer_read_us),
        (req.fc_bus_xfer_prog_us, &mut cfg.nfi.flow_control.bus_xfer_prog_us),
        (req.fc_bus_xfer_erase_us, &mut cfg.nfi.flow_control.bus_xfer_erase_us),
    ] {
        if let Some(v) = opt {
            *target = v;
            fc_overridden = true;
        }
    }
    if fc_overridden {
        cfg.nfi
            .flow_control
            .validate()
            .context("invalid flow control configuration")?;
    }

    let is_stats_only = req.mode == "stats_only";
    let trace_path = req
        .trace_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    if trace_path.is_none() && req.trace_inline.is_none() {
        anyhow::bail!("please select a local Trace file path or upload a Trace file");
    }
    if let Some(ref p) = trace_path {
        if !p.is_file() {
            anyhow::bail!("trace file not found: {}", p.display());
        }
    }

    let output_csv_path = if is_stats_only {
        None
    } else {
        let p = req
            .output_csv_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if let Some(ref tp) = trace_path {
                    derive_output_path(tp, "_nfi_cmds.csv")
                } else if let Some(ref name) = req.trace_filename {
                    let stem = extract_file_stem(name);
                    state
                        .root_dir
                        .join("samples")
                        .join(format!("{stem}_nfi_cmds.csv"))
                } else {
                    state.root_dir.join("samples/out_nfi_cmds.csv")
                }
            });
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        Some(p)
    };

    let stats_json_path = req
        .stats_json_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let input_label = trace_path
        .as_ref()
        .map(|p| p.display().to_string())
        .or_else(|| req.trace_filename.clone())
        .unwrap_or_else(|| "uploaded_trace.csv".to_string());

    let preview_limit = req.preview_limit.clamp(100, 5000);

    let job_id = {
        let mut guard = state.job.lock().unwrap();
        if matches!(guard.phase, JobPhase::Running) {
            anyhow::bail!("a simulation job is already running");
        }
        let next_id = guard.job_id + 1;
        *guard = JobState {
            job_id: next_id,
            phase: JobPhase::Running,
            host_events: 0,
            nfi_cmds: 0,
            bytes_read: 0,
            total_bytes: None,
            progress_pct: Some(0.0),
            elapsed_ms: 0.0,
            mode: req.mode.clone(),
            input_label,
            output_csv_path: output_csv_path.as_ref().map(|p| p.display().to_string()),
            segment_csv_files: Vec::new(),
            stats_json_path: stats_json_path.as_ref().map(|p| p.display().to_string()),
            error_message: None,
            stats: None,
            preview_cmds: Vec::new(),
            fc_timeline: Vec::new(),
        };
        next_id
    };

    let inline_data = req.trace_inline;
    thread::spawn(move || {
        let start = Instant::now();
        let res = execute_job(
            &cfg,
            trace_path,
            inline_data,
            output_csv_path.as_deref(),
            stats_json_path.as_deref(),
            preview_limit,
            &state,
            job_id,
            start,
        );

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut guard = state.job.lock().unwrap();
        if guard.job_id != job_id {
            return;
        }
        guard.elapsed_ms = elapsed_ms;
        match res {
            Ok(out) => {
                guard.host_events = out.stats.host.total_events;
                guard.nfi_cmds = out.stats.nfi.total_cmds;
                if let Some(tot) = guard.total_bytes {
                    guard.bytes_read = tot;
                    guard.progress_pct = Some(100.0);
                }
                guard.segment_csv_files = out.seg_files;
                guard.stats = Some(out.stats);
                guard.preview_cmds = out.preview;
                guard.fc_timeline = out.timeline;
                guard.phase = JobPhase::Done;
            }
            Err(e) => {
                guard.error_message = Some(e.to_string());
                guard.phase = JobPhase::Error;
            }
        }
    });

    Ok(job_id)
}

struct JobOutput {
    stats: SimStats,
    preview: Vec<NfiCommand>,
    seg_files: Vec<String>,
    timeline: Vec<TimelineSpan>,
}

#[allow(clippy::too_many_arguments)]
fn execute_job(
    cfg: &SimConfig,
    trace_path: Option<PathBuf>,
    inline_data: Option<String>,
    output_csv_path: Option<&Path>,
    stats_json_path: Option<&Path>,
    preview_limit: usize,
    state: &Arc<AppState>,
    job_id: u64,
    start: Instant,
) -> Result<JobOutput> {
    let (reader, total_bytes): (Box<dyn Read>, Option<u64>) = if let Some(path) = trace_path {
        let f = File::open(&path)?;
        let len = f.metadata().ok().map(|m| m.len());
        (Box::new(BufReader::with_capacity(256 * 1024, f)), len)
    } else if let Some(text) = inline_data {
        let len = text.len() as u64;
        (Box::new(Cursor::new(text.into_bytes())), Some(len))
    } else {
        anyhow::bail!("no input trace provided");
    };

    if let Ok(mut guard) = state.job.lock() {
        if guard.job_id == job_id {
            guard.total_bytes = total_bytes;
        }
    }

    let update_progress = |snap: nfi_core::ProgressSnapshot| {
        if let Ok(mut guard) = state.job.lock() {
            if guard.job_id == job_id {
                guard.host_events = snap.host_events;
                guard.nfi_cmds = snap.nfi_cmds;
                guard.bytes_read = snap.bytes_read;
                guard.total_bytes = snap.total_bytes;
                guard.progress_pct = snap.total_bytes.map(|tot| {
                    if tot > 0 {
                        ((snap.bytes_read as f64 / tot as f64) * 100.0).clamp(0.0, 100.0)
                    } else {
                        100.0
                    }
                });
                guard.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            }
        }
    };

    const TIMELINE_LIMIT: usize = 500;
    let include_fc = cfg.nfi.flow_control.enabled;
    let (stats, preview, seg_files, timeline) = if let Some(csv_path) = output_csv_path {
        if cfg.trace.segmentation.split_csv_files && cfg.trace.segmentation.mode != SplitMode::None {
            let exp = SplitCsvExporter::create_with_fc(csv_path, true, include_fc)?;
            let mut tee = PreviewTeeExporter::new(exp, preview_limit);
            let (stats, timeline) = run_pipeline_with_progress_and_timeline(
                cfg,
                reader,
                total_bytes,
                &mut tee,
                TIMELINE_LIMIT,
                update_progress,
            )?;
            let (exp, preview) = tee.into_inner();
            let seg_files = exp
                .segment_files
                .into_iter()
                .map(|p| p.display().to_string())
                .collect();
            (stats, preview, seg_files, timeline)
        } else {
            let csv_exp = CsvExporter::create_with_fc(csv_path, include_fc)?;
            let mut tee = PreviewTeeExporter::new(csv_exp, preview_limit);
            let (stats, timeline) = run_pipeline_with_progress_and_timeline(
                cfg,
                reader,
                total_bytes,
                &mut tee,
                TIMELINE_LIMIT,
                update_progress,
            )?;
            let (_, preview) = tee.into_inner();
            (stats, preview, Vec::new(), timeline)
        }
    } else {
        let mut tee = PreviewTeeExporter::new(NullExporter, preview_limit);
        let (stats, timeline) = run_pipeline_with_progress_and_timeline(
            cfg,
            reader,
            total_bytes,
            &mut tee,
            TIMELINE_LIMIT,
            update_progress,
        )?;
        let (_, preview) = tee.into_inner();
        (stats, preview, Vec::new(), timeline)
    };

    if let Some(sp) = stats_json_path {
        if let Some(parent) = sp.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(sp, stats.to_json_pretty()?)?;
    }

    Ok(JobOutput {
        stats,
        preview,
        seg_files,
        timeline,
    })
}

fn read_json<T: for<'de> Deserialize<'de>>(req: &mut Request) -> Result<T> {
    let mut body = String::new();
    req.as_reader().read_to_string(&mut body)?;
    Ok(serde_json::from_str(&body)?)
}

fn respond_json<T: Serialize>(req: Request, status: u16, value: &T) {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    let resp = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(content_type("application/json; charset=utf-8"));
    let _ = req.respond(resp);
}

fn respond_error(req: Request, status: u16, msg: &str) {
    respond_json(
        req,
        status,
        &serde_json::json!({ "ok": false, "error": msg }),
    );
}

fn content_type(val: &str) -> Header {
    header("Content-Type", val)
}

fn is_generated_output_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("out_")
        || lower.ends_with("_nfi_cmds.csv")
        || lower.contains("_nfi_cmds_seg_")
        || lower.ends_with("_stats.json")
}

fn extract_file_stem(raw_path: &str) -> String {
    let base = raw_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw_path)
        .trim();
    let stem = match base.rfind('.') {
        Some(idx) if idx > 0 => &base[..idx],
        _ => base,
    };
    let clean: String = stem
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n'))
        .collect();
    if clean.is_empty() {
        "nfi".to_string()
    } else {
        clean
    }
}

fn derive_output_path(trace_path: &Path, suffix: &str) -> PathBuf {
    let stem = trace_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("nfi");
    let fname = format!("{stem}{suffix}");
    match trace_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(fname),
        _ => PathBuf::from(fname),
    }
}

fn derive_stats_download_name(stats_json_path: Option<&str>, input_label: &str) -> String {
    if let Some(sp) = stats_json_path.map(str::trim).filter(|s| !s.is_empty()) {
        let base = sp.rsplit(['/', '\\']).next().unwrap_or(sp).trim();
        let clean: String = base
            .chars()
            .filter(|c| !matches!(c, '"' | '\r' | '\n'))
            .collect();
        if !clean.is_empty() {
            return clean;
        }
    }
    let trimmed = input_label.trim();
    if trimmed.is_empty() {
        "nfi_stats.json".to_string()
    } else {
        format!("{}_stats.json", extract_file_stem(trimmed))
    }
}

fn header(name: &str, val: &str) -> Header {
    Header::from_bytes(name.as_bytes(), val.as_bytes()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        derive_output_path, derive_stats_download_name, is_generated_output_name, parse_picked_path,
    };
    use std::path::Path;

    #[test]
    fn test_parse_picked_path_ignores_warning_noise() {
        let noisy = "[WARNING] Ignore caches\nSome stray notice\n@@NFI_PATH@@C:\\data\\ufs trace.txt\r\n";
        assert_eq!(
            parse_picked_path(noisy),
            Some("C:\\data\\ufs trace.txt".to_string())
        );
        assert_eq!(parse_picked_path("[WARNING] Ignore caches\n"), None);
        assert_eq!(parse_picked_path("@@NFI_PATH@@   \n"), None);
    }

    #[test]
    fn test_auto_naming_helpers() {
        assert_eq!(
            derive_output_path(Path::new("/data/run1/my_trace.txt"), "_nfi_cmds.csv"),
            Path::new("/data/run1/my_trace_nfi_cmds.csv")
        );
        assert_eq!(
            derive_stats_download_name(None, "C:\\traces\\burst_01.csv"),
            "burst_01_stats.json"
        );
        assert_eq!(
            derive_stats_download_name(Some("/tmp/custom.json"), "/tmp/a.txt"),
            "custom.json"
        );
        assert!(is_generated_output_name("my_trace_nfi_cmds.csv"));
        assert!(is_generated_output_name("my_trace_nfi_cmds_seg_000.csv"));
        assert!(is_generated_output_name("my_trace_stats.json"));
        assert!(is_generated_output_name("out_nfi_cmds.csv"));
        assert!(!is_generated_output_name("ufs-host-trace.txt"));
    }
}
