use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use pdfword_core::{ConvertOptions, Fidelity, TargetFormat, DEFAULT_EXACT_LOOK_DPI};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLE_CSS: &str = include_str!("../static/style.css");
const APP_JS: &str = include_str!("../static/app.js");
const FAVICON_BYTES: &[u8] = include_bytes!("../static/favicon.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum JobStatus {
    Queued,
    Processing,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
struct Job {
    id: String,
    status: JobStatus,
    input_name: String,
    output_name: String,
    output_path: Option<PathBuf>,
    error: Option<String>,
    created: Instant,
}

#[derive(Serialize)]
struct JobView {
    id: String,
    status: JobStatus,
    input_name: String,
    output_name: String,
    error: Option<String>,
}

impl Job {
    fn view(&self) -> JobView {
        JobView {
            id: self.id.clone(),
            status: self.status,
            input_name: self.input_name.clone(),
            output_name: self.output_name.clone(),
            error: self.error.clone(),
        }
    }
}

#[derive(Serialize)]
struct CreateJobResponse {
    id: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct UserStats {
    base_count: usize,
    unique_users: HashSet<String>,
    total_conversions: usize,
}

#[derive(Debug, Default)]
struct StatsCache {
    local: UserStats,
    remote_users: usize,
    remote_conversions: usize,
    last_remote_sync: Option<Instant>,
}

impl StatsCache {
    fn total_users(&self) -> usize {
        self.local.base_count + self.local.unique_users.len().max(self.remote_users)
    }

    fn total_conversions(&self) -> usize {
        self.local.total_conversions.max(self.remote_conversions)
    }
}

#[derive(Clone)]
struct UpstashStatsStore {
    client: reqwest::Client,
    rest_url: String,
    rest_token: String,
    users_key: String,
    conversions_key: String,
}

impl UpstashStatsStore {
    fn from_env() -> Option<Self> {
        let rest_url = std::env::var("UPSTASH_REDIS_REST_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())?;
        let rest_token = std::env::var("UPSTASH_REDIS_REST_TOKEN")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())?;
        let prefix = std::env::var("STATS_REDIS_PREFIX")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "pdfword".to_string());

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;

        Some(Self {
            client,
            rest_url,
            rest_token,
            users_key: format!("{prefix}:unique_users"),
            conversions_key: format!("{prefix}:total_conversions"),
        })
    }

    async fn pipeline(&self, commands: &[Vec<String>]) -> Result<Vec<serde_json::Value>, String> {
        let url = format!("{}/pipeline", self.rest_url);
        let body = serde_json::to_string(commands)
            .map_err(|e| format!("failed to serialize upstash commands: {e}"))?;
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.rest_token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("upstash request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("upstash returned HTTP {}", resp.status()));
        }

        let text = resp
            .text()
            .await
            .map_err(|e| format!("upstash response read failed: {e}"))?;
        serde_json::from_str::<Vec<serde_json::Value>>(&text)
            .map_err(|e| format!("upstash invalid json: {e}"))
    }

    fn parse_usize(item: Option<&serde_json::Value>) -> Option<usize> {
        let result = item?.get("result")?;
        if let Some(n) = result.as_u64() {
            Some(n as usize)
        } else if let Some(s) = result.as_str() {
            s.parse::<usize>().ok()
        } else {
            None
        }
    }

    async fn fetch_counts(&self) -> Result<(usize, usize), String> {
        let commands = vec![
            vec!["SCARD".to_string(), self.users_key.clone()],
            vec!["GET".to_string(), self.conversions_key.clone()],
        ];
        let items = self.pipeline(&commands).await?;
        let users = Self::parse_usize(items.first()).unwrap_or(0);
        let conversions = Self::parse_usize(items.get(1)).unwrap_or(0);
        Ok((users, conversions))
    }

    async fn record(
        &self,
        uid: Option<&str>,
        increment_conversion: bool,
    ) -> Result<(usize, usize), String> {
        let mut commands: Vec<Vec<String>> = Vec::with_capacity(4);
        if let Some(u) = uid {
            commands.push(vec![
                "SADD".to_string(),
                self.users_key.clone(),
                u.to_string(),
            ]);
        }
        if increment_conversion {
            commands.push(vec!["INCR".to_string(), self.conversions_key.clone()]);
        }
        let scard_idx = commands.len();
        commands.push(vec!["SCARD".to_string(), self.users_key.clone()]);
        let get_idx = commands.len();
        commands.push(vec!["GET".to_string(), self.conversions_key.clone()]);

        let items = self.pipeline(&commands).await?;
        let users = Self::parse_usize(items.get(scard_idx)).unwrap_or(0);
        let conversions = Self::parse_usize(items.get(get_idx)).unwrap_or(0);
        Ok((users, conversions))
    }
}

#[derive(Serialize)]
struct StatsResponse {
    users: usize,
    conversions: usize,
}

#[derive(Deserialize)]
struct PingRequest {
    uid: Option<String>,
}

async fn save_stats(stats: &UserStats, path: &FsPath) {
    let json = match serde_json::to_string_pretty(stats) {
        Ok(json) => json,
        Err(error) => {
            tracing::warn!("failed to serialize stats: {error}");
            return;
        }
    };

    let tmp_path = path.with_extension("json.tmp");
    if let Err(error) = tokio::fs::write(&tmp_path, &json).await {
        tracing::warn!(
            "failed to write temp stats file {}: {error}",
            tmp_path.display()
        );
        return;
    }

    if let Err(error) = tokio::fs::rename(&tmp_path, path).await {
        tracing::warn!(
            "failed to atomically replace stats file {}: {error}",
            path.display()
        );
        let _ = tokio::fs::write(path, json).await;
        let _ = tokio::fs::remove_file(&tmp_path).await;
    }
}

#[derive(Clone)]
struct AppState {
    jobs: Arc<Mutex<HashMap<String, Job>>>,
    jobs_dir: Arc<PathBuf>,
    semaphore: Arc<Semaphore>,
    max_upload: usize,
    job_ttl: Duration,
    convert_timeout: Duration,
    soffice: Option<PathBuf>,
    pdfium: Option<PathBuf>,
    exact_look_dpi: f32,
    stats: Arc<Mutex<StatsCache>>,
    stats_file: Arc<PathBuf>,
    remote_stats: Option<Arc<UpstashStatsStore>>,
}

impl AppState {
    async fn record_stats(&self, uid: Option<&str>, increment_conversion: bool) -> StatsResponse {
        let clean_uid = uid
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .map(ToOwned::to_owned);

        let local_snapshot = {
            let mut cache = self.stats.lock().await;
            let mut changed = false;

            if increment_conversion {
                cache.local.total_conversions += 1;
                changed = true;
            }
            if let Some(ref user_id) = clean_uid {
                if cache.local.unique_users.insert(user_id.clone()) {
                    changed = true;
                }
            }

            if changed {
                Some(cache.local.clone())
            } else {
                None
            }
        };

        if let Some(snapshot) = local_snapshot {
            save_stats(&snapshot, &self.stats_file).await;
        }

        if let Some(ref store) = self.remote_stats {
            if clean_uid.is_some() || increment_conversion {
                match store
                    .record(clean_uid.as_deref(), increment_conversion)
                    .await
                {
                    Ok((remote_users, remote_conversions)) => {
                        let mut cache = self.stats.lock().await;
                        cache.remote_users = remote_users;
                        cache.remote_conversions = remote_conversions;
                        cache.last_remote_sync = Some(Instant::now());
                    }
                    Err(error) => {
                        tracing::warn!("failed to sync stats to Upstash Redis: {error}");
                    }
                }
            }
        }

        let cache = self.stats.lock().await;
        StatsResponse {
            users: cache.total_users(),
            conversions: cache.total_conversions(),
        }
    }

    async fn read_stats(&self) -> StatsResponse {
        if let Some(ref store) = self.remote_stats {
            let needs_sync = {
                let cache = self.stats.lock().await;
                cache
                    .last_remote_sync
                    .map(|t| t.elapsed() >= Duration::from_secs(30))
                    .unwrap_or(true)
            };

            if needs_sync {
                match store.fetch_counts().await {
                    Ok((remote_users, remote_conversions)) => {
                        let mut cache = self.stats.lock().await;
                        cache.remote_users = remote_users;
                        cache.remote_conversions = remote_conversions;
                        cache.last_remote_sync = Some(Instant::now());
                    }
                    Err(error) => {
                        tracing::warn!("failed to fetch stats from Upstash Redis: {error}");
                    }
                }
            }
        }

        let cache = self.stats.lock().await;
        StatsResponse {
            users: cache.total_users(),
            conversions: cache.total_conversions(),
        }
    }
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    fn payload_too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "upload is too large")
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    fn from_io(error: std::io::Error) -> Self {
        Self::internal(error.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
}

async fn static_asset(Path(file): Path<String>) -> Result<Response, StatusCode> {
    if file.contains("..") || file.contains('/') || file.contains('\\') {
        return Err(StatusCode::BAD_REQUEST);
    }

    let static_dir = FsPath::new("crates/web/static");
    let file_path = static_dir.join(&file);
    if file_path.is_file() {
        if let Ok(bytes) = tokio::fs::read(&file_path).await {
            let mime = if file.ends_with(".png") {
                "image/png"
            } else if file.ends_with(".ico") {
                "image/x-icon"
            } else if file.ends_with(".jpg") || file.ends_with(".jpeg") {
                "image/jpeg"
            } else if file.ends_with(".svg") {
                "image/svg+xml"
            } else if file.ends_with(".webp") {
                "image/webp"
            } else if file.ends_with(".css") {
                "text/css; charset=utf-8"
            } else if file.ends_with(".js") {
                "text/javascript; charset=utf-8"
            } else {
                "application/octet-stream"
            };
            return Ok(([(header::CONTENT_TYPE, mime)], bytes).into_response());
        }
    }

    Err(StatusCode::NOT_FOUND)
}

async fn favicon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        FAVICON_BYTES,
    )
}

async fn health() -> &'static str {
    "ok"
}

fn extension(name: &str) -> String {
    FsPath::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

fn safe_stem(name: &str) -> String {
    let stem = FsPath::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("document");

    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();

    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        "document".to_string()
    } else {
        cleaned
    }
}

async fn create_job(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<CreateJobResponse>, ApiError> {
    let mut upload: Option<(String, Vec<u8>)> = None;
    let mut target: Option<String> = None;
    let mut fidelity: Option<String> = None;
    let mut uid: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::bad_request(format!("invalid multipart body: {error}")))?
    {
        let field_name = field.name().unwrap_or_default().to_string();

        match field_name.as_str() {
            "file" => {
                let name = field.file_name().unwrap_or("upload").to_string();
                let bytes = field.bytes().await.map_err(|error| {
                    ApiError::bad_request(format!("could not read the upload: {error}"))
                })?;

                if bytes.len() > state.max_upload {
                    return Err(ApiError::payload_too_large());
                }

                upload = Some((name, bytes.to_vec()));
            }
            "target" => {
                let value = field.text().await.map_err(|error| {
                    ApiError::bad_request(format!("could not read the target field: {error}"))
                })?;
                target = Some(value);
            }
            "fidelity" => {
                let value = field.text().await.map_err(|error| {
                    ApiError::bad_request(format!("could not read the fidelity field: {error}"))
                })?;
                fidelity = Some(value);
            }
            "uid" => {
                let value = field.text().await.map_err(|error| {
                    ApiError::bad_request(format!("could not read the uid field: {error}"))
                })?;
                uid = Some(value);
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    let (input_name, mut bytes) =
        upload.ok_or_else(|| ApiError::bad_request("missing \"file\" field"))?;

    let target = match target.as_deref() {
        Some("docx") => TargetFormat::Docx,
        Some("pdf") => TargetFormat::Pdf,
        Some("pptx") => TargetFormat::Pptx,
        Some("xlsx") => TargetFormat::Xlsx,
        _ => {
            return Err(ApiError::bad_request(
                "target must be \"docx\", \"pdf\", \"pptx\", or \"xlsx\"",
            ))
        }
    };

    let input_extension = extension(&input_name);
    let source_ok = match target {
        TargetFormat::Docx => matches!(
            input_extension.as_str(),
            "pdf" | "wps" | "wpt" | "doc" | "odt" | "rtf"
        ),
        TargetFormat::Pdf => matches!(
            input_extension.as_str(),
            "docx"
                | "doc"
                | "wps"
                | "wpt"
                | "pptx"
                | "ppt"
                | "xlsx"
                | "xls"
                | "csv"
                | "odt"
                | "odp"
                | "ods"
                | "rtf"
        ),
        TargetFormat::Pptx => matches!(input_extension.as_str(), "ppt" | "odp" | "pdf"),
        TargetFormat::Xlsx => matches!(input_extension.as_str(), "xls" | "csv" | "ods"),
    };
    if !source_ok {
        let expected = match target {
            TargetFormat::Docx => "a PDF, WPS, or Word document",
            TargetFormat::Pdf => "a Word, WPS, PowerPoint, or Spreadsheet document",
            TargetFormat::Pptx => "a PowerPoint (.ppt) presentation",
            TargetFormat::Xlsx => "an Excel (.xls) or CSV document",
        };
        return Err(ApiError::bad_request(format!(
            "this mode expects {expected}"
        )));
    }

    let fidelity = if target == TargetFormat::Docx && input_extension == "pdf" {
        match fidelity.as_deref() {
            None | Some("editable") => Fidelity::Editable,
            Some("exact") => Fidelity::ExactLook,
            Some(_) => {
                return Err(ApiError::bad_request(
                    "fidelity must be \"editable\" or \"exact\"",
                ));
            }
        }
    } else {
        Fidelity::Editable
    };

    let id = Uuid::new_v4().simple().to_string();
    let job_dir = state.jobs_dir.join(&id);
    tokio::fs::create_dir_all(&job_dir)
        .await
        .map_err(ApiError::from_io)?;

    if input_extension == "html" {
        let raw_html = String::from_utf8_lossy(&bytes);
        let upload_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        let dummy_url = reqwest::Url::parse("https://localhost/").unwrap();
        let sanitized = sanitize_and_inline_html(&upload_client, &raw_html, &dummy_url).await;
        bytes = sanitized.into_bytes();
    }

    let input_path = job_dir.join(format!("input.{input_extension}"));
    let output_path = job_dir.join(format!("output.{}", target.extension()));
    tokio::fs::write(&input_path, &bytes)
        .await
        .map_err(ApiError::from_io)?;

    let output_name = format!("{}.{}", safe_stem(&input_name), target.extension());
    let job = Job {
        id: id.clone(),
        status: JobStatus::Queued,
        input_name,
        output_name,
        output_path: Some(output_path.clone()),
        error: None,
        created: Instant::now(),
    };

    state.jobs.lock().await.insert(id.clone(), job);

    let job_state = state.clone();
    let job_id = id.clone();

    tokio::spawn(async move {
        let permit = match job_state.semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };

        {
            let mut jobs = job_state.jobs.lock().await;
            if let Some(job) = jobs.get_mut(&job_id) {
                job.status = JobStatus::Processing;
            }
        }

        let soffice = job_state.soffice.clone();
        let pdfium = job_state.pdfium.clone();
        let timeout = job_state.convert_timeout;
        let exact_look_dpi = job_state.exact_look_dpi;
        let input = input_path.clone();
        let output = output_path.clone();

        let result = tokio::task::spawn_blocking(move || {
            let options = ConvertOptions {
                soffice_path: soffice,
                pdfium_dir: pdfium,
                timeout: Some(timeout),
                fidelity,
                exact_look_dpi,
            };
            pdfword_core::convert(&input, &output, target, &options)
        })
        .await;

        let mut jobs = job_state.jobs.lock().await;
        if let Some(job) = jobs.get_mut(&job_id) {
            match result {
                Ok(Ok(())) => {
                    job.status = JobStatus::Done;
                    job.error = None;
                }
                Ok(Err(error)) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(error.to_string());
                }
                Err(error) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(format!("conversion task failed: {error}"));
                }
            }

            if job.status == JobStatus::Failed {
                if let Some(directory) = job.output_path.as_deref().and_then(FsPath::parent) {
                    let _ = std::fs::remove_dir_all(directory);
                }
            }
        }

        drop(jobs);
        drop(permit);
    });

    state.record_stats(uid.as_deref(), true).await;

    Ok(Json(CreateJobResponse { id }))
}

#[derive(Deserialize)]
struct CreateJobFromUrlRequest {
    url: String,
    target: Option<String>,
    fidelity: Option<String>,
    uid: Option<String>,
}

async fn fetch_slideshare_presentation(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, Vec<Vec<u8>>), ApiError> {
    let response = client
        .get(raw_url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| ApiError::bad_request(format!("failed to fetch SlideShare page: {e}")))?;

    if !response.status().is_success() {
        return Err(ApiError::bad_request(format!(
            "SlideShare returned HTTP status {}",
            response.status()
        )));
    }

    let html = response
        .text()
        .await
        .map_err(|e| ApiError::bad_request(format!("could not read SlideShare HTML: {e}")))?;

    // Extract title
    let title = if let Some(start) = html.find("\"name\":\"") {
        let rest = &html[start + 8..];
        if let Some(end) = rest.find('"') {
            rest[..end].to_string()
        } else {
            "SlideShare Presentation".to_string()
        }
    } else {
        "SlideShare Presentation".to_string()
    };

    // Find image pattern:
    // e.g. "https://image.slidesharecdn.com/....-1-2048.jpg" or "-1-320.jpg"
    let cdn_marker = "https://image.slidesharecdn.com/";
    let mut base_url = None;
    let mut max_slide = 0;

    let mut search_from = 0;
    while let Some(idx) = html[search_from..].find(cdn_marker) {
        let abs_idx = search_from + idx;
        let rest = &html[abs_idx..];
        if let Some(end) = rest.find(".jpg") {
            let url_candidate = &rest[..end + 4];
            let without_ext = &url_candidate[..url_candidate.len() - 4];
            if let Some(last_dash) = without_ext.rfind('-') {
                let before_last_dash = &without_ext[..last_dash];
                if let Some(num_dash) = before_last_dash.rfind('-') {
                    let num_str = &before_last_dash[num_dash + 1..];
                    if let Ok(num) = num_str.parse::<usize>() {
                        if num > max_slide {
                            max_slide = num;
                        }
                        if base_url.is_none() {
                            base_url = Some(format!("{}-", &before_last_dash[..=num_dash]));
                        }
                    }
                }
            }
            search_from = abs_idx + end + 4;
        } else {
            break;
        }
    }

    let Some(base_prefix) = base_url else {
        return Err(ApiError::bad_request(
            "Could not find slide images in this SlideShare presentation.",
        ));
    };

    if max_slide == 0 {
        max_slide = 1;
    }

    let count = max_slide.min(80);

    // 1. Detect best available resolution using Slide 1 (probing 2048, 1024, 638, 320)
    let mut chosen_res = "320";
    let mut slide_1_bytes = None;
    for res in ["2048", "1024", "638", "320"] {
        let candidate_url = format!("{}{}-{}.jpg", base_prefix, 1, res);
        if let Ok(resp) = client.get(&candidate_url).send().await {
            if resp.status().is_success() {
                if let Ok(b) = resp.bytes().await {
                    if !b.is_empty() {
                        chosen_res = res;
                        slide_1_bytes = Some(b.to_vec());
                        break;
                    }
                }
            }
        }
    }

    let Some(first_slide) = slide_1_bytes else {
        return Err(ApiError::bad_request(
            "Failed to download slide images from SlideShare.",
        ));
    };

    // 2. Concurrently download all remaining slides (2..=count) in parallel
    let mut join_set = tokio::task::JoinSet::new();
    for i in 2..=count {
        let client = client.clone();
        let base_prefix = base_prefix.clone();
        let res_str = chosen_res.to_string();
        join_set.spawn(async move {
            let candidate_url = format!("{}{}-{}.jpg", base_prefix, i, res_str);
            if let Ok(resp) = client.get(&candidate_url).send().await {
                if resp.status().is_success() {
                    if let Ok(b) = resp.bytes().await {
                        if !b.is_empty() {
                            return Some((i, b.to_vec()));
                        }
                    }
                }
            }
            if res_str != "320" {
                let fallback_url = format!("{}{}-320.jpg", base_prefix, i);
                if let Ok(resp) = client.get(&fallback_url).send().await {
                    if resp.status().is_success() {
                        if let Ok(b) = resp.bytes().await {
                            if !b.is_empty() {
                                return Some((i, b.to_vec()));
                            }
                        }
                    }
                }
            }
            None
        });
    }

    let mut fetched_slides: Vec<(usize, Vec<u8>)> = Vec::with_capacity(count);
    fetched_slides.push((1, first_slide));

    while let Some(res) = join_set.join_next().await {
        if let Ok(Some((idx, bytes))) = res {
            fetched_slides.push((idx, bytes));
        }
    }

    fetched_slides.sort_by_key(|(idx, _)| *idx);
    let slides: Vec<Vec<u8>> = fetched_slides.into_iter().map(|(_, bytes)| bytes).collect();

    if slides.is_empty() {
        return Err(ApiError::bad_request(
            "Failed to download any slide images from SlideShare.",
        ));
    }

    Ok((title, slides))
}

async fn fetch_slideegg_presentation(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, Vec<Vec<u8>>), ApiError> {
    let response = client
        .get(raw_url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| ApiError::bad_request(format!("failed to fetch SlideEgg page: {e}")))?;

    if !response.status().is_success() {
        return Err(ApiError::bad_request(format!(
            "SlideEgg returned HTTP status {}",
            response.status()
        )));
    }

    let html = response
        .text()
        .await
        .map_err(|e| ApiError::bad_request(format!("could not read SlideEgg HTML: {e}")))?;

    let mut title = "SlideEgg Presentation".to_string();
    if let Some(start) = html.find("<title>") {
        let rest = &html[start + 7..];
        if let Some(end) = rest.find("</title>") {
            let t = rest[..end].trim();
            let cleaned = t.split('|').next().unwrap_or(t).trim();
            if !cleaned.is_empty() {
                title = cleaned.to_string();
            }
        }
    }

    let mut slide_candidates: std::collections::BTreeMap<usize, String> =
        std::collections::BTreeMap::new();
    let marker = "slideegg.com/image/";
    let mut search_from = 0;
    while let Some(idx) = html[search_from..].find(marker) {
        let abs_idx = search_from + idx;
        let prefix_start = html[..abs_idx]
            .rfind("https://")
            .or_else(|| html[..abs_idx].rfind("http://"))
            .unwrap_or(abs_idx);
        let rest = &html[prefix_start..];
        if let Some(end_quote) =
            rest.find(|c| c == '"' || c == '\'' || c == ' ' || c == '<' || c == '>')
        {
            let candidate_url = &rest[..end_quote];
            if (candidate_url.ends_with(".png")
                || candidate_url.ends_with(".webp")
                || candidate_url.ends_with(".jpg"))
                && !candidate_url.contains("favicon")
                && !candidate_url.contains("logo")
                && !candidate_url.contains("icon")
            {
                let without_ext = candidate_url
                    .split('.')
                    .next_back()
                    .map(|ext| &candidate_url[..candidate_url.len() - ext.len() - 1])
                    .unwrap_or(candidate_url);
                let parts: Vec<&str> = without_ext.split('-').collect();
                if parts.len() >= 2 {
                    if let Ok(slide_num) = parts[parts.len() - 2].parse::<usize>() {
                        if slide_num > 0 && slide_num <= 150 {
                            let mut high_res = candidate_url.to_string();
                            if let Some(p1) = high_res.find("/pngv2/") {
                                if let Some(p2) = high_res[p1 + 7..].find('/') {
                                    high_res.replace_range(p1 + 7..p1 + 7 + p2, "830");
                                }
                            } else if let Some(p1) = high_res.find("/webpv2/") {
                                if let Some(p2) = high_res[p1 + 8..].find('/') {
                                    high_res.replace_range(p1 + 8..p1 + 8 + p2, "830");
                                }
                            }
                            if let Some(last_dash) = high_res.rfind('-') {
                                if let Some(dot) = high_res.rfind('.') {
                                    high_res.replace_range(last_dash + 1..dot, "830");
                                }
                            }
                            slide_candidates.entry(slide_num).or_insert(high_res);
                        }
                    }
                }
            }
        }
        search_from = abs_idx + marker.len();
    }

    if slide_candidates.is_empty() {
        return Err(ApiError::bad_request(
            "Could not extract presentation slides from this SlideEgg page.",
        ));
    }

    let mut join_set = tokio::task::JoinSet::new();
    for (num, url) in slide_candidates {
        let client = client.clone();
        join_set.spawn(async move {
            if let Ok(resp) = client.get(&url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if !bytes.is_empty() {
                            return Some((num, bytes.to_vec()));
                        }
                    }
                }
            }
            let fallback_url = url.replace("/830/", "/630/").replace("-830.", "-630.");
            if let Ok(resp) = client.get(&fallback_url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if !bytes.is_empty() {
                            return Some((num, bytes.to_vec()));
                        }
                    }
                }
            }
            None
        });
    }

    let mut fetched: Vec<(usize, Vec<u8>)> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(Some((num, bytes))) = res {
            fetched.push((num, bytes));
        }
    }

    fetched.sort_by_key(|(num, _)| *num);
    let slides: Vec<Vec<u8>> = fetched.into_iter().map(|(_, bytes)| bytes).collect();

    if slides.is_empty() {
        return Err(ApiError::bad_request(
            "Failed to download slides from SlideEgg.",
        ));
    }

    Ok((title, slides))
}

async fn fetch_slidesgo_presentation(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, Vec<Vec<u8>>), ApiError> {
    let response = client
        .get(raw_url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| ApiError::bad_request(format!("failed to fetch Slidesgo page: {e}")))?;

    if !response.status().is_success() {
        return Err(ApiError::bad_request(format!(
            "Slidesgo returned HTTP status {}",
            response.status()
        )));
    }

    let html = response
        .text()
        .await
        .map_err(|e| ApiError::bad_request(format!("could not read Slidesgo HTML: {e}")))?;

    let mut title = "Slidesgo Presentation".to_string();
    if let Some(start) = html.find("<title>") {
        let rest = &html[start + 7..];
        if let Some(end) = rest.find("</title>") {
            let t = rest[..end].trim();
            let cleaned = t.split('|').next().unwrap_or(t).trim();
            if !cleaned.is_empty() {
                title = cleaned.to_string();
            }
        }
    }

    let mut slide_candidates: std::collections::BTreeMap<usize, (usize, String)> =
        std::collections::BTreeMap::new();
    let marker = "media.slidesgo.com/storage/";
    let mut search_from = 0;
    while let Some(idx) = html[search_from..].find(marker) {
        let abs_idx = search_from + idx;
        let prefix_start = html[..abs_idx]
            .rfind("https://")
            .or_else(|| html[..abs_idx].rfind("http://"))
            .unwrap_or(abs_idx);
        let rest = &html[prefix_start..];
        if let Some(end_quote) =
            rest.find(|c| c == '"' || c == '\'' || c == ' ' || c == '<' || c == '>')
        {
            let candidate_url = &rest[..end_quote];
            if candidate_url.contains("/responsive-images/") && candidate_url.ends_with(".jpg") {
                if let Some(seg_pos) = candidate_url.find("/responsive-images/") {
                    let seg = &candidate_url[seg_pos + 19..];
                    if let Some(dash) = seg.find('-') {
                        if let Ok(slide_num) = seg[..dash].parse::<usize>() {
                            let mut width = 1000;
                            if let Some(orig_pos) = seg.find("_original_") {
                                let dims = &seg[orig_pos + 10..];
                                if let Some(under) = dims.find('_') {
                                    if let Ok(w) = dims[..under].parse::<usize>() {
                                        width = w;
                                    }
                                }
                            }
                            match slide_candidates.get(&slide_num) {
                                Some((existing_w, _)) if *existing_w >= width => {}
                                _ => {
                                    slide_candidates
                                        .insert(slide_num, (width, candidate_url.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
        search_from = abs_idx + marker.len();
    }

    if slide_candidates.is_empty() {
        return Err(ApiError::bad_request(
            "Could not extract presentation slides from this Slidesgo page.",
        ));
    }

    let mut join_set = tokio::task::JoinSet::new();
    for (num, (_w, url)) in slide_candidates {
        let client = client.clone();
        join_set.spawn(async move {
            if let Ok(resp) = client.get(&url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if !bytes.is_empty() {
                            return Some((num, bytes.to_vec()));
                        }
                    }
                }
            }
            None
        });
    }

    let mut fetched: Vec<(usize, Vec<u8>)> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(Some((num, bytes))) = res {
            fetched.push((num, bytes));
        }
    }

    fetched.sort_by_key(|(num, _)| *num);
    let slides: Vec<Vec<u8>> = fetched.into_iter().map(|(_, bytes)| bytes).collect();

    if slides.is_empty() {
        return Err(ApiError::bad_request(
            "Failed to download slides from Slidesgo.",
        ));
    }

    Ok((title, slides))
}

fn strip_tag_and_content(mut html: String, tag: &str) -> String {
    let open_needle = format!("<{tag}");
    let close_needle = format!("</{tag}>");
    while let Some(start) = html.to_ascii_lowercase().find(&open_needle) {
        if let Some(end_rel) = html[start..].to_ascii_lowercase().find(&close_needle) {
            let end = start + end_rel + close_needle.len();
            html.drain(start..end);
        } else if let Some(tag_end) = html[start..].find('>') {
            html.drain(start..=start + tag_end);
        } else {
            break;
        }
    }
    html
}

fn strip_elements_matching_attr(html: &str, attr: &str, keyword: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut search_from = 0;
    let attr_pattern = format!("{attr}=");

    while let Some(tag_idx) = html[search_from..].find('<') {
        let abs_tag_idx = search_from + tag_idx;
        out.push_str(&html[search_from..abs_tag_idx]);

        if let Some(tag_end) = html[abs_tag_idx..].find('>') {
            let tag = &html[abs_tag_idx..abs_tag_idx + tag_end + 1];
            let tag_lower = tag.to_ascii_lowercase();
            if tag_lower.contains(&attr_pattern) && tag_lower.contains(keyword) {
                let tag_name = tag[1..]
                    .split(|c: char| c.is_whitespace() || c == '>')
                    .next()
                    .unwrap_or("div");
                let close_needle = format!("</{tag_name}>");
                let rest = &html[abs_tag_idx + tag_end + 1..];
                if let Some(close_idx) = rest.to_ascii_lowercase().find(&close_needle) {
                    search_from = abs_tag_idx + tag_end + 1 + close_idx + close_needle.len();
                    continue;
                }
            }
            out.push_str(tag);
            search_from = abs_tag_idx + tag_end + 1;
        } else {
            out.push_str(&html[abs_tag_idx..]);
            break;
        }
    }
    out
}

fn extract_img_src(tag: &str) -> Option<String> {
    for attr in ["data-src=", "data-lazy-src=", "data-original=", "src="] {
        if let Some(pos) = tag.find(attr) {
            let rest = &tag[pos + attr.len()..];
            if let Some(quote) = rest.chars().next() {
                if quote == '"' || quote == '\'' {
                    let after_quote = &rest[1..];
                    if let Some(end_quote) = after_quote.find(quote) {
                        let val = after_quote[..end_quote].trim();
                        if !val.is_empty() {
                            return Some(val.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn replace_or_insert_img_src(tag: &str, new_src: &str) -> String {
    if let Some(pos) = tag.find(" src=") {
        let rest = &tag[pos + 5..];
        if let Some(quote) = rest.chars().next() {
            if quote == '"' || quote == '\'' {
                if let Some(end_quote) = rest[1..].find(quote) {
                    let mut res = tag[..pos + 5].to_string();
                    res.push(quote);
                    res.push_str(new_src);
                    res.push(quote);
                    res.push_str(&rest[1 + end_quote + 1..]);
                    return res;
                }
            }
        }
    }
    if let Some(idx) = tag.find("<img") {
        let mut res = tag[..idx + 4].to_string();
        res.push_str(&format!(r#" src="{new_src}""#));
        res.push_str(&tag[idx + 4..]);
        return res;
    }
    format!(r#"<img src="{new_src}" />"#)
}

async fn inline_images(client: &reqwest::Client, html: &str, base_url: &reqwest::Url) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last_idx = 0;
    let mut count = 0;

    while let Some(img_idx) = html[last_idx..].find("<img") {
        let abs_img_idx = last_idx + img_idx;
        out.push_str(&html[last_idx..abs_img_idx]);

        if let Some(tag_end) = html[abs_img_idx..].find('>') {
            let img_tag = &html[abs_img_idx..abs_img_idx + tag_end + 1];

            if let Some(src) = extract_img_src(img_tag) {
                if count < 30 && !src.starts_with("data:") {
                    if let Ok(resolved) = base_url.join(&src) {
                        let resolved_str = resolved.to_string();
                        if let Ok(resp) = client
                            .get(&resolved_str)
                            .timeout(Duration::from_secs(6))
                            .send()
                            .await
                        {
                            if resp.status().is_success() {
                                if let Ok(bytes) = resp.bytes().await {
                                    if !bytes.is_empty() && bytes.len() <= 6 * 1024 * 1024 {
                                        let mime = if bytes.starts_with(b"\x89PNG") {
                                            "image/png"
                                        } else if bytes.starts_with(b"\xFF\xD8\xFF") {
                                            "image/jpeg"
                                        } else if bytes.starts_with(b"GIF8") {
                                            "image/gif"
                                        } else if bytes.starts_with(b"RIFF")
                                            && bytes.len() > 12
                                            && &bytes[8..12] == b"WEBP"
                                        {
                                            "image/webp"
                                        } else {
                                            "image/jpeg"
                                        };
                                        use base64::prelude::*;
                                        let b64 = BASE64_STANDARD.encode(&bytes);
                                        let data_uri = format!("data:{mime};base64,{b64}");
                                        let new_tag = replace_or_insert_img_src(img_tag, &data_uri);
                                        out.push_str(&new_tag);
                                        last_idx = abs_img_idx + tag_end + 1;
                                        count += 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            out.push_str(img_tag);
            last_idx = abs_img_idx + tag_end + 1;
        } else {
            break;
        }
    }
    out.push_str(&html[last_idx..]);
    out
}

fn extract_body_content(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(art_start) = lower.find("<article") {
        if let Some(tag_end) = html[art_start..].find('>') {
            let content_start = art_start + tag_end + 1;
            if let Some(art_end_rel) = lower[content_start..].find("</article>") {
                let art_content = &html[content_start..content_start + art_end_rel];
                if art_content.trim().len() > 150 {
                    return art_content.trim().to_string();
                }
            }
        }
    }
    if let Some(main_start) = lower.find("<main") {
        if let Some(tag_end) = html[main_start..].find('>') {
            let content_start = main_start + tag_end + 1;
            if let Some(main_end_rel) = lower[content_start..].find("</main>") {
                let main_content = &html[content_start..content_start + main_end_rel];
                if main_content.trim().len() > 150 {
                    return main_content.trim().to_string();
                }
            }
        }
    }
    let body_start = if let Some(pos) = lower.find("<body") {
        html[pos..].find('>').map(|end| pos + end + 1).unwrap_or(0)
    } else {
        0
    };
    let body_end = if let Some(pos) = lower.rfind("</body>") {
        pos
    } else {
        html.len()
    };
    if body_start < body_end {
        html[body_start..body_end].trim().to_string()
    } else {
        html.trim().to_string()
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    if let Some(start) = lower.find("<title>") {
        let rest = &html[start + 7..];
        if let Some(end) = rest.to_ascii_lowercase().find("</title>") {
            let t = rest[..end].trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    if let Some(start) = lower.find("<h1") {
        let rest = &html[start..];
        if let Some(tag_end) = rest.find('>') {
            let content = &rest[tag_end + 1..];
            if let Some(end) = content.to_ascii_lowercase().find("</h1>") {
                let h1 = content[..end].trim();
                if !h1.is_empty() {
                    return Some(h1.to_string());
                }
            }
        }
    }
    None
}

async fn sanitize_and_inline_html(
    client: &reqwest::Client,
    html: &str,
    base_url: &reqwest::Url,
) -> String {
    let tags_to_strip = [
        "script", "style", "noscript", "header", "footer", "nav", "aside", "svg", "form", "button",
        "iframe",
    ];

    let mut sanitized = html.to_string();
    for tag in tags_to_strip {
        sanitized = strip_tag_and_content(sanitized, tag);
    }

    let class_keywords = [
        "cookie",
        "banner",
        "popup",
        "modal",
        "overlay",
        "newsletter",
        "advert",
    ];
    for kw in class_keywords {
        sanitized = strip_elements_matching_attr(&sanitized, "class", kw);
        sanitized = strip_elements_matching_attr(&sanitized, "id", kw);
    }

    let title = extract_title(&sanitized).unwrap_or_else(|| "Converted Document".to_string());
    sanitized = inline_images(client, &sanitized, base_url).await;
    let body_content = extract_body_content(&sanitized);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>{}</title>
  <style>
    body {{
      font-family: 'Segoe UI', -apple-system, BlinkMacSystemFont, Arial, sans-serif;
      font-size: 11pt;
      line-height: 1.6;
      color: #1e293b;
      margin: 25mm 20mm;
      background-color: #ffffff;
    }}
    h1 {{
      font-size: 20pt;
      font-weight: 700;
      color: #0f172a;
      margin-top: 0.5em;
      margin-bottom: 0.5em;
      border-bottom: 2px solid #e2e8f0;
      padding-bottom: 0.3em;
    }}
    h2 {{
      font-size: 15pt;
      font-weight: 600;
      color: #1e293b;
      margin-top: 1.2em;
      margin-bottom: 0.4em;
    }}
    h3 {{
      font-size: 13pt;
      font-weight: 600;
      color: #334155;
      margin-top: 1em;
      margin-bottom: 0.3em;
    }}
    p {{
      margin-bottom: 0.9em;
      text-align: justify;
    }}
    img {{
      max-width: 100%;
      height: auto;
      display: block;
      margin: 15px auto;
      page-break-inside: avoid;
    }}
    table {{
      border-collapse: collapse;
      width: 100%;
      margin: 15px 0;
    }}
    th, td {{
      border: 1px solid #cbd5e1;
      padding: 6px 10px;
      font-size: 10pt;
    }}
    th {{
      background-color: #f1f5f9;
      font-weight: 600;
    }}
    ul, ol {{
      margin-bottom: 0.9em;
      padding-left: 25px;
    }}
    li {{
      margin-bottom: 0.3em;
    }}
    blockquote {{
      border-left: 4px solid #cbd5e1;
      padding-left: 12px;
      margin: 12px 0;
      color: #475569;
      font-style: italic;
    }}
  </style>
</head>
<body>
  <h1>{}</h1>
  {}
</body>
</html>"#,
        escape_html(&title),
        escape_html(&title),
        body_content
    )
}

fn resolve_cloud_url(
    parsed: &reqwest::Url,
    raw_url: &str,
    requested_target: Option<&str>,
) -> String {
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();

    // 1. Google Drive (file, open, uc)
    if host == "drive.google.com" {
        if let Some(segments) = parsed.path_segments() {
            let parts: Vec<&str> = segments.collect();
            if parts.len() >= 3 && parts[0] == "file" && parts[1] == "d" {
                return format!(
                    "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
                    parts[2]
                );
            }
        }
        if let Some(id) = parsed
            .query_pairs()
            .find(|(k, _)| k == "id")
            .map(|(_, v)| v)
        {
            return format!(
                "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
                id
            );
        }
    }

    // 2. Google Docs / Sheets / Slides
    if host == "docs.google.com" {
        if let Some(segments) = parsed.path_segments() {
            let parts: Vec<&str> = segments.collect();
            if parts.len() >= 3 && parts[0] == "document" && parts[1] == "d" {
                let fmt = if requested_target == Some("docx") {
                    "docx"
                } else {
                    "pdf"
                };
                return format!(
                    "https://docs.google.com/document/d/{}/export?format={fmt}",
                    parts[2]
                );
            } else if parts.len() >= 3 && parts[0] == "spreadsheets" && parts[1] == "d" {
                let fmt = if requested_target == Some("xlsx") {
                    "xlsx"
                } else {
                    "pdf"
                };
                return format!(
                    "https://docs.google.com/spreadsheets/d/{}/export?format={fmt}",
                    parts[2]
                );
            } else if parts.len() >= 3 && parts[0] == "presentation" && parts[1] == "d" {
                let fmt = if requested_target == Some("pptx") {
                    "pptx"
                } else {
                    "pdf"
                };
                return format!(
                    "https://docs.google.com/presentation/d/{}/export?format={fmt}",
                    parts[2]
                );
            }
        }
    }

    // 3. Dropbox (force direct binary download)
    if host == "dropbox.com" || host == "www.dropbox.com" {
        let mut u = parsed.clone();
        u.set_query(Some("dl=1"));
        return u.to_string();
    }

    // 4. Box.com shared link
    if host == "app.box.com" || host == "box.com" {
        if let Some(segments) = parsed.path_segments() {
            let parts: Vec<&str> = segments.collect();
            if parts.len() >= 2 && parts[0] == "s" {
                return format!(
                    "https://app.box.com/index.php?rm=box_download_shared_file&shared_name={}",
                    parts[1]
                );
            }
        }
    }

    // 5. GitHub raw links
    if host == "github.com" {
        if let Some(segments) = parsed.path_segments() {
            let parts: Vec<&str> = segments.collect();
            if parts.len() >= 4 && (parts[2] == "blob" || parts[2] == "raw") {
                let owner = parts[0];
                let repo = parts[1];
                let branch_and_path = parts[3..].join("/");
                return format!(
                    "https://raw.githubusercontent.com/{owner}/{repo}/{branch_and_path}"
                );
            }
        }
    }

    // 6. OneDrive / SharePoint
    if host.ends_with("onedrive.live.com") || host.ends_with("sharepoint.com") {
        let mut u = parsed.clone();
        let mut pairs: Vec<(String, String)> = u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !pairs.iter().any(|(k, _)| k == "download") {
            pairs.push(("download".to_string(), "1".to_string()));
        }
        let query_str = pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        u.set_query(Some(&query_str));
        return u.to_string();
    }

    raw_url.to_string()
}

fn extract_embedded_document_url(html: &str, base_url: &reqwest::Url) -> Option<String> {
    // Google Presentation embed
    if let Some(pos) = html.find("docs.google.com/presentation/d/") {
        let rest = &html[pos..];
        let id_part = &rest[31..];
        if let Some(end) = id_part
            .find(|c: char| c == '/' || c == '"' || c == '\'' || c == '?' || c == '&' || c == ' ')
        {
            let id = &id_part[..end];
            return Some(format!(
                "https://docs.google.com/presentation/d/{id}/export?format=pptx"
            ));
        }
    }

    // Google Docs embed
    if let Some(pos) = html.find("docs.google.com/document/d/") {
        let rest = &html[pos..];
        let id_part = &rest[27..];
        if let Some(end) = id_part
            .find(|c: char| c == '/' || c == '"' || c == '\'' || c == '?' || c == '&' || c == ' ')
        {
            let id = &id_part[..end];
            return Some(format!(
                "https://docs.google.com/document/d/{id}/export?format=docx"
            ));
        }
    }

    // SpeakerDeck S3 PDF presentation links
    if let Some(pos) = html.find("https://speakerd.s3.amazonaws.com/") {
        let rest = &html[pos..];
        if let Some(end) = rest.find(".pdf") {
            return Some(rest[..end + 4].to_string());
        }
    }

    // Scan for iframe/embed/object/a links containing supported document extensions
    let doc_exts = [
        ".pdf", ".docx", ".doc", ".pptx", ".ppt", ".wps", ".xlsx", ".xls",
    ];
    for ext in doc_exts {
        let mut search_from = 0;
        while let Some(idx) = html[search_from..].find(ext) {
            let abs_idx = search_from + idx;
            let preceding = &html[..abs_idx];
            let quote_idx =
                preceding.rfind(|c| c == '"' || c == '\'' || c == '=' || c == '(' || c == ' ');
            if let Some(start_delim) = quote_idx {
                let candidate = &html[start_delim + 1..abs_idx + ext.len()];
                let trimmed = candidate.trim_matches(|c| {
                    c == '"' || c == '\'' || c == '<' || c == '>' || c == '(' || c == ')'
                });
                if !trimmed.is_empty()
                    && (trimmed.starts_with("http://")
                        || trimmed.starts_with("https://")
                        || trimmed.starts_with('/')
                        || trimmed.starts_with("./"))
                {
                    if let Ok(resolved) = base_url.join(trimmed) {
                        return Some(resolved.to_string());
                    }
                }
            }
            search_from = abs_idx + ext.len();
        }
    }
    None
}

fn detect_supported_document_format(
    bytes: &[u8],
    headers: &reqwest::header::HeaderMap,
    url: &reqwest::Url,
) -> Option<(&'static str, &'static str)> {
    // 1. PDF magic bytes (%PDF-) anywhere in first 1024 bytes
    if bytes.windows(5).take(1024).any(|w| w == b"%PDF-") {
        return Some(("pdf", "PDF"));
    }

    let mut ext_hint = "";
    if let Some(segments) = url.path_segments() {
        if let Some(last) = segments.last() {
            if let Some(dot) = last.rfind('.') {
                ext_hint = &last[dot + 1..];
            }
        }
    }
    if let Some(cd) = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(idx) = cd.find("filename=") {
            let part = cd[idx + 9..].trim_matches(|c| c == '"' || c == ';' || c == ' ');
            if let Some(dot) = part.rfind('.') {
                ext_hint = &part[dot + 1..];
            }
        }
    }

    let ct = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();

    // 2. Zip-based Office formats (DOCX, PPTX, XLSX)
    if bytes.starts_with(b"PK\x03\x04") {
        let inspect_len = bytes.len().min(8192);
        let prefix = &bytes[..inspect_len];

        let has_word = prefix.windows(5).any(|w| w == b"word/");
        let has_ppt = prefix.windows(4).any(|w| w == b"ppt/");
        let has_xl = prefix.windows(3).any(|w| w == b"xl/");

        if has_ppt
            || ct.contains("presentation")
            || ct.contains("powerpoint")
            || ext_hint.eq_ignore_ascii_case("pptx")
        {
            return Some(("pptx", "PowerPoint"));
        }
        if has_xl
            || ct.contains("sheet")
            || ct.contains("excel")
            || ext_hint.eq_ignore_ascii_case("xlsx")
        {
            return Some(("xlsx", "Excel"));
        }
        if has_word
            || ct.contains("word")
            || ct.contains("document")
            || ext_hint.eq_ignore_ascii_case("docx")
        {
            return Some(("docx", "Word"));
        }
        if ext_hint.eq_ignore_ascii_case("wps") || ext_hint.eq_ignore_ascii_case("wpt") {
            return Some(("wps", "WPS"));
        }

        return Some(("docx", "Word"));
    }

    // 3. OLE Compound Document (DOC, PPT, XLS, WPS)
    if bytes.starts_with(b"\xD0\xCF\x11\xE0") {
        let inspect_len = bytes.len().min(8192);
        let prefix = &bytes[..inspect_len];

        let has_ppt = prefix.windows(10).any(|w| w == b"PowerPoint");
        let has_xl = prefix.windows(8).any(|w| w == b"Workbook");
        let has_word = prefix.windows(12).any(|w| w == b"WordDocument");

        if has_ppt || ct.contains("powerpoint") || ext_hint.eq_ignore_ascii_case("ppt") {
            return Some(("ppt", "PowerPoint"));
        }
        if has_xl || ct.contains("excel") || ext_hint.eq_ignore_ascii_case("xls") {
            return Some(("xls", "Excel"));
        }
        if ext_hint.eq_ignore_ascii_case("wps") || ext_hint.eq_ignore_ascii_case("wpt") {
            return Some(("wps", "WPS"));
        }
        if has_word || ct.contains("word") || ext_hint.eq_ignore_ascii_case("doc") {
            return Some(("doc", "Word"));
        }
        return Some(("doc", "Word"));
    }

    // 4. RTF
    if bytes.starts_with(b"{\\rtf") {
        return Some(("rtf", "Word"));
    }

    // 5. WPS specific extensions
    if ext_hint.eq_ignore_ascii_case("wps")
        || ext_hint.eq_ignore_ascii_case("wpt")
        || ext_hint.eq_ignore_ascii_case("dps")
        || ext_hint.eq_ignore_ascii_case("et")
    {
        return Some(("wps", "WPS"));
    }

    // 6. HTML webpage or document
    let prefix_sample = &bytes[..bytes.len().min(1024)];
    let prefix_lower = String::from_utf8_lossy(prefix_sample).to_ascii_lowercase();
    if prefix_lower.contains("<!doctype html")
        || prefix_lower.contains("<html")
        || prefix_lower.contains("<head")
        || prefix_lower.contains("<body")
        || ext_hint.eq_ignore_ascii_case("html")
        || ext_hint.eq_ignore_ascii_case("htm")
        || ct.contains("text/html")
    {
        return Some(("html", "HTML"));
    }

    None
}

async fn create_job_from_url(
    State(state): State<AppState>,
    Json(payload): Json<CreateJobFromUrlRequest>,
) -> Result<Json<CreateJobResponse>, ApiError> {
    let raw_url = payload.url.trim();
    if raw_url.is_empty() {
        return Err(ApiError::bad_request("URL cannot be empty"));
    }

    let parsed = reqwest::Url::parse(raw_url)
        .map_err(|e| ApiError::bad_request(format!("invalid URL: {e}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request("URL must use http or https scheme"));
    }

    // Smart link conversions (e.g. Google Drive, Google Docs, Dropbox, OneDrive, Box, GitHub)
    let mut fetch_url = resolve_cloud_url(&parsed, raw_url, payload.target.as_deref());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) NycPdfWord/1.0")
        .build()
        .map_err(|e| ApiError::internal(format!("HTTP client error: {e}")))?;

    // Handle presentations directly (SlideShare, SlideEgg, Slidesgo)
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let is_slideshare = host.contains("slideshare.net");
    let is_slideegg = host.contains("slideegg.com");
    let is_slidesgo = host.contains("slidesgo.com");

    if is_slideshare || is_slideegg || is_slidesgo {
        let (slide_title, slides) = if is_slideshare {
            fetch_slideshare_presentation(&client, raw_url).await?
        } else if is_slideegg {
            fetch_slideegg_presentation(&client, raw_url).await?
        } else {
            fetch_slidesgo_presentation(&client, raw_url).await?
        };

        let target = match payload.target.as_deref() {
            Some("docx") => TargetFormat::Docx,
            Some("pptx") => TargetFormat::Pptx,
            Some("pdf") => TargetFormat::Pdf,
            Some("auto") | None | Some("") => {
                if is_slideegg || is_slidesgo {
                    TargetFormat::Pptx
                } else {
                    TargetFormat::Pdf
                }
            }
            _ => TargetFormat::Pdf,
        };

        let id = Uuid::new_v4().simple().to_string();
        let job_dir = state.jobs_dir.join(&id);
        tokio::fs::create_dir_all(&job_dir)
            .await
            .map_err(ApiError::from_io)?;

        let output_name = format!("{}.{}", safe_stem(&slide_title), target.extension());
        let output_path = job_dir.join(format!("output.{}", target.extension()));

        let job = Job {
            id: id.clone(),
            status: JobStatus::Queued,
            input_name: format!("{slide_title}.slides"),
            output_name,
            output_path: Some(output_path.clone()),
            error: None,
            created: Instant::now(),
        };

        state.jobs.lock().await.insert(id.clone(), job);

        let job_state = state.clone();
        let job_id = id.clone();

        tokio::spawn(async move {
            let permit = match job_state.semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return,
            };

            {
                let mut jobs = job_state.jobs.lock().await;
                if let Some(job) = jobs.get_mut(&job_id) {
                    job.status = JobStatus::Processing;
                }
            }

            let soffice = job_state.soffice.clone();
            let pdfium = job_state.pdfium.clone();
            let timeout = job_state.convert_timeout;
            let output = output_path.clone();

            let result = tokio::task::spawn_blocking(move || {
                let options = ConvertOptions {
                    soffice_path: soffice,
                    pdfium_dir: pdfium,
                    timeout: Some(timeout),
                    ..Default::default()
                };
                pdfword_core::slides_to_document(&slides, &output, target, &options)
            })
            .await;

            let mut jobs = job_state.jobs.lock().await;
            if let Some(job) = jobs.get_mut(&job_id) {
                match result {
                    Ok(Ok(())) => {
                        job.status = JobStatus::Done;
                        job.error = None;
                    }
                    Ok(Err(error)) => {
                        job.status = JobStatus::Failed;
                        job.error = Some(error.to_string());
                    }
                    Err(error) => {
                        job.status = JobStatus::Failed;
                        job.error = Some(format!("conversion task failed: {error}"));
                    }
                }

                if job.status == JobStatus::Failed {
                    if let Some(directory) = job.output_path.as_deref().and_then(FsPath::parent) {
                        let _ = std::fs::remove_dir_all(directory);
                    }
                }
            }

            drop(jobs);
            drop(permit);
        });

        state.record_stats(payload.uid.as_deref(), true).await;

        return Ok(Json(CreateJobResponse { id }));
    }

    let response = client
        .get(&fetch_url)
        .send()
        .await
        .map_err(|e| ApiError::bad_request(format!("failed to fetch file from URL: {e}")))?;

    if !response.status().is_success() {
        return Err(ApiError::bad_request(format!(
            "remote server returned status {}",
            response.status()
        )));
    }

    let mut headers = response.headers().clone();

    if let Some(len) = response.content_length() {
        if len as usize > state.max_upload {
            return Err(ApiError::payload_too_large());
        }
    }

    let mut bytes = response
        .bytes()
        .await
        .map_err(|e| ApiError::bad_request(format!("could not read response body: {e}")))?;

    if bytes.len() > state.max_upload {
        return Err(ApiError::payload_too_large());
    }

    if bytes.is_empty() {
        return Err(ApiError::bad_request("fetched file is empty (0 bytes)"));
    }

    // Check if the link returned an HTML webpage or error instead of a binary document
    let is_html = bytes.starts_with(b"<!DOCTYPE")
        || bytes.starts_with(b"<!doctype")
        || bytes.starts_with(b"<html")
        || bytes.starts_with(b"<HTML")
        || bytes.starts_with(b"<head")
        || bytes.starts_with(b"<HEAD")
        || bytes.starts_with(b"<?xml")
        || bytes.starts_with(b"{\"error\"");

    if is_html {
        // Try to scan for embedded document URLs (e.g. SpeakerDeck, iframe/embed, direct PDF/DOCX links)
        let html_str = String::from_utf8_lossy(&bytes);
        if let Some(embedded_url) = extract_embedded_document_url(&html_str, &parsed) {
            tracing::info!("Found embedded document URL: {embedded_url}");
            if let Ok(embed_resp) = client.get(&embedded_url).send().await {
                if embed_resp.status().is_success() {
                    headers = embed_resp.headers().clone();
                    if let Ok(embed_bytes) = embed_resp.bytes().await {
                        if !embed_bytes.is_empty() && embed_bytes.len() <= state.max_upload {
                            bytes = embed_bytes;
                            fetch_url = embedded_url;
                        }
                    }
                }
            }
        }
    }

    let parsed_final = reqwest::Url::parse(&fetch_url).unwrap_or_else(|_| parsed.clone());

    // Verify format: PowerPoint, Word Docs, WPS, PDF, Sheets, and HTML webpages are accepted
    let (input_extension, _format_label) = match detect_supported_document_format(
        &bytes,
        &headers,
        &parsed_final,
    ) {
        Some((ext, label)) => (ext.to_string(), label),
        None => {
            return Err(ApiError::bad_request(
                "Unsupported file type. Only PowerPoint (.pptx, .ppt), Word (.docx, .doc), WPS (.wps), PDF (.pdf), Excel (.xlsx, .xls), and Webpages (.html) are supported for conversion."
            ));
        }
    };

    let mut detected_name: Option<String> = None;

    if let Some(cd) = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(idx) = cd.find("filename=") {
            let part = &cd[idx + 9..];
            let raw_name = part.trim_matches(|c| c == '"' || c == ';' || c == ' ');
            if !raw_name.is_empty() {
                detected_name = Some(raw_name.to_string());
            }
        }
    }

    if detected_name.is_none() {
        if let Some(segments) = parsed_final.path_segments() {
            if let Some(last_seg) = segments.last() {
                if last_seg.contains('.') {
                    detected_name = Some(last_seg.replace("%20", " "));
                }
            }
        }
    }

    if detected_name.is_none() && input_extension == "html" {
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
        if let Some(start) = text.find("<title>") {
            let rest = &text[start + 7..];
            if let Some(end) = rest.find("</title>") {
                let title = rest[..end].trim();
                if !title.is_empty() {
                    detected_name = Some(format!("{}.html", safe_stem(title)));
                }
            }
        }
        if detected_name.is_none() {
            if let Some(host) = parsed_final.host_str() {
                detected_name = Some(format!("{host}.html"));
            }
        }
    }

    let input_name = detected_name.unwrap_or_else(|| format!("download.{input_extension}"));

    // Intelligent target format selection: never fails if input matches target format
    let target = match payload.target.as_deref() {
        Some("pdf") => {
            if input_extension == "pdf" {
                TargetFormat::Docx
            } else {
                TargetFormat::Pdf
            }
        }
        Some("docx") => {
            if input_extension == "docx" || input_extension == "doc" {
                TargetFormat::Pdf
            } else {
                TargetFormat::Docx
            }
        }
        Some("pptx") => TargetFormat::Pptx,
        Some("xlsx") => TargetFormat::Xlsx,
        Some("auto") | None | Some("") => {
            if input_extension == "pdf" {
                TargetFormat::Docx
            } else {
                TargetFormat::Pdf
            }
        }
        _ => return Err(ApiError::bad_request("invalid target format")),
    };

    tracing::info!(
        "create_job_from_url: input_name={}, ext={}, target={:?}",
        input_name,
        input_extension,
        target
    );

    let fidelity = if target == TargetFormat::Docx && input_extension == "pdf" {
        match payload.fidelity.as_deref() {
            None | Some("editable") => Fidelity::Editable,
            Some("exact") => Fidelity::ExactLook,
            Some(_) => {
                return Err(ApiError::bad_request("fidelity must be editable or exact"));
            }
        }
    } else {
        Fidelity::Editable
    };

    let id = Uuid::new_v4().simple().to_string();
    let job_dir = state.jobs_dir.join(&id);
    tokio::fs::create_dir_all(&job_dir)
        .await
        .map_err(ApiError::from_io)?;

    if input_extension == "html" {
        let raw_html = String::from_utf8_lossy(&bytes);
        let sanitized = sanitize_and_inline_html(&client, &raw_html, &parsed_final).await;
        bytes = axum::body::Bytes::from(sanitized.into_bytes());
    }

    let input_path = job_dir.join(format!("input.{input_extension}"));
    let output_path = job_dir.join(format!("output.{}", target.extension()));
    tokio::fs::write(&input_path, &bytes)
        .await
        .map_err(ApiError::from_io)?;

    let output_name = format!("{}.{}", safe_stem(&input_name), target.extension());
    let job = Job {
        id: id.clone(),
        status: JobStatus::Queued,
        input_name,
        output_name,
        output_path: Some(output_path.clone()),
        error: None,
        created: Instant::now(),
    };

    state.jobs.lock().await.insert(id.clone(), job);

    let job_state = state.clone();
    let job_id = id.clone();

    tokio::spawn(async move {
        let permit = match job_state.semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };

        {
            let mut jobs = job_state.jobs.lock().await;
            if let Some(job) = jobs.get_mut(&job_id) {
                job.status = JobStatus::Processing;
            }
        }

        let soffice = job_state.soffice.clone();
        let pdfium = job_state.pdfium.clone();
        let timeout = job_state.convert_timeout;
        let exact_look_dpi = job_state.exact_look_dpi;
        let input = input_path.clone();
        let output = output_path.clone();

        let result = tokio::task::spawn_blocking(move || {
            let options = ConvertOptions {
                soffice_path: soffice,
                pdfium_dir: pdfium,
                timeout: Some(timeout),
                fidelity,
                exact_look_dpi,
            };
            pdfword_core::convert(&input, &output, target, &options)
        })
        .await;

        let mut jobs = job_state.jobs.lock().await;
        if let Some(job) = jobs.get_mut(&job_id) {
            match result {
                Ok(Ok(())) => {
                    job.status = JobStatus::Done;
                    job.error = None;
                }
                Ok(Err(error)) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(error.to_string());
                }
                Err(error) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(format!("conversion task failed: {error}"));
                }
            }

            if job.status == JobStatus::Failed {
                if let Some(directory) = job.output_path.as_deref().and_then(FsPath::parent) {
                    let _ = std::fs::remove_dir_all(directory);
                }
            }
        }

        drop(jobs);
        drop(permit);
    });

    state.record_stats(payload.uid.as_deref(), true).await;

    Ok(Json(CreateJobResponse { id }))
}

async fn get_stats(State(state): State<AppState>) -> Json<StatsResponse> {
    Json(state.read_stats().await)
}

async fn ping_stats(
    State(state): State<AppState>,
    Json(payload): Json<PingRequest>,
) -> Json<StatsResponse> {
    Json(state.record_stats(payload.uid.as_deref(), false).await)
}

async fn get_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    let jobs = state.jobs.lock().await;
    let job = jobs
        .get(&id)
        .ok_or_else(|| ApiError::not_found("job not found"))?;

    Ok(Json(job.view()))
}

async fn download(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (status, path, name) = {
        let jobs = state.jobs.lock().await;
        let job = jobs
            .get(&id)
            .ok_or_else(|| ApiError::not_found("job not found"))?;

        (job.status, job.output_path.clone(), job.output_name.clone())
    };

    if status != JobStatus::Done {
        return Err(ApiError::bad_request("job is not finished yet"));
    }

    let path = path.ok_or_else(|| ApiError::internal("job has no output file"))?;
    let bytes = tokio::fs::read(&path).await.map_err(ApiError::from_io)?;

    let mime = if name.ends_with(".pdf") {
        "application/pdf"
    } else if name.ends_with(".pptx") {
        "application/vnd.openxmlformats-officedocument.presentationml.presentation"
    } else if name.ends_with(".xlsx") {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    } else {
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    };

    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));

    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }

    Ok(response)
}

fn spawn_cleanup(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(300)).await;

            let expired: Vec<String> = {
                let jobs = state.jobs.lock().await;
                let now = Instant::now();

                jobs.iter()
                    .filter(|(_, job)| now.duration_since(job.created) > state.job_ttl)
                    .map(|(id, _)| id.clone())
                    .collect()
            };

            for id in expired {
                let directory = {
                    let mut jobs = state.jobs.lock().await;
                    jobs.remove(&id)
                        .and_then(|job| job.output_path)
                        .and_then(|path| path.parent().map(FsPath::to_path_buf))
                };

                if let Some(directory) = directory {
                    let _ = tokio::fs::remove_dir_all(directory).await;
                }
            }
        }
    });
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_f32(name: &str, default: f32) -> f32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(default)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let work_root = env_path("WORK_DIR").unwrap_or_else(|| std::env::temp_dir().join("pdfword"));
    let jobs_dir = work_root.join("jobs");
    std::fs::create_dir_all(&jobs_dir).expect("could not create the work directory");

    let max_upload_mb = env_usize("MAX_UPLOAD_MB", 25);

    let stats_file = env_path("STATS_FILE").unwrap_or_else(|| work_root.join("stats.json"));
    if let Some(parent) = stats_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut local_stats: UserStats = if stats_file.is_file() {
        match std::fs::read_to_string(&stats_file) {
            Ok(content) => match serde_json::from_str(&content) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        "could not parse {}: {error}; starting from defaults",
                        stats_file.display()
                    );
                    UserStats::default()
                }
            },
            Err(error) => {
                tracing::warn!(
                    "could not read {}: {error}; starting from defaults",
                    stats_file.display()
                );
                UserStats::default()
            }
        }
    } else {
        UserStats::default()
    };

    let base_user_count = env_usize("BASE_USER_COUNT", 0);
    if base_user_count > local_stats.base_count {
        local_stats.base_count = base_user_count;
    }

    let remote_stats = UpstashStatsStore::from_env().map(Arc::new);
    let mut stats_cache = StatsCache {
        local: local_stats,
        remote_users: 0,
        remote_conversions: 0,
        last_remote_sync: None,
    };

    if let Some(ref store) = remote_stats {
        match store.fetch_counts().await {
            Ok((remote_users, remote_conversions)) => {
                stats_cache.remote_users = remote_users;
                stats_cache.remote_conversions = remote_conversions;
                stats_cache.last_remote_sync = Some(Instant::now());
                tracing::info!(
                    "persistent Upstash Redis stats enabled (users={}, conversions={})",
                    stats_cache.total_users(),
                    stats_cache.total_conversions()
                );
            }
            Err(error) => {
                tracing::warn!("Upstash Redis stats configured but initial fetch failed: {error}");
            }
        }
    } else {
        tracing::info!(
            "stats stored locally at {} (set UPSTASH_REDIS_REST_URL & UPSTASH_REDIS_REST_TOKEN or mount a persistent volume for cloud hosts)",
            stats_file.display()
        );
    }

    let state = AppState {
        jobs: Arc::new(Mutex::new(HashMap::new())),
        jobs_dir: Arc::new(jobs_dir),
        semaphore: Arc::new(Semaphore::new(env_usize("MAX_CONCURRENT", 2))),
        max_upload: max_upload_mb * 1024 * 1024,
        job_ttl: Duration::from_secs(env_usize("JOB_TTL_SECS", 3600) as u64),
        convert_timeout: Duration::from_secs(env_usize("CONVERT_TIMEOUT_SECS", 120) as u64),
        soffice: env_path("SOFFICE_PATH"),
        pdfium: env_path("PDFIUM_PATH"),
        exact_look_dpi: env_f32("EXACT_LOOK_DPI", DEFAULT_EXACT_LOOK_DPI),
        stats: Arc::new(Mutex::new(stats_cache)),
        stats_file: Arc::new(stats_file),
        remote_stats,
    };

    spawn_cleanup(state.clone());

    let app = Router::new()
        .route("/", get(index))
        .route("/favicon.ico", get(favicon))
        .route("/favicon.png", get(favicon))
        .route("/static/favicon.png", get(favicon))
        .route("/static/favicon.ico", get(favicon))
        .route("/static/style.css", get(stylesheet))
        .route("/static/app.js", get(script))
        .route("/static/{file}", get(static_asset))
        .route("/healthz", get(health))
        .route("/api/stats", get(get_stats))
        .route("/api/stats/ping", post(ping_stats))
        .route("/api/jobs", post(create_job))
        .route("/api/jobs/url", post(create_job_from_url))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/jobs/{id}/download", get(download))
        .layer(DefaultBodyLimit::max(state.max_upload + 1024 * 1024))
        .with_state(state);

    let bind = std::env::var("BIND_ADDR")
        .ok()
        .or_else(|| std::env::var("PORT").ok().map(|p| format!("0.0.0.0:{p}")))
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let address: SocketAddr = bind.parse().expect("invalid BIND_ADDR");
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .expect("could not bind the listener");

    tracing::info!("pdfword listening on http://{address}");
    axum::serve(listener, app).await.expect("server error");
}
