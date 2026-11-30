//! Managed Java runtime installer supporting Mojang file manifests and
//! Azul Zulu tar.gz archives with ZIG-006 staging confinement.

use super::{
    detect::{self, CandidateSource, Environment, Error},
    managed,
    receipt::{self, Provider, Receipt},
    runtime_plan,
    sha256::Sha256,
    staging, store, tar_extract,
};
use crate::{
    install::{HttpTransport, PROGRESS_BYTE_INTERVAL, PROGRESS_TIME_INTERVAL, Transport},
    metadata,
    version::{self, HttpTransport as VersionHttpTransport},
};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CATALOG_TTL_SECONDS: u64 = 600;
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 32 * 1024 * 1024;
const MAX_PACKAGE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderChoice {
    Auto,
    Mojang,
    Zulu,
}

impl ProviderChoice {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "mojang" => Some(Self::Mojang),
            "zulu" => Some(Self::Zulu),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchPolicy {
    Cached(u64),
    Immutable,
    FreshOnly,
}

pub trait MetadataFetcher {
    fn fetch(&self, url: &str, max_bytes: usize, policy: FetchPolicy) -> Result<Vec<u8>, Error>;
}

pub struct VersionServiceFetcher<'a, T: version::Transport> {
    pub service: &'a version::Service<T>,
}

impl<T: version::Transport> MetadataFetcher for VersionServiceFetcher<'_, T> {
    fn fetch(&self, url: &str, max_bytes: usize, policy: FetchPolicy) -> Result<Vec<u8>, Error> {
        let mapped = match policy {
            FetchPolicy::Cached(ttl) => self
                .service
                .cached(url, max_bytes, version::Policy::Ttl(ttl))
                .map(|(b, _)| b),
            FetchPolicy::Immutable => self
                .service
                .cached(url, max_bytes, version::Policy::Immutable)
                .map(|(b, _)| b),
            FetchPolicy::FreshOnly => self.service.fetch_fresh(url, max_bytes),
        };
        mapped.map_err(|e| match e {
            metadata::Error::MetadataFetchTimeout => "MetadataFetchTimeout",
            metadata::Error::ResponseBodyTooLarge => "ResponseTooLarge",
            metadata::Error::UnsuccessfulHttpStatus => "UnsuccessfulHttpStatus",
            _ => "NetworkError",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Resolving,
    Downloading,
    Extracting,
    Verifying,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Extracting => "extracting",
            Self::Verifying => "verifying",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileEvent {
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RetryEvent {
    pub path: String,
    pub attempt: u8,
    pub max_attempts: u8,
    #[serde(rename = "error")]
    pub error_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub files_completed: usize,
    pub files_total: usize,
    pub bytes_processed: u64,
    pub bytes_total: u64,
    pub bytes_transferred: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Stage(Stage),
    File(FileEvent),
    Retry(RetryEvent),
    Progress(Progress),
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub workers: u8,
    pub retries: u8,
    pub sync_files: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            workers: 8,
            retries: 2,
            sync_files: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstallParams<'a> {
    pub component: Option<&'a str>,
    pub major: Option<u16>,
    pub provider: ProviderChoice,
    pub platform: Option<&'a str>,
    pub store_directory: &'a str,
    pub workers: u8,
    pub retries: u8,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub receipt: Receipt,
    pub runtime_name: String,
    pub already_installed: bool,
}

struct StagingGuard<'a> {
    runtimes_dir: &'a File,
    name: String,
    active: bool,
}

impl<'a> StagingGuard<'a> {
    fn new(runtimes_dir: &'a File, name: String) -> Self {
        Self {
            runtimes_dir,
            name,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            staging::remove_tree_in(self.runtimes_dir, &self.name);
        }
    }
}

trait StreamHasher {
    fn new_hasher() -> Self;
    fn update_bytes(&mut self, data: &[u8]);
    fn finish_hex(self) -> String;
    fn hex_len() -> usize;
}

impl StreamHasher for Sha1 {
    fn new_hasher() -> Self {
        Self::new()
    }
    fn update_bytes(&mut self, data: &[u8]) {
        self.update(data);
    }
    fn finish_hex(self) -> String {
        format!("{:x}", self.finalize())
    }
    fn hex_len() -> usize {
        40
    }
}

impl StreamHasher for Sha256 {
    fn new_hasher() -> Self {
        Self::new()
    }
    fn update_bytes(&mut self, data: &[u8]) {
        self.update(data);
    }
    fn finish_hex(self) -> String {
        self.finalize_hex()
    }
    fn hex_len() -> usize {
        64
    }
}

struct LimitedRuntimeSink<'a, H: StreamHasher> {
    file: &'a mut File,
    maximum: u64,
    received: u64,
    last_reported: u64,
    hasher: H,
    on_bytes: &'a mut dyn FnMut(u64),
    failure: Option<Error>,
}

impl<H: StreamHasher> Write for LimitedRuntimeSink<'_, H> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let allowed = (self.maximum - self.received).min(bytes.len() as u64) as usize;
        if allowed == 0 && !bytes.is_empty() {
            self.failure = Some("ResponseTooLarge");
            return Err(io::Error::other("ResponseTooLarge"));
        }
        let n = match self.file.write(&bytes[..allowed]) {
            Ok(n) => n,
            Err(_) => {
                self.failure = Some("FileWriteFailed");
                return Err(io::Error::other("FileWriteFailed"));
            }
        };
        self.hasher.update_bytes(&bytes[..n]);
        self.received += n as u64;
        if self.received - self.last_reported >= PROGRESS_BYTE_INTERVAL {
            self.last_reported = self.received;
            (self.on_bytes)(self.received);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct DownloadSpec<'a> {
    sub_path: &'a str,
    url: &'a str,
    expected_size: u64,
    expected_hex: &'a str,
    executable: bool,
    sync_file: bool,
    exact_size: bool,
}

fn download_verified<H: StreamHasher, T: Transport>(
    transport: &T,
    staging_dir: &File,
    spec: &DownloadSpec<'_>,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), Error> {
    if spec.expected_hex.len() != H::hex_len()
        || !spec.expected_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("DownloadHashMismatch");
    }
    let maximum = if spec.exact_size {
        spec.expected_size
    } else {
        spec.expected_size.checked_add(4096).ok_or("FileTooLarge")?
    };

    let mut verify_err: Option<Error> = None;
    staging::staging_write_file_from(
        staging_dir,
        spec.sub_path,
        spec.executable,
        spec.sync_file,
        |file| {
            let mut sink = LimitedRuntimeSink {
                file,
                maximum,
                received: 0,
                last_reported: 0,
                hasher: H::new_hasher(),
                on_bytes,
                failure: None,
            };
            let fetch_res = transport.fetch(spec.url, &mut sink);
            if let Some(e) = sink.failure.take() {
                verify_err = Some(e);
                return Err("DownloadFailed");
            }
            let status = match fetch_res {
                Ok(s) => s,
                Err(e) => {
                    let code = match e.name() {
                        "ConnectionTimedOut" => "ConnectionTimedOut",
                        "TooManyHttpRedirects" => "TooManyHttpRedirects",
                        _ => "DownloadFailed",
                    };
                    verify_err = Some(code);
                    return Err(code);
                }
            };
            if sink.flush().is_err() {
                verify_err = Some("FileWriteFailed");
                return Err("FileWriteFailed");
            }
            if !(200..300).contains(&status) {
                verify_err = Some("UnsuccessfulHttpStatus");
                return Err("UnsuccessfulHttpStatus");
            }
            if spec.exact_size && sink.received != spec.expected_size {
                verify_err = Some("DownloadSizeMismatch");
                return Err("DownloadSizeMismatch");
            }
            let actual = sink.hasher.finish_hex();
            if actual != spec.expected_hex {
                verify_err = Some("DownloadHashMismatch");
                return Err("DownloadHashMismatch");
            }
            Ok(())
        },
    )
    .map_err(|e| verify_err.unwrap_or(e))
}

struct PoolState {
    next_index: usize,
    failure: Option<Error>,
    progress: Progress,
    file_progress: Vec<u64>,
    last_stream_report: Option<Instant>,
}

struct SharedPool<'a> {
    state: Mutex<PoolState>,
    files: &'a [runtime_plan::FileEntry],
    reporter: Option<&'a (dyn Fn(&Event) + Sync)>,
}

impl SharedPool<'_> {
    fn emit(&self, event: Event) {
        if let Some(r) = self.reporter {
            r(&event);
        }
    }

    fn take_job(&self) -> Option<usize> {
        let mut s = self.state.lock().unwrap();
        if s.failure.is_some() || s.next_index == self.files.len() {
            return None;
        }
        let idx = s.next_index;
        s.next_index += 1;
        Some(idx)
    }

    fn fail(&self, err: Error) {
        let mut s = self.state.lock().unwrap();
        if s.failure.is_none() {
            s.failure = Some(err);
        }
    }

    fn report_bytes(&self, index: usize, received: u64) {
        let progress = {
            let mut s = self.state.lock().unwrap();
            if received <= s.file_progress[index] {
                return;
            }
            let delta = received - s.file_progress[index];
            s.progress.bytes_processed += delta;
            s.file_progress[index] = received;
            let now = Instant::now();
            if s.last_stream_report
                .is_some_and(|last| now.duration_since(last) < PROGRESS_TIME_INTERVAL)
            {
                return;
            }
            s.last_stream_report = Some(now);
            s.progress.clone()
        };
        self.emit(Event::Progress(progress));
    }

    fn complete(&self, index: usize, file: &runtime_plan::FileEntry) {
        let progress = {
            let mut s = self.state.lock().unwrap();
            if file.size > s.file_progress[index] {
                let delta = file.size - s.file_progress[index];
                s.progress.bytes_processed += delta;
                s.file_progress[index] = file.size;
            }
            s.progress.files_completed += 1;
            s.progress.bytes_transferred += file.size;
            s.last_stream_report = Some(Instant::now());
            s.progress.clone()
        };
        self.emit(Event::File(FileEvent {
            path: file.path.clone(),
            size: file.size,
        }));
        self.emit(Event::Progress(progress));
    }
}

fn run_download_pool<T: Transport + Sync>(
    staging_dir: &File,
    files: &[runtime_plan::FileEntry],
    bytes_total: u64,
    options: Options,
    transport: &T,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<(), Error> {
    if files.is_empty() {
        return Ok(());
    }
    let shared = SharedPool {
        state: Mutex::new(PoolState {
            next_index: 0,
            failure: None,
            progress: Progress {
                files_completed: 0,
                files_total: files.len(),
                bytes_processed: 0,
                bytes_total,
                bytes_transferred: 0,
            },
            file_progress: vec![0; files.len()],
            last_stream_report: None,
        }),
        files,
        reporter,
    };

    let worker_count = (options.workers as usize).min(files.len());
    let run_worker = || {
        let max_attempts = options.retries + 1;
        while let Some(index) = shared.take_job() {
            let file = &files[index];
            let mut succeeded = false;
            for attempt in 0..max_attempts {
                let mut cb = |received: u64| shared.report_bytes(index, received);
                let spec = DownloadSpec {
                    sub_path: &file.path,
                    url: &file.url,
                    expected_size: file.size,
                    expected_hex: &file.sha1,
                    executable: file.executable,
                    sync_file: options.sync_files,
                    exact_size: true,
                };
                match download_verified::<Sha1, T>(transport, staging_dir, &spec, &mut cb) {
                    Ok(()) => {
                        succeeded = true;
                        break;
                    }
                    Err(err) => {
                        if attempt + 1 < max_attempts {
                            shared.emit(Event::Retry(RetryEvent {
                                path: file.path.clone(),
                                attempt: attempt + 1,
                                max_attempts,
                                error_name: err.to_owned(),
                            }));
                            std::thread::sleep(Duration::from_millis(200 * u64::from(attempt + 1)));
                            continue;
                        }
                        shared.fail(err);
                        break;
                    }
                }
            }
            if !succeeded {
                shared.fail("DownloadFailed");
                return;
            }
            shared.complete(index, file);
        }
    };

    if worker_count <= 1 {
        run_worker();
    } else {
        std::thread::scope(|s| {
            for _ in 0..worker_count {
                s.spawn(run_worker);
            }
        });
    }

    let state = shared.state.into_inner().unwrap();
    if let Some(err) = state.failure {
        return Err(err);
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[allow(clippy::too_many_arguments)]
fn finalize_install(
    env: &Environment,
    runtimes_dir: &File,
    store_directory: &str,
    staging_dir: File,
    staging_path: &Path,
    staging_name: &str,
    runtime_name: &str,
    expected_major: Option<u16>,
    mut receipt: Receipt,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<Receipt, Error> {
    if let Some(r) = reporter {
        r(&Event::Stage(Stage::Verifying));
    }
    let (java_home, executable) = staging::find_java_home(&staging_dir)?;
    let canonical_staging = std::fs::canonicalize(staging_path).map_err(|_| "Unexpected")?;
    let exe_abs = canonical_staging.join(&executable);
    let exe_str = exe_abs.to_str().ok_or("ManagedRuntimeProbeFailed")?;

    let probed = detect::probe(exe_str, CandidateSource::Managed, env)
        .map_err(|_| "ManagedRuntimeProbeFailed")?;
    if let Some(expected) = expected_major
        && probed.major_version != expected
    {
        return Err("ManagedRuntimeMajorMismatch");
    }

    receipt.major_version = probed.major_version;
    receipt.java_home = java_home;
    receipt.executable = executable;
    receipt.version = probed.version;
    receipt.vendor = probed.vendor;

    store::write_receipt(staging_path, &receipt)?;
    drop(staging_dir);
    staging::publish_staging(runtimes_dir, store_directory, staging_name, runtime_name)?;
    Ok(receipt)
}

#[allow(clippy::too_many_arguments)]
pub fn install_mojang<F: MetadataFetcher, T: Transport + Sync>(
    env: &Environment,
    fetcher: &F,
    transport: &T,
    runtimes_dir: &File,
    store_directory: &str,
    component: &str,
    platform: &str,
    options: Options,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<Outcome, Error> {
    if options.workers == 0 || options.workers > 32 {
        return Err("InvalidWorkerCount");
    }
    if options.retries > 5 {
        return Err("InvalidRetryCount");
    }
    if !receipt::valid_id(component) {
        return Err("InvalidRuntimeId");
    }
    if receipt::platform_target(platform).is_none() {
        return Err("InvalidRuntimePlatform");
    }

    let runtime_name = format!("mojang-{component}-{platform}");
    if let Some(existing) = staging::existing_receipt(runtimes_dir, &runtime_name)? {
        return Ok(Outcome {
            receipt: existing,
            runtime_name,
            already_installed: true,
        });
    }

    if let Some(r) = reporter {
        r(&Event::Stage(Stage::Resolving));
    }

    let catalog_body = fetcher.fetch(
        runtime_plan::CATALOG_URL,
        MAX_CATALOG_BYTES,
        FetchPolicy::Cached(CATALOG_TTL_SECONDS),
    )?;
    let catalog: serde_json::Value =
        serde_json::from_slice(&catalog_body).map_err(|_| "InvalidRuntimeManifest")?;
    let plan = runtime_plan::catalog_component(&catalog, platform, component)
        .ok_or("RuntimeComponentUnavailable")?;

    let mut manifest_body = fetcher.fetch(
        &plan.manifest_url,
        MAX_MANIFEST_BYTES,
        FetchPolicy::Immutable,
    )?;
    let sha1_matches = |bytes: &[u8]| -> bool {
        bytes.len() as u64 == plan.manifest_size
            && format!("{:x}", Sha1::digest(bytes)) == plan.manifest_sha1
    };
    if !sha1_matches(&manifest_body) {
        manifest_body = fetcher.fetch(
            &plan.manifest_url,
            MAX_MANIFEST_BYTES,
            FetchPolicy::FreshOnly,
        )?;
        if !sha1_matches(&manifest_body) {
            return Err("RuntimeManifestMismatch");
        }
    }

    let manifest_json: serde_json::Value =
        serde_json::from_slice(&manifest_body).map_err(|_| "InvalidRuntimeManifest")?;
    let entries = runtime_plan::manifest_files(&manifest_json)?;

    staging::cleanup_staging(runtimes_dir);
    let (staging_name, staging_dir, staging_path) =
        staging::create_staging_dir(runtimes_dir, store_directory, &runtime_name)?;
    let mut guard = StagingGuard::new(runtimes_dir, staging_name.clone());

    if let Some(r) = reporter {
        r(&Event::Stage(Stage::Downloading));
    }
    run_download_pool(
        &staging_dir,
        &entries.files,
        entries.bytes_total,
        options,
        transport,
        reporter,
    )?;

    for dir in &entries.directories {
        staging::staging_ensure_dir(&staging_dir, dir)?;
    }
    for link in &entries.links {
        staging::staging_create_symlink(&staging_dir, &staging_path, &link.path, &link.target)?;
    }

    let template = Receipt {
        schema_version: 1,
        provider: Provider::Mojang,
        id: component.to_owned(),
        platform: platform.to_owned(),
        major_version: 0,
        java_home: String::new(),
        executable: String::new(),
        version: None,
        vendor: None,
        component: Some(component.to_owned()),
        package_uuid: None,
        package_name: None,
        source_url: plan.manifest_url,
        files_total: u32::try_from(entries.files.len() + entries.links.len())
            .map_err(|_| "InvalidRuntimeManifest")?,
        bytes_total: entries.bytes_total,
        installed_at_ms: now_ms(),
    };

    let receipt = finalize_install(
        env,
        runtimes_dir,
        store_directory,
        staging_dir,
        &staging_path,
        &staging_name,
        &runtime_name,
        runtime_plan::known_major(component),
        template,
        reporter,
    )?;
    guard.disarm();

    Ok(Outcome {
        receipt,
        runtime_name,
        already_installed: false,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn install_zulu<F: MetadataFetcher, T: Transport>(
    env: &Environment,
    fetcher: &F,
    transport: &T,
    runtimes_dir: &File,
    store_directory: &str,
    major: u16,
    platform: &str,
    options: Options,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<Outcome, Error> {
    if major == 0 {
        return Err("InvalidJavaRequirement");
    }
    if options.retries > 5 {
        return Err("InvalidRetryCount");
    }
    if receipt::platform_target(platform).is_none() {
        return Err("InvalidRuntimePlatform");
    }

    let id = major.to_string();
    let runtime_name = format!("zulu-{id}-{platform}");
    if let Some(existing) = staging::existing_receipt(runtimes_dir, &runtime_name)? {
        return Ok(Outcome {
            receipt: existing,
            runtime_name,
            already_installed: true,
        });
    }

    if let Some(r) = reporter {
        r(&Event::Stage(Stage::Resolving));
    }

    let query_url = runtime_plan::zulu_query(major, platform)?;
    let list_body = fetcher.fetch(
        &query_url,
        MAX_PACKAGE_BYTES,
        FetchPolicy::Cached(CATALOG_TTL_SECONDS),
    )?;
    let package_uuid = runtime_plan::zulu_first_package(&list_body)?;

    let detail_url = format!("https://api.azul.com/metadata/v1/zulu/packages/{package_uuid}");
    let detail_body = fetcher.fetch(&detail_url, MAX_PACKAGE_BYTES, FetchPolicy::Immutable)?;
    let detail = runtime_plan::zulu_package(&detail_body, &package_uuid)?;

    staging::cleanup_staging(runtimes_dir);
    let (staging_name, staging_dir, staging_path) =
        staging::create_staging_dir(runtimes_dir, store_directory, &runtime_name)?;
    let mut guard = StagingGuard::new(runtimes_dir, staging_name.clone());

    if let Some(r) = reporter {
        r(&Event::Stage(Stage::Downloading));
    }

    let max_attempts = options.retries + 1;
    let mut last_reported_time: Option<Instant> = None;
    let mut file_progress = 0u64;
    let mut succeeded = false;

    for attempt in 0..max_attempts {
        let mut cb = |received: u64| {
            if received <= file_progress {
                return;
            }
            file_progress = received;
            let now = Instant::now();
            if last_reported_time
                .is_some_and(|last| now.duration_since(last) < PROGRESS_TIME_INTERVAL)
            {
                return;
            }
            last_reported_time = Some(now);
            if let Some(r) = reporter {
                r(&Event::Progress(Progress {
                    files_completed: 0,
                    files_total: 1,
                    bytes_processed: file_progress,
                    bytes_total: detail.size,
                    bytes_transferred: 0,
                }));
            }
        };
        let spec = DownloadSpec {
            sub_path: "archive.tar.gz",
            url: &detail.download_url,
            expected_size: detail.size,
            expected_hex: &detail.sha256_hash,
            executable: false,
            sync_file: options.sync_files,
            exact_size: false,
        };
        match download_verified::<Sha256, T>(transport, &staging_dir, &spec, &mut cb) {
            Ok(()) => {
                succeeded = true;
                break;
            }
            Err(err) => {
                if attempt + 1 < max_attempts {
                    if let Some(r) = reporter {
                        r(&Event::Retry(RetryEvent {
                            path: "archive.tar.gz".into(),
                            attempt: attempt + 1,
                            max_attempts,
                            error_name: err.to_owned(),
                        }));
                    }
                    std::thread::sleep(Duration::from_millis(200 * u64::from(attempt + 1)));
                    continue;
                }
                return Err(err);
            }
        }
    }
    if !succeeded {
        return Err("DownloadFailed");
    }

    if let Some(r) = reporter {
        r(&Event::File(FileEvent {
            path: "archive.tar.gz".into(),
            size: detail.size,
        }));
        r(&Event::Progress(Progress {
            files_completed: 1,
            files_total: 1,
            bytes_processed: detail.size,
            bytes_total: detail.size,
            bytes_transferred: detail.size,
        }));
        r(&Event::Stage(Stage::Extracting));
    }

    let archive_path = staging_path.join("archive.tar.gz");
    let archive_file = File::open(&archive_path).map_err(|_| "FileNotFound")?;
    tar_extract::extract_tar_gz_into_staging(&staging_dir, &staging_path, archive_file, 1)
        .map_err(|e| e.as_code())?;
    staging::staging_remove_file(&staging_dir, "archive.tar.gz");

    let template = Receipt {
        schema_version: 1,
        provider: Provider::Zulu,
        id,
        platform: platform.to_owned(),
        major_version: 0,
        java_home: String::new(),
        executable: String::new(),
        version: None,
        vendor: None,
        component: None,
        package_uuid: Some(detail.package_uuid),
        package_name: Some(detail.name),
        source_url: detail.download_url,
        files_total: 1,
        bytes_total: detail.size,
        installed_at_ms: now_ms(),
    };

    let receipt = finalize_install(
        env,
        runtimes_dir,
        store_directory,
        staging_dir,
        &staging_path,
        &staging_name,
        &runtime_name,
        Some(major),
        template,
        reporter,
    )?;
    guard.disarm();

    Ok(Outcome {
        receipt,
        runtime_name,
        already_installed: false,
    })
}

pub fn host_platform() -> Result<&'static str, Error> {
    let os = managed::host_os().ok_or("UnsupportedPlatform")?;
    let arch = managed::host_arch().ok_or("UnsupportedPlatform")?;
    receipt::platform_name(os, arch).ok_or("UnsupportedPlatform")
}

pub fn install<F: MetadataFetcher, T: Transport + Sync>(
    env: Option<&Environment>,
    fetcher: &F,
    transport: &T,
    params: &InstallParams<'_>,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<Outcome, Error> {
    if params.component.is_some() == params.major.is_some() {
        return Err("InvalidInput");
    }
    if params.component.is_some() && params.provider == ProviderChoice::Zulu {
        return Err("InvalidInput");
    }
    if params.workers == 0 || params.workers > 32 {
        return Err("InvalidWorkerCount");
    }
    if params.retries > 5 {
        return Err("InvalidRetryCount");
    }

    let platform = match params.platform {
        Some(p) => {
            if receipt::platform_target(p).is_none() {
                return Err("InvalidRuntimePlatform");
            }
            p
        }
        None => host_platform()?,
    };

    let runtimes_dir = staging::open(params.store_directory)?;
    let env = env.ok_or("EnvironmentUnavailable")?;
    let options = Options {
        workers: params.workers,
        retries: params.retries,
        sync_files: true,
    };

    if let Some(component) = params.component {
        return install_mojang(
            env,
            fetcher,
            transport,
            &runtimes_dir,
            params.store_directory,
            component,
            platform,
            options,
            reporter,
        );
    }

    let major = params.major.expect("checked component xor major");
    if params.provider != ProviderChoice::Zulu {
        for &(component, entry_major) in runtime_plan::KNOWN_COMPONENTS {
            if entry_major != major {
                continue;
            }
            match install_mojang(
                env,
                fetcher,
                transport,
                &runtimes_dir,
                params.store_directory,
                component,
                platform,
                options,
                reporter,
            ) {
                Ok(outcome) => return Ok(outcome),
                Err("RuntimeComponentUnavailable") => continue,
                Err(e) => return Err(e),
            }
        }
        if params.provider == ProviderChoice::Mojang {
            return Err("RuntimeComponentUnavailable");
        }
    }

    install_zulu(
        env,
        fetcher,
        transport,
        &runtimes_dir,
        params.store_directory,
        major,
        platform,
        options,
        reporter,
    )
}

pub fn install_production(
    env: Option<&Environment>,
    params: &InstallParams<'_>,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<Outcome, Error> {
    let meta_transport = VersionHttpTransport::new().map_err(|_| "NetworkError")?;
    let cache_root = Path::new(params.store_directory).join("metadata-cache");
    let version_service = version::Service::new(meta_transport, cache_root);
    let fetcher = VersionServiceFetcher {
        service: &version_service,
    };
    let dl_transport = HttpTransport::new().map_err(|_| "TlsInitializationFailed")?;
    install(env, &fetcher, &dl_transport, params, reporter)
}

/// Resolve-time downloader for `managed::resolve(..., allow_download = true)`.
pub fn resolve_downloader(
    env: Option<&Environment>,
    major: u16,
    store_directory: &str,
    reporter: Option<&(dyn Fn(&Event) + Sync)>,
) -> Result<String, Error> {
    let params = InstallParams {
        component: None,
        major: Some(major),
        provider: ProviderChoice::Auto,
        platform: None,
        store_directory,
        workers: 8,
        retries: 2,
    };
    let outcome = install_production(env, &params, reporter)?;
    let exe = Path::new(store_directory)
        .join("runtimes")
        .join(&outcome.runtime_name)
        .join(&outcome.receipt.executable);
    exe.to_str().map(str::to_owned).ok_or("InvalidRelativePath")
}
