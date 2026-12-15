//! The upload queue: one file at a time, in chunks, with the tárhely's resumable protocol
//! (init → chunk PUTs with SHA-256 → complete). Network hiccups are retried with backoff;
//! an expired access token is refreshed once and the request repeated.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::auth::{Auth, AuthError};

const MAX_ATTEMPTS: u32 = 6;
const PROGRESS_EVERY: Duration = Duration::from_millis(80);
/// Finished rows kept in the list.
const KEEP_FINISHED: usize = 40;

#[derive(Clone)]
pub struct Job {
    path: PathBuf,
    name: String,
    size: u64,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Uploading,
    Done,
    Failed,
}

/// One row of the window's list.
#[derive(Clone, Serialize)]
pub struct Item {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub state: State,
    pub sent: u64,
    pub reason: Option<String>,
}

/// What the window shows; sent as the `progress` event.
#[derive(Clone, Serialize, Default)]
pub struct Snapshot {
    pub busy: bool,
    /// Newest first.
    pub items: Vec<Item>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    queue: VecDeque<(u64, Job)>,
    /// Kept for "Újra".
    failed_jobs: Vec<(u64, Job)>,
    items: Vec<Item>,
    running: bool,
}

impl Inner {
    fn item(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.id == id)
    }
}

pub struct Uploader {
    inner: Mutex<Inner>,
    auth: Arc<Auth>,
    http: reqwest::Client,
    emit: Box<dyn Fn(Snapshot) + Send + Sync>,
}

enum Failed {
    /// Stop the whole queue (signed out).
    Auth,
    File(String),
}

impl Uploader {
    pub fn new(
        auth: Arc<Auth>,
        http: reqwest::Client,
        emit: impl Fn(Snapshot) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Uploader {
            inner: Mutex::new(Inner::default()),
            auth,
            http,
            emit: Box::new(emit),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock().unwrap();
        Snapshot {
            busy: inner.running,
            items: inner.items.iter().rev().cloned().collect(),
        }
    }

    /// Queue dropped or picked paths. Folders are walked; hidden files and links are skipped.
    pub fn add(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let mut jobs = Vec::new();
        for path in paths {
            collect(&path, &mut jobs, 0);
        }
        if jobs.is_empty() {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            for job in jobs {
                inner.next_id += 1;
                let id = inner.next_id;
                inner.items.push(Item {
                    id,
                    name: job.name.clone(),
                    size: job.size,
                    state: State::Queued,
                    sent: 0,
                    reason: None,
                });
                inner.queue.push_back((id, job));
            }
            trim(&mut inner);
        }
        self.start();
    }

    /// Put the failed files back in the queue.
    pub fn retry(self: &Arc<Self>) {
        {
            let mut inner = self.inner.lock().unwrap();
            let jobs = std::mem::take(&mut inner.failed_jobs);
            if jobs.is_empty() {
                return;
            }
            for (id, job) in jobs {
                if let Some(item) = inner.item(id) {
                    item.state = State::Queued;
                    item.sent = 0;
                    item.reason = None;
                }
                inner.queue.push_back((id, job));
            }
        }
        self.start();
    }

    /// Clear the finished rows from the list.
    pub fn clear(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner
                .items
                .retain(|item| matches!(item.state, State::Queued | State::Uploading));
            inner.failed_jobs.clear();
        }
        self.publish();
    }

    fn start(self: &Arc<Self>) {
        let spawn = {
            let mut inner = self.inner.lock().unwrap();
            !std::mem::replace(&mut inner.running, true)
        };
        self.publish();
        if spawn {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn(async move { this.run().await });
        }
    }

    fn publish(&self) {
        (self.emit)(self.snapshot());
    }

    async fn run(self: Arc<Self>) {
        loop {
            let (id, job) = {
                let mut inner = self.inner.lock().unwrap();
                match inner.queue.pop_front() {
                    Some((id, job)) => {
                        if let Some(item) = inner.item(id) {
                            item.state = State::Uploading;
                        }
                        (id, job)
                    }
                    None => {
                        inner.running = false;
                        break;
                    }
                }
            };
            self.publish();
            let result = self.upload(id, &job).await;
            {
                let mut inner = self.inner.lock().unwrap();
                match result {
                    Ok(()) => {
                        if let Some(item) = inner.item(id) {
                            item.state = State::Done;
                            item.sent = item.size;
                        }
                    }
                    Err(Failed::File(reason)) => fail(&mut inner, id, job, reason),
                    Err(Failed::Auth) => {
                        // Signed out: everything left waits for the next sign-in.
                        let reason = "Jelentkezz be újra".to_string();
                        fail(&mut inner, id, job, reason.clone());
                        let rest: Vec<(u64, Job)> = inner.queue.drain(..).collect();
                        for (id, job) in rest {
                            fail(&mut inner, id, job, reason.clone());
                        }
                    }
                }
                trim(&mut inner);
            }
            self.publish();
        }
        self.publish();
    }

    fn progress(&self, id: u64, sent: u64, last: &mut Instant) {
        if let Some(item) = self.inner.lock().unwrap().item(id) {
            item.sent = sent;
        }
        if last.elapsed() >= PROGRESS_EVERY {
            *last = Instant::now();
            self.publish();
        }
    }

    async fn upload(&self, id: u64, job: &Job) -> Result<(), Failed> {
        if job.size == 0 {
            return Err(Failed::File("Üres fájl".into()));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Init {
            public_id: String,
            chunk_size_bytes: u64,
            total_chunks: u64,
        }
        #[derive(Deserialize)]
        struct InitResponse {
            upload: Init,
        }
        let base = format!("{}/api/v1/desktop/uploads", self.auth.api);
        let body = serde_json::json!({ "name": job.name, "sizeBytes": job.size });
        let init: InitResponse = self
            .call(|http, token| {
                http.post(format!("{base}/init"))
                    .bearer_auth(token)
                    .json(&body)
            })
            .await?
            .json()
            .await
            .map_err(|_| Failed::File("Hibás válasz".into()))?;
        let upload = init.upload;

        let mut file = tokio::fs::File::open(&job.path)
            .await
            .map_err(|_| Failed::File("Nem olvasható".into()))?;
        let mut last = Instant::now();
        let mut sent = 0u64;
        for index in 0..upload.total_chunks {
            let offset = index * upload.chunk_size_bytes;
            let length = upload.chunk_size_bytes.min(job.size - offset) as usize;
            let mut chunk = vec![0u8; length];
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|_| Failed::File("Nem olvasható".into()))?;
            file.read_exact(&mut chunk)
                .await
                .map_err(|_| Failed::File("Közben megváltozott".into()))?;
            let checksum = hex::encode(Sha256::digest(&chunk));
            let chunk = bytes::Bytes::from(chunk);
            let url = format!("{base}/{}/chunks/{index}", upload.public_id);
            self.call(|http, token| {
                http.put(&url)
                    .bearer_auth(token)
                    .header("content-type", "application/octet-stream")
                    .header("x-checksum-sha256", &checksum)
                    .body(chunk.clone())
            })
            .await?;
            sent += length as u64;
            self.progress(id, sent, &mut last);
        }

        let url = format!("{base}/{}/complete", upload.public_id);
        self.call(|http, token| {
            http.post(&url)
                .bearer_auth(token)
                .json(&serde_json::json!({}))
        })
        .await?;
        Ok(())
    }

    /// One API call with retries: backoff on network errors, 429 and 5xx; one token refresh on 401.
    async fn call(
        &self,
        build: impl Fn(&reqwest::Client, &str) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Failed> {
        let mut refreshed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = match self.auth.token(false).await {
                Ok(token) => token,
                Err(AuthError::SignedOut) => return Err(Failed::Auth),
                Err(_) if attempt < MAX_ATTEMPTS => {
                    backoff(attempt).await;
                    continue;
                }
                Err(error) => return Err(Failed::File(error.to_string())),
            };
            let response = match build(&self.http, &token).send().await {
                Ok(response) => response,
                Err(_) if attempt < MAX_ATTEMPTS => {
                    backoff(attempt).await;
                    continue;
                }
                Err(_) => return Err(Failed::File("Nincs kapcsolat".into())),
            };
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED && !refreshed {
                refreshed = true;
                match self.auth.token(true).await {
                    Ok(_) => continue,
                    Err(AuthError::SignedOut) => return Err(Failed::Auth),
                    Err(error) => return Err(Failed::File(error.to_string())),
                }
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(Failed::Auth);
            }
            if (status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                && status != reqwest::StatusCode::INSUFFICIENT_STORAGE
                && attempt < MAX_ATTEMPTS
            {
                backoff(attempt).await;
                continue;
            }
            return Err(Failed::File(reason_of(response).await));
        }
    }
}

async fn backoff(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(600 * 2u64.pow(attempt.min(5)))).await;
}

/// The API's error code in a few words.
async fn reason_of(response: reqwest::Response) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        code: String,
    }
    let status = response.status();
    let code = response
        .json::<Body>()
        .await
        .map(|body| body.error.code)
        .unwrap_or_default();
    match code.as_str() {
        "FILE_TOO_LARGE" => "Túl nagy fájl",
        "QUOTA_FILES" | "QUOTA_STORAGE" | "INSUFFICIENT_SERVER_STORAGE" => "Betelt a tárhely",
        "INVALID_FILE_TYPE" => "Nem támogatott típus",
        "INVALID_FILENAME" => "Érvénytelen fájlnév",
        "CHECKSUM_MISMATCH" | "UPLOAD_INCOMPLETE" => "Sérült átvitel",
        "RATE_LIMITED" | "TOO_MANY_CONCURRENT" => "Túl sok kérés",
        _ if status.is_server_error() => "A szerver nem válaszol",
        _ => "Nem sikerült",
    }
    .to_string()
}

fn fail(inner: &mut Inner, id: u64, job: Job, reason: String) {
    if let Some(item) = inner.item(id) {
        item.state = State::Failed;
        item.reason = Some(reason);
    }
    inner.failed_jobs.push((id, job));
}

/// Keep the list short: the oldest finished rows go first.
fn trim(inner: &mut Inner) {
    let finished = inner
        .items
        .iter()
        .filter(|item| matches!(item.state, State::Done | State::Failed))
        .count();
    let mut excess = finished.saturating_sub(KEEP_FINISHED);
    if excess == 0 {
        return;
    }
    let mut dropped = Vec::new();
    inner.items.retain(|item| {
        if excess > 0 && matches!(item.state, State::Done | State::Failed) {
            excess -= 1;
            dropped.push(item.id);
            return false;
        }
        true
    });
    inner.failed_jobs.retain(|(id, _)| !dropped.contains(id));
}

fn collect(path: &Path, jobs: &mut Vec<Job>, depth: usize) {
    let Some(name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return;
    };
    if name.starts_with('.') || depth > 16 {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        // A macOS bundle (Keynote, .app) is a folder too; its parts are uploaded one by one.
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        children.sort();
        for child in children {
            collect(&child, jobs, depth + 1);
        }
    } else if meta.is_file() {
        jobs.push(Job {
            path: path.to_path_buf(),
            name,
            size: meta.len(),
        });
    }
}
