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

#[derive(Clone)]
pub struct Job {
    path: PathBuf,
    name: String,
    size: u64,
}

#[derive(Clone, Serialize)]
pub struct Failure {
    pub name: String,
    pub reason: String,
}

/// What the badge shows; sent as the `progress` event.
#[derive(Clone, Serialize, Default)]
pub struct Snapshot {
    pub busy: bool,
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub current: Option<String>,
    /// The file going up now and the next two (the sheets on the badge).
    pub stack: Vec<String>,
    pub sent: u64,
    pub size: u64,
    pub errors: Vec<Failure>,
}

#[derive(Default)]
struct Inner {
    queue: VecDeque<Job>,
    failed: Vec<(Job, String)>,
    running: bool,
    total: usize,
    done: usize,
    size: u64,
    sent_done: u64,
    current: Option<(String, u64)>,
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
        snapshot_of(&inner)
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
            if !inner.running {
                // A new batch: the counters start over, earlier failures are forgotten.
                *inner = Inner::default();
            }
            inner.total += jobs.len();
            inner.size += jobs.iter().map(|job| job.size).sum::<u64>();
            inner.queue.extend(jobs);
        }
        self.start();
    }

    /// Put the failed files back in the queue.
    pub fn retry(self: &Arc<Self>) {
        let jobs: Vec<Job> = {
            let mut inner = self.inner.lock().unwrap();
            std::mem::take(&mut inner.failed)
                .into_iter()
                .map(|(job, _)| job)
                .collect()
        };
        if jobs.is_empty() {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if !inner.running {
                *inner = Inner::default();
            }
            inner.total += jobs.len();
            inner.size += jobs.iter().map(|job| job.size).sum::<u64>();
            inner.queue.extend(jobs);
        }
        self.start();
    }

    pub fn dismiss(&self) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.running {
            *inner = Inner::default();
        }
    }

    fn start(self: &Arc<Self>) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.running {
                drop(inner);
                self.publish();
                return;
            }
            inner.running = true;
        }
        self.publish();
        let this = Arc::clone(self);
        tauri::async_runtime::spawn(async move { this.run().await });
    }

    fn publish(&self) {
        let snapshot = self.snapshot();
        (self.emit)(snapshot);
    }

    async fn run(self: Arc<Self>) {
        loop {
            let job = {
                let mut inner = self.inner.lock().unwrap();
                match inner.queue.pop_front() {
                    Some(job) => {
                        inner.current = Some((job.name.clone(), 0));
                        job
                    }
                    None => {
                        inner.running = false;
                        inner.current = None;
                        break;
                    }
                }
            };
            self.publish();
            let result = self.upload(&job).await;
            {
                let mut inner = self.inner.lock().unwrap();
                inner.current = None;
                inner.sent_done += job.size;
                match result {
                    Ok(()) => inner.done += 1,
                    Err(Failed::File(reason)) => inner.failed.push((job, reason)),
                    Err(Failed::Auth) => {
                        // Signed out: everything left waits for the next sign-in, as failures.
                        let reason = "Jelentkezz be újra".to_string();
                        inner.failed.push((job, reason.clone()));
                        let rest: Vec<Job> = inner.queue.drain(..).collect();
                        for job in rest {
                            inner.sent_done += job.size;
                            inner.failed.push((job, reason.clone()));
                        }
                    }
                }
            }
            self.publish();
        }
        self.publish();
    }

    fn progress(&self, sent: u64, last: &mut Instant) {
        if let Some(current) = self.inner.lock().unwrap().current.as_mut() {
            current.1 = sent;
        }
        if last.elapsed() >= PROGRESS_EVERY {
            *last = Instant::now();
            self.publish();
        }
    }

    async fn upload(&self, job: &Job) -> Result<(), Failed> {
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
            self.progress(sent, &mut last);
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

fn snapshot_of(inner: &Inner) -> Snapshot {
    let mut stack: Vec<String> = Vec::new();
    if let Some((name, _)) = &inner.current {
        stack.push(name.clone());
    }
    stack.extend(
        inner
            .queue
            .iter()
            .take(3 - stack.len())
            .map(|job| job.name.clone()),
    );
    Snapshot {
        busy: inner.running,
        total: inner.total,
        done: inner.done,
        failed: inner.failed.len(),
        current: inner.current.as_ref().map(|(name, _)| name.clone()),
        stack,
        sent: inner.sent_done + inner.current.as_ref().map(|(_, sent)| *sent).unwrap_or(0),
        size: inner.size,
        errors: inner
            .failed
            .iter()
            .map(|(job, reason)| Failure {
                name: job.name.clone(),
                reason: reason.clone(),
            })
            .collect(),
    }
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
