//! RollVault desktop app: Tauri commands over the `rollvault-core` engine.

#![allow(clippy::result_large_err)]

use base64::Engine as _;
use rollvault_core::catalog::ClipHit;
use rollvault_core::job::{
    DayReportOut, Engine, EngineConfig, HistoryEntry, JobRequest, JobSnapshot, Preflight, ReportDay, VerifySnapshot,
};
use rollvault_core::report::ReportBranding;
use rollvault_core::preset::{self, RollMeta};
use rollvault_core::volumes::VolumeInfo;
use rollvault_core::{darwin_io, l, scan, tools, util};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

struct AppState {
    engine: Arc<Engine>,
    data_dir: PathBuf,
    settings_path: PathBuf,
    /// Also held while the file is written, so saves cannot overlap.
    settings: Arc<Mutex<Value>>,
    allow_close: AtomicBool,
}

type Shared<'a> = State<'a, AppState>;

#[derive(Serialize)]
struct AppInfo {
    version: String,
    data_dir: String,
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    chrome: Option<String>,
    hostname: String,
    username: String,
}

#[derive(Serialize)]
struct Started {
    job_id: String,
    next_roll: String,
}

/// Run blocking work off the main thread. Tauri runs non-async commands on
/// the main (UI) thread, so every command here is async and anything that
/// touches a disk goes through this.
async fn off_main<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())
}

/// `off_main` for work on a file the user picked, which may sit on a drive
/// that stops answering.
async fn on_disk<T: Send + 'static>(secs: u64, f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    off_main(move || util::run_with_timeout(Duration::from_secs(secs), f))
        .await?
        .unwrap_or_else(|| Err(l!("The drive is not responding", "Ổ không phản hồi")))
}

/// (sounds, notifications) from the settings.
fn alerts(settings: &Value) -> (bool, bool) {
    let on = |k: &str| settings.get(k).and_then(Value::as_bool).unwrap_or(true);
    (on("sounds"), on("notifications"))
}

fn apply_language(settings: &Value) {
    let vi = settings.get("language").and_then(Value::as_str) == Some("vi");
    rollvault_core::l10n::set_vietnamese(vi);
}

/// Days to keep completed jobs in the history (0 = keep forever).
fn history_keep_days(settings: &Value) -> u32 {
    settings.get("historyKeepDays").and_then(Value::as_u64).map(|d| d.min(3650) as u32).unwrap_or(0)
}

fn debug_log(msg: &str) {
    if std::env::var_os("RV_DEBUG").is_some() {
        eprintln!("[rollvault] {msg}");
    }
}

#[tauri::command]
async fn app_info(state: Shared<'_>) -> Result<AppInfo, String> {
    debug_log("ui called app_info");
    let data_dir = state.data_dir.display().to_string();
    off_main(move || AppInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        data_dir,
        ffmpeg: tools::ffmpeg().map(|p| p.display().to_string()),
        ffprobe: tools::ffprobe().map(|p| p.display().to_string()),
        chrome: tools::find_chromium().map(|p| p.display().to_string()),
        hostname: rollvault_core::ascmhl::hostname(),
        username: tools::username(),
    })
    .await
}

#[tauri::command]
async fn list_volumes(state: Shared<'_>) -> Result<Vec<VolumeInfo>, String> {
    let engine = state.engine.clone();
    let list = off_main(move || engine.list_volumes()).await?;
    debug_log(&format!(
        "ui called list_volumes: {}",
        list.iter().map(|v| format!("{} ({:?})", v.name, v.kind)).collect::<Vec<_>>().join(", ")
    ));
    Ok(list)
}

#[tauri::command]
async fn preflight(state: Shared<'_>, req: JobRequest) -> Result<Preflight, String> {
    let engine = state.engine.clone();
    off_main(move || engine.preflight(&req)).await
}

#[tauri::command]
async fn start_job(state: Shared<'_>, req: JobRequest) -> Result<Started, Preflight> {
    let engine = state.engine.clone();
    let roll = req.meta.roll_id.clone();
    match off_main(move || engine.start(req)).await {
        Ok(Ok(job_id)) => Ok(Started { job_id, next_roll: preset::increment_roll(&roll) }),
        Ok(Err(pf)) => Err(pf),
        Err(e) => Err(Preflight { errors: vec![e], ..Default::default() }),
    }
}

#[tauri::command]
async fn cancel_job(state: Shared<'_>, id: String) -> Result<bool, String> {
    Ok(state.engine.cancel(&id))
}

#[tauri::command]
async fn dismiss_job(state: Shared<'_>, id: String) -> Result<bool, String> {
    Ok(state.engine.dismiss(&id))
}

#[tauri::command]
async fn resume_job(state: Shared<'_>, id: String) -> Result<String, String> {
    let engine = state.engine.clone();
    off_main(move || engine.resume(&id)).await?
}

#[tauri::command]
async fn jobs(state: Shared<'_>) -> Result<Vec<JobSnapshot>, String> {
    let engine = state.engine.clone();
    off_main(move || engine.snapshots()).await
}

#[tauri::command]
async fn history(state: Shared<'_>) -> Result<Vec<HistoryEntry>, String> {
    Ok(state.engine.history())
}

/// Remove finished jobs from the history (app data only, footage is never touched).
#[tauri::command]
async fn delete_history(state: Shared<'_>, ids: Vec<String>) -> Result<usize, String> {
    let engine = state.engine.clone();
    off_main(move || engine.delete_history(&ids)).await
}

#[tauri::command]
async fn eject_source(state: Shared<'_>, id: String) -> Result<(), String> {
    let engine = state.engine.clone();
    off_main(move || engine.eject_source(&id)).await?
}

#[tauri::command]
async fn eject_volume(state: Shared<'_>, mount: String) -> Result<(), String> {
    let engine = state.engine.clone();
    off_main(move || engine.eject_volume(&mount)).await?
}

#[tauri::command]
async fn reveal(path: String) -> Result<(), String> {
    off_main(move || tools::reveal_in_finder(Path::new(&path))).await?
}

#[tauri::command]
async fn open_path(path: String) -> Result<(), String> {
    off_main(move || tools::open_path(Path::new(&path))).await?
}

#[tauri::command]
async fn load_settings(state: Shared<'_>) -> Result<Value, String> {
    debug_log("ui called load_settings");
    Ok(state.settings.lock().map(|s| s.clone()).unwrap_or(Value::Null))
}

#[tauri::command]
async fn save_settings(state: Shared<'_>, settings: Value) -> Result<(), String> {
    let (path, stored, engine) = (state.settings_path.clone(), state.settings.clone(), state.engine.clone());
    off_main(move || -> Result<(), String> {
        let data = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
        let mut current = match stored.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        util::write_atomic(&path, &data, true).map_err(|e| e.to_string())?;
        apply_language(&settings);
        let (sounds, notifications) = alerts(&settings);
        engine.set_alerts(sounds, notifications);
        let keep = history_keep_days(&settings);
        *current = settings;
        drop(current);
        engine.prune_history(keep);
        Ok(())
    })
    .await?
}

#[tauri::command]
async fn read_logo(path: String) -> Result<String, String> {
    on_disk(20, move || read_logo_blocking(&path)).await
}

fn read_logo_blocking(path: &str) -> Result<String, String> {
    let p = Path::new(path);
    let meta = std::fs::metadata(p).map_err(|e| e.to_string())?;
    if meta.len() > 2 * 1024 * 1024 {
        return Err(l!("The logo must be smaller than 2 MB", "Logo phải nhỏ hơn 2 MB"));
    }
    let mime = match scan::ext_lower(path).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        _ => return Err(l!("Only PNG, JPG, SVG or WebP are supported", "Chỉ hỗ trợ PNG, JPG, SVG hoặc WebP")),
    };
    let data = std::fs::read(p).map_err(|e| e.to_string())?;
    Ok(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)))
}

#[tauri::command]
async fn render_roll_path(template: String, meta: RollMeta) -> Result<String, String> {
    preset::render_template(&template, &meta).map(|p| p.display().to_string())
}

#[tauri::command]
async fn next_roll(roll: String) -> Result<String, String> {
    Ok(preset::increment_roll(&roll))
}

/// Export a PDF next to an existing HTML report (via a private temp copy,
/// so Chrome never touches removable volumes directly).
#[tauri::command]
async fn export_pdf(html: String) -> Result<String, String> {
    if !matches!(scan::ext_lower(&html).as_str(), "html" | "htm") {
        return Err(l!("Only HTML reports can be exported to PDF", "Chỉ xuất PDF được từ báo cáo HTML"));
    }
    // Longer than the 180 s Chrome itself is given.
    on_disk(300, move || {
        let src = PathBuf::from(&html);
        // One private folder per export: two exports at once must not share
        // (or delete) each other's files.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let tmp = std::env::temp_dir().join(format!("rollvault-pdf-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let (tmp_html, tmp_pdf) = (tmp.join("report.html"), tmp.join("report.pdf"));
        let dst = src.with_extension("pdf");
        let res = std::fs::copy(&src, &tmp_html)
            .map_err(|e| e.to_string())
            .and_then(|_| tools::html_to_pdf(&tmp_html, &tmp_pdf))
            .and_then(|_| std::fs::read(&tmp_pdf).and_then(|d| util::write_atomic(&dst, &d, true)).map_err(|e| e.to_string()));
        let _ = std::fs::remove_dir_all(&tmp);
        res.map(|_| dst.display().to_string())
    })
    .await
}

#[tauri::command]
async fn start_verify(state: Shared<'_>, path: String, author: String) -> Result<String, String> {
    let engine = state.engine.clone();
    off_main(move || engine.start_verify(PathBuf::from(path), author)).await?
}

#[tauri::command]
async fn verify_tasks(state: Shared<'_>) -> Result<Vec<VerifySnapshot>, String> {
    Ok(state.engine.verify_snapshots())
}

#[tauri::command]
async fn cancel_verify(state: Shared<'_>, id: String) -> Result<(), String> {
    state.engine.cancel_verify(&id);
    Ok(())
}

#[tauri::command]
async fn dismiss_verify(state: Shared<'_>, id: String) -> Result<(), String> {
    state.engine.dismiss_verify(&id);
    Ok(())
}

/// Find clips in every offloaded roll (offload catalog).
#[tauri::command]
async fn search_clips(state: Shared<'_>, query: String) -> Result<Vec<ClipHit>, String> {
    let engine = state.engine.clone();
    off_main(move || engine.search_clips(&query, 300)).await
}

#[tauri::command]
async fn report_days(state: Shared<'_>) -> Result<Vec<ReportDay>, String> {
    let engine = state.engine.clone();
    off_main(move || engine.report_days()).await
}

#[tauri::command]
async fn build_day_report(state: Shared<'_>, project: String, shoot_date: String, pdf: bool) -> Result<DayReportOut, String> {
    let branding = {
        let s = state.settings.lock().map(|s| s.clone()).unwrap_or(Value::Null);
        ReportBranding {
            company: s.get("company").and_then(Value::as_str).unwrap_or("").to_string(),
            logo_data_uri: s.get("logoDataUri").and_then(Value::as_str).map(str::to_string),
        }
    };
    let engine = state.engine.clone();
    off_main(move || engine.build_day_report(&project, &shoot_date, &branding, pdf)).await?
}

/// Presets are shared between DITs as small JSON files.
fn json_path(path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path);
    if scan::ext_lower(path) != "json" {
        return Err(l!("Only .json files are supported", "Chỉ hỗ trợ file .json"));
    }
    Ok(p)
}

#[tauri::command]
async fn read_json_file(path: String) -> Result<String, String> {
    let p = json_path(&path)?;
    on_disk(20, move || {
        let len = std::fs::metadata(&p).map_err(|e| e.to_string())?.len();
        if len > 1024 * 1024 {
            return Err(l!("The file is larger than 1 MB", "File lớn hơn 1 MB"));
        }
        std::fs::read_to_string(&p).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
async fn write_json_file(path: String, contents: String) -> Result<(), String> {
    let p = json_path(&path)?;
    if contents.len() > 1024 * 1024 {
        return Err(l!("The file is larger than 1 MB", "File lớn hơn 1 MB"));
    }
    on_disk(20, move || util::write_atomic(&p, contents.as_bytes(), true).map_err(|e| e.to_string())).await
}

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
    newer: bool,
    url: String,
    notes: String,
    /// SHA-256 of the DMG, shown so a download can be checked by hand.
    sha256: String,
}

fn version_tuple(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches('v').split('.').map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0)).collect()
}

/// Read the team's update manifest (`{"version","url","notes"}`) from a URL
/// set in Settings. The app never installs anything itself: it shows the
/// download link.
#[tauri::command]
async fn check_update(url: String) -> Result<UpdateInfo, String> {
    let url = url.trim().to_string();
    if !url.starts_with("https://") {
        return Err(l!("The update link must start with https://", "Link cập nhật phải bắt đầu bằng https://"));
    }
    off_main(move || -> Result<UpdateInfo, String> {
        let out = util::output_with_timeout(
            std::process::Command::new("/usr/bin/curl").args(["-fsSL", "--max-time", "15", "--max-filesize", "1000000", "--proto", "=https", "--proto-redir", "=https", "--"]).arg(&url),
            Duration::from_secs(20),
        )
        .map_err(|e| l!("Cannot reach the update link: {}", "Không truy cập được link cập nhật: {}", e))?;
        if !out.status.success() {
            return Err(l!(
                "Cannot reach the update link: {}",
                "Không truy cập được link cập nhật: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let v: Value = serde_json::from_slice(&out.stdout)
            .map_err(|_| l!("The update link does not return a RollVault manifest (JSON)", "Link cập nhật không trả về manifest RollVault (JSON)"))?;
        let latest = v.get("version").and_then(Value::as_str).unwrap_or("").to_string();
        if latest.is_empty() {
            return Err(l!("The update manifest has no version", "Manifest cập nhật không có version"));
        }
        let current = env!("CARGO_PKG_VERSION").to_string();
        let link = v.get("url").and_then(Value::as_str).unwrap_or("").to_string();
        Ok(UpdateInfo {
            newer: version_tuple(&latest) > version_tuple(&current),
            current,
            latest,
            url: if link.starts_with("https://") { link } else { String::new() },
            notes: v.get("notes").and_then(Value::as_str).unwrap_or("").to_string(),
            sha256: v.get("sha256").and_then(Value::as_str).unwrap_or("").to_string(),
        })
    })
    .await?
}

/// Open a web link in the default browser (update downloads only).
#[tauri::command]
async fn open_url(url: String) -> Result<(), String> {
    off_main(move || tools::open_url(&url)).await?
}

#[tauri::command]
async fn any_active(state: Shared<'_>) -> Result<bool, String> {
    Ok(state.engine.any_active())
}

/// Quit, stopping running jobs cleanly first (they become resumable).
#[tauri::command]
async fn quit_app(app: AppHandle, state: Shared<'_>) -> Result<(), String> {
    state.allow_close.store(true, Ordering::Relaxed);
    state.engine.cancel_all();
    let engine = state.engine.clone();
    std::thread::spawn(move || {
        let start = Instant::now();
        while engine.any_active() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        app.exit(0);
    });
    Ok(())
}

fn mount_signature() -> String {
    let mut m: Vec<String> = darwin_io::mounted_filesystems()
        .into_iter()
        .filter(|s| s.mount_point.starts_with("/Volumes/"))
        .map(|s| format!("{}|{}", s.mount_point, s.device))
        .collect();
    m.sort();
    m.join(";")
}

/// Push job snapshots to the UI (only when something changed) and notice
/// drives being plugged or unplugged.
fn start_watchers(app: AppHandle, engine: Arc<Engine>) {
    std::thread::Builder::new()
        .name("rv-ui-ticker".into())
        .spawn(move || {
            let mut last_jobs = String::new();
            let mut last_verifies = String::new();
            let mut last_mounts = mount_signature();
            let mut tick: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(400));
                tick += 1;
                let snaps = engine.snapshots();
                if let Ok(json) = serde_json::to_string(&snaps)
                    && json != last_jobs
                {
                    let _ = app.emit("jobs", &snaps);
                    last_jobs = json;
                }
                let verifies = engine.verify_snapshots();
                if let Ok(json) = serde_json::to_string(&verifies)
                    && json != last_verifies
                {
                    let _ = app.emit("verifies", &verifies);
                    last_verifies = json;
                }
                if tick.is_multiple_of(4) {
                    let sig = mount_signature();
                    if sig != last_mounts {
                        last_mounts = sig;
                        engine.volumes.forget();
                        let _ = app.emit("volumes-changed", ());
                    }
                }
            }
        })
        .expect("spawn ui ticker");
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".rollvault"));
            std::fs::create_dir_all(&data_dir)?;
            let settings_path = data_dir.join("settings.json");
            let settings: Value = util::load_json_or_backup(&settings_path).unwrap_or(Value::Object(Default::default()));
            let (sounds, notifications) = alerts(&settings);
            apply_language(&settings);
            let engine = Engine::new(EngineConfig {
                data_dir: data_dir.clone(),
                tool_version: env!("CARGO_PKG_VERSION").into(),
                sounds,
                notifications,
            });
            let keep = history_keep_days(&settings);
            let pruner = engine.clone();
            std::thread::spawn(move || pruner.prune_history(keep));
            start_watchers(app.handle().clone(), engine.clone());
            app.manage(AppState {
                engine,
                data_dir,
                settings_path,
                settings: Arc::new(Mutex::new(settings)),
                allow_close: AtomicBool::new(false),
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                if state.engine.any_active() && !state.allow_close.load(Ordering::Relaxed) {
                    api.prevent_close();
                    let _ = window.emit("close-requested", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            list_volumes,
            preflight,
            start_job,
            cancel_job,
            dismiss_job,
            resume_job,
            jobs,
            history,
            delete_history,
            eject_source,
            eject_volume,
            reveal,
            open_path,
            load_settings,
            save_settings,
            read_logo,
            render_roll_path,
            next_roll,
            export_pdf,
            any_active,
            start_verify,
            verify_tasks,
            cancel_verify,
            dismiss_verify,
            search_clips,
            report_days,
            build_day_report,
            read_json_file,
            write_json_file,
            check_update,
            open_url,
            quit_app
        ])
        .run(tauri::generate_context!())
        .expect("error while running RollVault");
}
