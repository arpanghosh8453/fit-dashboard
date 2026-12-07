use std::{
    collections::HashSet,
    fs,
    io::{self, Cursor, Read, Write},
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use anyhow::{bail, ensure, Context, Result};
use reqwest::{
    header::{HeaderValue, ACCEPT, AUTHORIZATION, RETRY_AFTER},
    Client, Request, Response, StatusCode,
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::time::Instant;
use zip::ZipArchive;

use crate::{garmin_key, state::AppState};

const BASE_URL: &str = "https://personal.connectapi.garmin.com";
const TOKEN_PATH: &str = "/personalapitoken-service/personal-api/personal-api-key/token";
const ACTIVITIES_PATH: &str = "/activitylist-service/activities/search/activities";
const DOWNLOAD_PATH: &str = "/download-service/files/activity";
const PAGE_SIZE: i32 = 99;
const REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const RATE_LIMIT_RETRIES: u32 = 3;
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Listing,
    Downloading,
    Finished,
}

#[derive(Clone, Default, Serialize)]
pub struct SyncProgress {
    phase: Phase,
    processed: usize,
    total: usize,
    downloaded: usize,
    without_fit: usize,
    rate_limited: bool,
    errors: Vec<String>,
}

#[derive(Serialize)]
pub struct GarminStatus {
    has_api_key: bool,
    progress: Option<SyncProgress>,
}

#[derive(Default)]
struct SyncState {
    progress: Option<SyncProgress>,
    next_request_at: Option<Instant>,
}

#[derive(Default)]
pub struct GarminSync {
    state: Mutex<SyncState>,
}

impl GarminSync {
    pub fn status(&self, directory: &Path) -> Result<GarminStatus> {
        let state = self.state.lock().expect("Garmin sync mutex poisoned");
        Ok(GarminStatus {
            has_api_key: garmin_key::exists(directory)?,
            progress: state.progress.clone(),
        })
    }

    pub fn set_key(&self, directory: &Path, key: Option<&str>) -> Result<()> {
        let mut state = self.state.lock().expect("Garmin sync mutex poisoned");
        ensure!(
            running(&state).is_none(),
            "A Garmin download is in progress"
        );
        if let Some(key) = key {
            let key = key.trim();
            ensure!(valid_credential(key), "Enter a valid Garmin API key");
            garmin_key::save(directory, key).context("Could not save the Garmin API key")?;
        } else {
            garmin_key::remove(directory)?;
        }
        state.progress = None;
        Ok(())
    }

    pub fn start(app: AppState) -> Result<SyncProgress> {
        let mut state = app.garmin.state.lock().expect("Garmin sync mutex poisoned");
        if let Some(progress) = running(&state) {
            return Ok(progress.clone());
        }
        let key = garmin_key::load(Path::new(&app.storage.data_dir))?;
        let progress = SyncProgress {
            rate_limited: state
                .next_request_at
                .is_some_and(|next| next > Instant::now() + REQUEST_INTERVAL),
            ..SyncProgress::default()
        };
        state.progress = Some(progress.clone());
        drop(state);

        tokio::spawn(async move {
            let result = run_sync(&app, &key, BASE_URL).await;
            app.garmin.update_progress(|progress| {
                progress.phase = Phase::Finished;
                progress.rate_limited = false;
                if let Err(error) = result {
                    progress.errors.push(format!("{error:#}"));
                }
            });
        });
        Ok(progress)
    }

    fn update_progress(&self, update: impl FnOnce(&mut SyncProgress)) {
        let mut state = self.state.lock().expect("Garmin sync mutex poisoned");
        if let Some(progress) = &mut state.progress {
            update(progress);
        }
    }

    async fn wait_for_request(&self) {
        let next = self
            .state
            .lock()
            .expect("Garmin sync mutex poisoned")
            .next_request_at;
        if let Some(next) = next {
            tokio::time::sleep_until(next).await;
        }
        self.state
            .lock()
            .expect("Garmin sync mutex poisoned")
            .next_request_at = Some(Instant::now() + REQUEST_INTERVAL);
        self.update_progress(|progress| progress.rate_limited = false);
    }

    fn defer_request(&self, delay: Duration) -> Result<()> {
        let next = Instant::now()
            .checked_add(delay.max(REQUEST_INTERVAL))
            .context("Garmin sent an invalid rate-limit delay")?;
        self.state
            .lock()
            .expect("Garmin sync mutex poisoned")
            .next_request_at = Some(next);
        self.update_progress(|progress| progress.rate_limited = true);
        Ok(())
    }
}

fn running(state: &SyncState) -> Option<&SyncProgress> {
    state
        .progress
        .as_ref()
        .filter(|p| p.phase != Phase::Finished)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivitySummary {
    activity_id: i64,
    is_manual_activity: Option<bool>,
    manual_activity: Option<bool>,
}

async fn run_sync(app: &AppState, api_key: &str, base_url: &str) -> Result<()> {
    let client = Client::builder()
        .https_only(base_url.starts_with("https://"))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .build()
        .context("Could not initialize the Garmin HTTP client")?;
    let sync = &app.garmin;
    let token = access_token(&client, sync, base_url, api_key)
        .await
        .context("Could not authenticate with Garmin")?;
    let activities = list_activities(&client, sync, base_url, &token)
        .await
        .context("Could not list Garmin activities")?;
    let app_for_scan = app.clone();
    let local_ids = tokio::task::spawn_blocking(move || local_activity_ids(&app_for_scan))
        .await?
        .context("Could not check local FIT files and imported activities")?;
    let pending: Vec<_> = activities
        .into_iter()
        .filter(|activity| !local_ids.contains(&activity.activity_id))
        .collect();

    sync.update_progress(|progress| {
        progress.phase = Phase::Downloading;
        progress.total = pending.len();
    });
    for activity in pending {
        if activity.is_manual_activity == Some(true) || activity.manual_activity == Some(true) {
            sync.update_progress(|progress| {
                progress.processed += 1;
                progress.without_fit += 1;
            });
            continue;
        }

        let id = activity.activity_id;
        let request = client
            .get(format!("{base_url}{DOWNLOAD_PATH}/{id}"))
            .header(AUTHORIZATION, token.clone())
            .header(
                ACCEPT,
                "application/zip, application/x-zip-compressed, application/octet-stream",
            )
            .build()?;
        let response = send(&client, sync, request)
            .await
            .with_context(|| format!("Could not fetch Garmin activity {id}"))?;
        let result = save_download(response, &app.storage.fit_files_dir, id).await;
        sync.update_progress(|progress| {
            progress.processed += 1;
            match result {
                Ok(Some(count)) => progress.downloaded += count,
                Ok(None) => progress.without_fit += 1,
                Err(error) => progress
                    .errors
                    .push(format!("Garmin activity {id} ({error:#})")),
            }
        });
    }
    Ok(())
}

async fn access_token(
    client: &Client,
    sync: &GarminSync,
    base_url: &str,
    key: &str,
) -> Result<HeaderValue> {
    let request = client
        .post(format!("{base_url}{TOKEN_PATH}"))
        .header(AUTHORIZATION, credential_header("ApiKey", key)?)
        .header(ACCEPT, "*/*")
        .build()?;
    let response = require_success(send(client, sync, request).await?)?;
    let token = response
        .text()
        .await
        .context("Could not read Garmin's access token")?;
    credential_header("Bearer", token.trim()).context("Garmin returned an invalid access token")
}

async fn list_activities(
    client: &Client,
    sync: &GarminSync,
    base_url: &str,
    token: &HeaderValue,
) -> Result<Vec<ActivitySummary>> {
    let mut start = 0_i32;
    let mut seen = HashSet::new();
    let mut activities = Vec::new();
    loop {
        let request = client
            .get(format!("{base_url}{ACTIVITIES_PATH}"))
            .query(&[
                ("start", start.to_string()),
                ("limit", PAGE_SIZE.to_string()),
                ("sortOrder", "asc".into()),
                ("excludeChildren", "false".into()),
            ])
            .header(AUTHORIZATION, token.clone())
            .header(ACCEPT, "application/json")
            .build()?;
        let response = require_success(send(client, sync, request).await?)?;
        let page: Vec<ActivitySummary> = response
            .json()
            .await
            .context("Invalid activity list from Garmin")?;
        if page.is_empty() {
            return Ok(activities);
        }
        let page_len = i32::try_from(page.len())?;
        let previous_count = seen.len();
        for activity in page {
            ensure!(
                activity.activity_id > 0,
                "Garmin returned an invalid activity ID"
            );
            if seen.insert(activity.activity_id) {
                activities.push(activity);
            }
        }
        ensure!(
            seen.len() > previous_count,
            "Garmin returned a repeated page of activities"
        );
        start = start
            .checked_add(page_len)
            .context("Garmin activity list is too large")?;
    }
}

async fn send(client: &Client, sync: &GarminSync, request: Request) -> Result<Response> {
    let mut retries = 0;
    loop {
        let request = request
            .try_clone()
            .context("Could not prepare the Garmin request")?;
        sync.wait_for_request().await;
        let response = client
            .execute(request)
            .await
            .map_err(|err| err.without_url())
            .context("Garmin request failed")?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return require_success(response),
            StatusCode::TOO_MANY_REQUESTS => (),
            _ => return Ok(response),
        }
        let delay =
            retry_after(&response).unwrap_or_else(|| Duration::from_secs(2_u64.pow(retries + 1)));
        sync.defer_request(delay)?;
        if retries == RATE_LIMIT_RETRIES {
            bail!(
                "Garmin's request limit was reached (HTTP 429). Try again in {} seconds",
                delay.as_secs().max(1)
            );
        }
        retries += 1;
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    Some(
        retry_at
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    )
}

fn require_success(response: Response) -> Result<Response> {
    match response.status() {
        status if status.is_success() => Ok(response),
        StatusCode::UNAUTHORIZED => {
            bail!("Garmin rejected the credentials (HTTP 401). Check that your API key is active")
        }
        StatusCode::FORBIDDEN => {
            bail!("Garmin denied access (HTTP 403). Check your API key and its permissions")
        }
        status => bail!("Garmin returned HTTP {}", status.as_u16()),
    }
}

fn valid_credential(value: &str) -> bool {
    !value.is_empty() && value.len() <= 8192 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn credential_header(scheme: &str, value: &str) -> Result<HeaderValue> {
    ensure!(valid_credential(value), "Invalid Garmin credential format");
    let mut header = HeaderValue::try_from(format!("{scheme} {value}"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn local_activity_ids(app: &AppState) -> Result<HashSet<i64>> {
    let mut ids = app
        .db
        .activity_file_names()?
        .iter()
        .filter_map(|name| activity_id_from_filename(name))
        .collect::<HashSet<_>>();
    fs::create_dir_all(&app.storage.fit_files_dir)?;
    for entry in fs::read_dir(&app.storage.fit_files_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let extension = Path::new(name).extension().and_then(|ext| ext.to_str());
        if !extension.is_some_and(|ext| ext.eq_ignore_ascii_case("fit"))
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        if let Some(id) = activity_id_from_filename(name) {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn activity_id_from_filename(name: &str) -> Option<i64> {
    let filename = name.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let (stem, extension) = filename.rsplit_once('.')?;
    if !matches!(extension, "fit" | "gpx" | "tcx") {
        return None;
    }
    // Garmin exports use the cloud ID in the filename. Dashboard row IDs are independent.
    let id = stem
        .strip_prefix("garmin_")
        .or_else(|| stem.strip_suffix("_activity"))
        .unwrap_or(stem);
    if !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse::<i64>().ok().filter(|id| *id > 0)
}

async fn save_download(response: Response, directory: &str, id: i64) -> Result<Option<usize>> {
    let mut response = require_success(response)?;
    let mut contents = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| err.without_url())? {
        ensure!(
            contents.len() + chunk.len() <= MAX_DOWNLOAD_BYTES,
            "Garmin's file exceeds the 64 MiB download limit"
        );
        contents.extend_from_slice(&chunk);
    }
    let directory = directory.to_owned();
    tokio::task::spawn_blocking(move || stage_fit_files(&contents, Path::new(&directory), id))
        .await?
}

fn stage_fit_files(contents: &[u8], directory: &Path, activity_id: i64) -> Result<Option<usize>> {
    let mut files = Vec::new();
    let mut remaining = MAX_DOWNLOAD_BYTES;
    if contents.get(8..12) == Some(b".FIT") {
        files.push(copy_fit_file(
            Cursor::new(contents),
            directory,
            &mut remaining,
        )?);
    } else {
        let mut archive = ZipArchive::new(Cursor::new(contents))
            .context("Garmin returned an invalid activity ZIP")?;
        for index in 0..archive.len() {
            let Some(name) = archive.name_for_index(index) else {
                continue;
            };
            let extension = Path::new(name).extension().and_then(|ext| ext.to_str());
            if !extension.is_some_and(|ext| ext.eq_ignore_ascii_case("fit")) {
                continue;
            }
            let file = archive.by_index(index)?;
            if file.is_file() {
                files.push(copy_fit_file(file, directory, &mut remaining)?);
            }
        }
    }
    if files.is_empty() {
        return Ok(None);
    }

    // Publish the primary file last so a retry can finish an interrupted multi-file export.
    let mut saved = 0;
    for (index, file) in files.into_iter().enumerate().rev() {
        let name = if index == 0 {
            format!("garmin_{activity_id}.fit")
        } else {
            format!("garmin_{activity_id}_{}.fit", index + 1)
        };
        let path = directory.join(name);
        match file.persist_noclobber(&path) {
            Ok(_) => saved += 1,
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists && path.is_file() => (),
            Err(err) => return Err(err).context("Could not save a FIT file in the sync folder"),
        }
    }
    Ok(Some(saved))
}

fn copy_fit_file(
    mut source: impl Read,
    directory: &Path,
    remaining: &mut usize,
) -> Result<NamedTempFile> {
    let mut header = [0; 12];
    source
        .read_exact(&mut header)
        .context("Garmin returned an incomplete FIT file")?;
    ensure!(
        header[0] >= 12 && &header[8..] == b".FIT",
        "Garmin returned an invalid FIT file"
    );
    ensure!(
        *remaining >= header.len(),
        "Garmin's FIT files exceed the 64 MiB extraction limit"
    );

    let mut file =
        NamedTempFile::new_in(directory).context("Could not create a file in the sync folder")?;
    file.write_all(&header)?;
    let available = (*remaining - header.len()) as u64;
    let copied = io::copy(&mut source.take(available + 1), &mut file)?;
    ensure!(
        copied <= available,
        "Garmin's FIT files exceed the 64 MiB extraction limit"
    );
    let fit_length =
        u64::from(header[0]) + u64::from(u32::from_le_bytes(header[4..8].try_into()?)) + 2;
    ensure!(
        copied + header.len() as u64 >= fit_length,
        "Garmin returned an incomplete FIT file"
    );
    *remaining -= header.len() + copied as usize;
    file.as_file().sync_all()?;
    Ok(file)
}

#[cfg(test)]
mod tests;
