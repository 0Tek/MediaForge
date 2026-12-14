//! Mediaforge: a local web app for converting, resizing, keying and glitching media.

mod corrupt;
mod engine;
mod ffmpeg;
mod formats;
mod fx;
mod hosting;
mod options;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, Multipart, Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use ffmpeg::Media;
use options::Options;

#[derive(Clone)]
struct FileEntry {
    name: String,
    media: Media,
    background: Option<PathBuf>,
    last_used: Instant,
}

#[derive(Clone, Default)]
struct JobState {
    status: &'static str,
    stage: String,
    progress: f64,
    error: Option<String>,
    note: Option<String>,
    output: Option<PathBuf>,
    name: String,
    size: u64,
    finished: Option<Instant>,
}

struct Job {
    state: Mutex<JobState>,
    cancel: AtomicBool,
    /// The input this job reads, which must not be deleted while it runs.
    file_id: String,
}

impl engine::Reporter for Job {
    fn progress(&self, stage: &str, fraction: f64) {
        let mut s = self.state.lock().unwrap();
        s.stage = stage.to_string();
        s.progress = fraction.clamp(0.0, 1.0);
    }
    fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }
}

struct App {
    dir: PathBuf,
    files: Mutex<HashMap<String, FileEntry>>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    /// Limits how many FFmpeg pipelines run at once.
    workers: Arc<Semaphore>,
    previews: Arc<Semaphore>,
    config: hosting::Config,
}

type Shared = Arc<App>;

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, e.to_string())
    }
}

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("That {what} is no longer here. Upload the file again."))
}

fn safe_ext(name: &str) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        ext
    } else {
        "bin".into()
    }
}

/// Stream the first file field of a multipart upload to `dir`.
async fn save_upload(
    mut form: Multipart,
    dir: &std::path::Path,
    stem: &str,
    limit: u64,
) -> Result<(String, PathBuf, String), ApiError> {
    let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, format!("Upload failed: {e}"));
    while let Some(mut field) = form.next_field().await.map_err(|e| bad(e.to_string()))? {
        let Some(name) = field.file_name().map(str::to_string) else { continue };
        let ext = safe_ext(&name);
        tokio::fs::create_dir_all(dir).await.map_err(|e| bad(e.to_string()))?;
        // The stored name is ours; the uploaded name is only used as a label.
        let path = dir.join(format!("{stem}.{ext}"));
        let mut file = tokio::fs::File::create(&path).await.map_err(|e| bad(e.to_string()))?;
        let mut written = 0u64;
        while let Some(chunk) = field.chunk().await.map_err(|e| bad(e.to_string()))? {
            written += chunk.len() as u64;
            if limit > 0 && written > limit {
                drop(file);
                let _ = tokio::fs::remove_file(&path).await;
                return Err(ApiError(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("That file is over this server's {} MB limit.", limit / 1_000_000),
                ));
            }
            file.write_all(&chunk).await.map_err(|e| bad(e.to_string()))?;
        }
        file.flush().await.map_err(|e| bad(e.to_string()))?;
        return Ok((name, path, ext));
    }
    Err(bad("no file was sent".into()))
}

fn file_json(id: &str, f: &FileEntry) -> Value {
    let mut v = serde_json::to_value(&f.media).unwrap_or_default();
    v["id"] = json!(id);
    v["name"] = json!(f.name);
    v
}

async fn register(app: &Shared, id: String, name: String, path: PathBuf, ext: String) -> Result<Json<Value>, ApiError> {
    let media = tokio::task::spawn_blocking(move || ffmpeg::probe(&path, &ext))
        .await
        .context("probe task")??;
    let entry = FileEntry { name, media, background: None, last_used: Instant::now() };
    let out = file_json(&id, &entry);
    app.files.lock().unwrap().insert(id, entry);
    Ok(Json(out))
}

async fn upload(State(app): State<Shared>, form: Multipart) -> Result<Json<Value>, ApiError> {
    let id = Uuid::new_v4().simple().to_string();
    let dir = app.dir.join("files").join(&id);
    let saved = save_upload(form, &dir, "input", app.config.max_upload).await;
    let (name, path, ext) = match saved {
        Ok(s) => s,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(e);
        }
    };
    match register(&app, id, name, path, ext).await {
        Ok(v) => Ok(v),
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            Err(e)
        }
    }
}

fn lookup(app: &App, id: &str) -> Result<FileEntry, ApiError> {
    let mut files = app.files.lock().unwrap();
    let file = files.get_mut(id).ok_or_else(|| not_found("file"))?;
    file.last_used = Instant::now();
    Ok(file.clone())
}

async fn upload_background(
    State(app): State<Shared>,
    UrlPath(id): UrlPath<String>,
    form: Multipart,
) -> Result<Json<Value>, ApiError> {
    lookup(&app, &id)?;
    let dir = app.dir.join("files").join(&id);
    let (name, path, ext) = save_upload(form, &dir, "background", app.config.max_upload).await?;
    let check = path.clone();
    let media = tokio::task::spawn_blocking(move || ffmpeg::probe(&check, &ext))
        .await
        .context("probe task")??;
    if media.width == 0 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "The background must be a picture.".into()));
    }
    if let Some(f) = app.files.lock().unwrap().get_mut(&id) {
        f.background = Some(path);
    }
    Ok(Json(json!({ "name": name })))
}

#[derive(Deserialize)]
struct PreviewRequest {
    #[serde(default)]
    options: Options,
    #[serde(default)]
    time: f64,
    /// True to return the untouched source frame.
    #[serde(default)]
    original: bool,
}

struct Quiet(AtomicBool);

impl engine::Reporter for Quiet {
    fn progress(&self, _: &str, _: f64) {}
    fn cancel_flag(&self) -> &AtomicBool {
        &self.0
    }
}

async fn preview(
    State(app): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<PreviewRequest>,
) -> Result<Response, ApiError> {
    let file = lookup(&app, &id)?;
    let options = if req.original { Options::default() } else { req.options }.sanitize()?;
    let _permit = app.previews.clone().acquire_owned().await.context("closed")?;
    let dir = app.dir.join("preview").join(Uuid::new_v4().simple().to_string());
    let time = if req.time.is_finite() { req.time.max(0.0) } else { 0.0 };
    let work = dir.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        std::fs::create_dir_all(&work)?;
        let quiet = Quiet(AtomicBool::new(false));
        let png = engine::preview(&file.media, &options, file.background.as_deref(), time, &work, &quiet)?;
        Ok(std::fs::read(png)?)
    })
    .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let png = result.context("preview task")??;
    Ok(([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png).into_response())
}

#[derive(Deserialize)]
struct JobRequest {
    file_id: String,
    #[serde(default)]
    options: Options,
}

fn output_name(input: &str, ext: &str) -> String {
    let stem = input.rsplit_once('.').map(|(s, _)| s).unwrap_or(input);
    let stem: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() || " ._-".contains(c) { c } else { '_' })
        .take(80)
        .collect();
    format!("{}_forged.{ext}", if stem.is_empty() { "media" } else { &stem })
}

async fn create_job(State(app): State<Shared>, Json(req): Json<JobRequest>) -> Result<Json<Value>, ApiError> {
    let file = lookup(&app, &req.file_id)?;
    let options = req.options.sanitize()?;
    let id = Uuid::new_v4().simple().to_string();
    let job = Arc::new(Job {
        state: Mutex::new(JobState { status: "queued", stage: "Waiting".into(), ..Default::default() }),
        cancel: AtomicBool::new(false),
        file_id: req.file_id.clone(),
    });
    app.jobs.lock().unwrap().insert(id.clone(), job.clone());

    let dir = app.dir.join("jobs").join(&id);
    let workers = app.workers.clone();
    tokio::spawn(async move {
        let Ok(_permit) = workers.acquire_owned().await else { return };
        let worker = job.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            if worker.cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Cancelled.");
            }
            worker.state.lock().unwrap().status = "running";
            std::fs::create_dir_all(&dir)?;
            let out = engine::run(&file.media, &options, file.background.as_deref(), &dir, worker.as_ref())?;
            let size = std::fs::metadata(&out.path)?.len();
            // Drop the intermediates, which can be large.
            for entry in std::fs::read_dir(&dir)?.flatten() {
                if entry.path() != out.path {
                    let _ = if entry.path().is_dir() {
                        std::fs::remove_dir_all(entry.path())
                    } else {
                        std::fs::remove_file(entry.path())
                    };
                }
            }
            let mut s = worker.state.lock().unwrap();
            s.name = output_name(&file.name, &out.ext);
            s.output = Some(out.path);
            s.note = out.note;
            s.size = size;
            s.progress = 1.0;
            s.status = "done";
            s.finished = Some(Instant::now());
            Ok(())
        })
        .await;
        let error = match result {
            Ok(Ok(())) => return,
            Ok(Err(e)) => e.to_string(),
            Err(_) => "The job crashed. The file may be damaged or unsupported.".to_string(),
        };
        let mut s = job.state.lock().unwrap();
        s.status = if job.cancel.load(Ordering::Relaxed) { "cancelled" } else { "error" };
        s.error = Some(error);
        s.finished = Some(Instant::now());
    });
    Ok(Json(json!({ "id": id })))
}

fn job(app: &App, id: &str) -> Result<Arc<Job>, ApiError> {
    app.jobs.lock().unwrap().get(id).cloned().ok_or_else(|| not_found("export"))
}

async fn job_status(State(app): State<Shared>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    let j = job(&app, &id)?;
    let s = j.state.lock().unwrap().clone();
    Ok(Json(json!({
        "status": s.status,
        "stage": s.stage,
        "progress": s.progress,
        "error": s.error,
        "note": s.note,
        "name": s.name,
        "size": s.size,
    })))
}

async fn cancel_job(State(app): State<Shared>, UrlPath(id): UrlPath<String>) -> Result<StatusCode, ApiError> {
    job(&app, &id)?.cancel.store(true, Ordering::Relaxed);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ResultQuery {
    #[serde(default)]
    download: u8,
}

async fn job_result(
    State(app): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ResultQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let j = job(&app, &id)?;
    let (path, name) = {
        let s = j.state.lock().unwrap();
        (s.output.clone().ok_or_else(|| not_found("result"))?, s.name.clone())
    };
    // ServeFile handles range requests, which video seeking needs.
    let served = ServeFile::new(path).oneshot(request).await.context("serving result")?;
    let mut response = served.into_response();
    if q.download == 1 {
        let ascii: String = name.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
        let value = HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\""))
            .context("file name")?;
        response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// Load a finished export as a new input, so edits can be chained.
async fn reuse(State(app): State<Shared>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    let j = job(&app, &id)?;
    let (source, name) = {
        let s = j.state.lock().unwrap();
        (s.output.clone().ok_or_else(|| not_found("result"))?, s.name.clone())
    };
    let ext = safe_ext(&name);
    if ext == "zip" {
        return Err(ApiError(StatusCode::BAD_REQUEST, "A zip of frames cannot be edited further.".into()));
    }
    let file_id = Uuid::new_v4().simple().to_string();
    let dir = app.dir.join("files").join(&file_id);
    tokio::fs::create_dir_all(&dir).await.context("creating folder")?;
    let path = dir.join(format!("input.{ext}"));
    tokio::fs::copy(&source, &path).await.context("copying result")?;
    register(&app, file_id, name, path, ext).await
}

/// Delete uploads and results nobody has touched for a while.
async fn expire(app: Shared, keep: Duration) {
    let every = (keep / 2).clamp(Duration::from_secs(1), Duration::from_secs(60));
    loop {
        tokio::time::sleep(every).await;
        let mut dead = Vec::new();
        {
            let mut jobs = app.jobs.lock().unwrap();
            jobs.retain(|id, job| {
                let old = job.state.lock().unwrap().finished.is_some_and(|t| t.elapsed() > keep);
                if old {
                    dead.push(app.dir.join("jobs").join(id));
                }
                !old
            });
            let busy: HashSet<&str> = jobs
                .values()
                .filter(|j| j.state.lock().unwrap().finished.is_none())
                .map(|j| j.file_id.as_str())
                .collect();
            app.files.lock().unwrap().retain(|id, file| {
                let old = file.last_used.elapsed() > keep && !busy.contains(id.as_str());
                if old {
                    dead.push(app.dir.join("files").join(id));
                }
                !old
            });
        }
        for dir in dead {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }
}

async fn list_formats(State(app): State<Shared>) -> Json<Value> {
    Json(json!({
        "server": {
            "remote": app.config.remote,
            "max_upload": app.config.max_upload,
            "keep_minutes": app.config.keep.map(|k| k.as_secs_f64() / 60.0),
        },
        "video": formats::VIDEO,
        "animation": formats::ANIMATION,
        "image": formats::IMAGE,
        "audio": formats::AUDIO,
    }))
}

macro_rules! asset {
    ($path:literal, $mime:literal) => {
        get(|| async { ([(header::CONTENT_TYPE, $mime)], include_bytes!($path).as_slice()) })
    };
}

#[tokio::main]
async fn main() -> Result<()> {
    for tool in [ffmpeg::ffmpeg_bin(), "ffprobe".to_string()] {
        let found = std::process::Command::new(&tool).arg("-version").output().is_ok();
        if !found && std::env::var("FFPROBE").is_err() {
            eprintln!("Mediaforge needs FFmpeg. Could not run \"{tool}\". Install it and try again.");
            std::process::exit(1);
        }
    }
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8080);
    let bind = std::env::var("BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let config = hosting::Config::from_env(&bind)?;
    let dir = std::env::temp_dir().join(format!("mediaforge-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;

    let app = Arc::new(App {
        dir: dir.clone(),
        files: Mutex::default(),
        jobs: Mutex::default(),
        workers: Arc::new(Semaphore::new(config.max_jobs)),
        previews: Arc::new(Semaphore::new(config.max_jobs)),
        config,
    });
    if let Some(keep) = app.config.keep {
        tokio::spawn(expire(app.clone(), keep));
    }

    let uploads = Router::new()
        .route("/api/files", post(upload))
        .route("/api/files/{id}/background", post(upload_background))
        .layer(DefaultBodyLimit::disable());

    let router = Router::new()
        .route("/", asset!("../static/index.html", "text/html; charset=utf-8"))
        .route("/app.js", asset!("../static/app.js", "text/javascript; charset=utf-8"))
        .route("/style.css", asset!("../static/style.css", "text/css; charset=utf-8"))
        .route("/font.woff2", asset!("../static/archivo.woff2", "font/woff2"))
        .route("/api/formats", get(list_formats))
        .route("/api/files/{id}/preview", post(preview))
        .route("/api/jobs", post(create_job))
        .route("/api/jobs/{id}", get(job_status).delete(cancel_job))
        .route("/api/jobs/{id}/result", get(job_result))
        .route("/api/jobs/{id}/reuse", post(reuse))
        .merge(uploads)
        .layer(middleware::from_fn_with_state(app.clone(), hosting::password))
        // Hosts poll this to see that the server is up, so it needs no password.
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(app.clone(), hosting::guard))
        .with_state(app.clone());

    let addr: SocketAddr = format!("{bind}:{port}").parse().context("bad BIND or PORT")?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("Port {port} is not available. Set PORT to another number."))?;
    if app.config.remote {
        println!("Mediaforge is listening on port {port}.");
    } else {
        println!("Mediaforge is running at http://localhost:{port}");
        println!("Press Ctrl+C to stop. Working files are removed on exit.");
    }

    tokio::select! {
        r = axum::serve(listener, router) => r?,
        _ = tokio::signal::ctrl_c() => {}
    }
    for j in app.jobs.lock().unwrap().values() {
        j.cancel.store(true, Ordering::Relaxed);
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::process::exit(0);
}
