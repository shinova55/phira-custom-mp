//! A room snapshot is immutable. Only publish separate, complete, editable imports.
use super::{
    panel::{cache_manifest, validate_chart_files, validate_relative_name, validate_room_chart_cache, Manifest, VerifiedChart, CACHE_MANIFEST},
    L10N_LOCAL,
};
use crate::{
    data::{Data, LocalChart},
    dir, get_data, get_data_mut,
    index::{Mode, INDEX},
};
use anyhow::{ensure, Result};
use prpr::{info::ChartInfo, scene::show_message, task::Task};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

const STAGE: &str = ".mp-import-";
const RANDOM_LEN: usize = 16;

type Save = Task<Result<Option<LocalChart>>>;
thread_local! {
    // Independent of the connection, MPPanel's busy flag and the current scene.
    static CHECKPOINTS: RefCell<Vec<Task<Result<()>>>> = const { RefCell::new(Vec::new()) };
    static SAVES: RefCell<Vec<Save>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn received(digest: String, chart: VerifiedChart) {
    let name = chart.info.name.clone();
    enqueue(get_data(), digest, &name, Some(chart));
}

pub(crate) struct Choice {
    pub label: String,
    digest: String,
    name: String,
}

impl Choice {
    pub fn save(&self) {
        enqueue(get_data(), self.digest.clone(), &self.name, None);
    }
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// Preview only on explicit request. Hash and authenticate against the installation
// manifest only for the selected entry, never trust the display label as identity.
pub(crate) fn choices() -> Result<Vec<Choice>> {
    list_cache(&Path::new(&dir::charts()?).join("mp-local"))
}

fn list_cache(root: &Path) -> Result<Vec<Choice>> {
    let mut choices = Vec::new();
    if !root.try_exists()? {
        return Ok(choices);
    }
    ensure!(fs::symlink_metadata(root)?.is_dir(), "invalid cache directory");
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let digest = entry.file_name().to_string_lossy().into_owned();
        if !valid_digest(&digest) || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let info_path = path.join("info.yml");
        if !fs::symlink_metadata(path.join(CACHE_MANIFEST)).is_ok_and(|m| m.is_file())
            || !fs::symlink_metadata(&info_path).is_ok_and(|m| m.is_file() && m.len() <= 128 * 1024 * 1024)
        {
            continue;
        }
        if let Some(info) = File::open(info_path).ok().and_then(|f| serde_yaml::from_reader::<_, ChartInfo>(f).ok()) {
            choices.push(Choice {
                label: format!("{} · {} · {}", &digest[..8], info.name, info.level),
                digest,
                name: info.name,
            });
        }
    }
    choices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.digest.cmp(&b.digest)));
    Ok(choices)
}

// The in-memory title narrows manual imports to check. It never decides equality.
fn candidates(data: &Data, name: &str) -> Vec<String> {
    data.charts
        .iter()
        .filter(|c| c.info.name == name)
        .filter_map(|c| c.local_path.strip_prefix("custom/"))
        .filter(|s| Path::new(s).file_name().is_some_and(|name| name == *s))
        .map(str::to_owned)
        .collect()
}

fn enqueue(data: &Data, digest: String, name: &str, verified: Option<VerifiedChart>) {
    if !data.config.mp_chart_autosave {
        return;
    }
    let matches = candidates(data, name);
    SAVES.with(|saves| {
        saves.borrow_mut().push(Task::new(async move {
            tokio::task::spawn_blocking(move || publish(Path::new(&dir::charts()?), &digest, verified, &matches)).await?
        }))
    });
}

fn register(data: &mut Data, chart: LocalChart) -> bool {
    if data.find_chart_by_path(&chart.local_path).is_some() {
        return false;
    }
    data.charts.push(chart);
    true
}

fn checkpoint(data: &Data) -> Task<Result<()>> {
    let revision = INDEX.reserve();
    // Never lend global Data to a worker. Capture the revision before dispatch
    // so a subsequent edit, score or deletion wins even if its write finishes first.
    let snapshot = data.clone();
    Task::new(async move {
        tokio::task::spawn_blocking(move || INDEX.replace(Path::new(&dir::root()?), revision, &serde_json::to_vec(&snapshot)?, Mode::Checkpoint))
            .await?
    })
}

/// Only the UI thread accesses global Data. A published directory can be
/// rediscovered at startup even if the main scene never resumes.
pub(crate) fn finish() -> bool {
    drain(|notice| {
        match notice {
            Notice::Saved => show_message(mtl!("autosave-success")).ok(),
            Notice::IndexFailed => show_message(mtl!("autosave-index-failed")).warn(),
            Notice::PublicationFailed => show_message(mtl!("autosave-failed")).error(),
        };
    })
}

#[derive(Debug, PartialEq)]
enum Notice {
    Saved,
    IndexFailed,
    PublicationFailed,
}

fn drain(mut notify: impl FnMut(Notice)) -> bool {
    let mut changed = false;
    let mut publication_failed = false;
    SAVES.with(|saves| {
        saves.borrow_mut().retain_mut(|task| {
            let Some(result) = task.take() else { return true };
            match result {
                Ok(Some(chart)) => changed |= register(get_data_mut(), chart),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(?err, "failed to save multiplayer chart");
                    publication_failed = true;
                }
            }
            false
        })
    });
    CHECKPOINTS.with(|tasks| {
        let mut tasks = tasks.borrow_mut();
        if changed {
            tasks.push(checkpoint(get_data()));
        }
        tasks.retain_mut(|task| {
            let Some(result) = task.take() else { return true };
            if let Err(err) = result {
                tracing::warn!(?err, "chart published but library index could not be saved");
                notify(Notice::IndexFailed);
            } else {
                notify(Notice::Saved);
            }
            false
        });
    });
    if publication_failed {
        notify(Notice::PublicationFailed);
    }
    changed
}

fn lock_file(root: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".mp-import.lock"))
}

pub(crate) fn cleanup(root: &Path) -> Result<()> {
    let lock = lock_file(root)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(|s| s.strip_prefix(STAGE))
            .is_some_and(|s| s.len() == RANDOM_LEN && s.bytes().all(|c| c.is_ascii_alphanumeric()))
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

// Recognize only our generated digest and optional positive collision suffix.
// This is a recovery policy, never an equality check.
pub(crate) fn is_saved_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("custom/mp-") else { return false };
    let digest = if let Some((digest, suffix)) = name.split_once('-') {
        if suffix.starts_with('0') || suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        digest
    } else {
        name
    };
    valid_digest(digest)
}

pub(crate) fn private_info(mut info: ChartInfo) -> ChartInfo {
    info.id = None;
    info.uploader = None;
    info.created = None;
    info.updated = None;
    info.chart_updated = None;
    info
}

// ZIP ordering/timestamps, YAML layout and catalogue attribution are not chart identity.
// Match GameScene's effective flag. A manual import that enables the fix
// plays differently from a legacy chart that omits it.
fn canonical_metadata(info: &ChartInfo) -> Result<String> {
    let mut canonical = private_info(info.clone());
    canonical.use_attach_ui_fix = Some(canonical.use_attach_ui_fix.unwrap_or_default());
    Ok(serde_yaml::to_string(&canonical)?)
}

fn identity(metadata: &str, files: &Manifest) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(metadata);
    for file in files.iter().filter(|(path, ..)| path != "info.yml") {
        hash.update(serde_json::to_vec(file)?);
    }
    Ok(hex::encode(hash.finalize()))
}

fn identical(path: &Path, metadata: &str, key: &str) -> Result<bool> {
    if !fs::symlink_metadata(path)?.is_dir() || path.join(CACHE_MANIFEST).try_exists()? {
        return Ok(false);
    }
    // A song may have many difficulties. Eliminate metadata mismatches before
    // reading their music, illustration, video and other assets.
    let yaml = path.join("info.yml");
    let stat = fs::symlink_metadata(&yaml)?;
    if !stat.is_file() || stat.len() > 128 * 1024 * 1024 {
        return Ok(false);
    }
    let info = serde_yaml::from_reader(File::open(yaml)?)?;
    if canonical_metadata(&info)? != metadata {
        return Ok(false);
    }
    Ok(identity(metadata, &cache_manifest(path)?)? == key)
}

fn copy_verified(source: &Path, stage: &Path, files: &Manifest) -> Result<()> {
    ensure!(fs::symlink_metadata(source)?.is_dir(), "invalid chart root");
    // Validate the complete list before opening any source or creating any file.
    for (name, ..) in files {
        validate_relative_name(name)?;
    }
    for (name, size, _) in files {
        let mut src = source.to_owned();
        let mut dst = stage.to_owned();
        for part in name.split('/') {
            src.push(part);
            dst.push(part);
            ensure!(!fs::symlink_metadata(&src)?.is_symlink(), "symlink in chart");
        }
        let meta = fs::symlink_metadata(&src)?;
        ensure!(meta.is_file() && meta.len() == *size, "cache file changed");
        fs::create_dir_all(dst.parent().unwrap())?;
        let mut out = File::create_new(dst)?;
        ensure!(io::copy(&mut File::open(src)?.take(size + 1), &mut out)? == *size, "cache size changed");
    }
    ensure!(cache_manifest(stage)? == *files, "cache changed while saving");
    Ok(())
}

fn publish(root: &Path, digest: &str, verified: Option<VerifiedChart>, matches: &[String]) -> Result<Option<LocalChart>> {
    ensure!(valid_digest(digest), "invalid chart hash");
    let cache = root.join("mp-local");
    ensure!(fs::symlink_metadata(&cache)?.is_dir(), "invalid cache root");
    let source = cache.join(digest);
    let chart = match verified {
        Some(chart) => chart,
        None => validate_room_chart_cache(&source, digest)?,
    };
    let info = private_info(chart.info);
    let metadata = canonical_metadata(&info)?;
    let key = identity(&metadata, &chart.files)?;
    let custom = root.join("custom");
    fs::create_dir_all(&custom)?;
    ensure!(fs::symlink_metadata(&custom)?.is_dir(), "invalid library root");

    // Serialize comparison through rename, including the gap before UI registration.
    let lock = lock_file(root)?;
    lock.lock()?;
    let base = format!("mp-{key}");
    let mut name = base.clone();
    let mut suffix = 0;
    loop {
        match fs::symlink_metadata(custom.join(&name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        if identical(&custom.join(&name), &metadata, &key).unwrap_or(false) {
            return Ok(None);
        }
        suffix += 1;
        name = format!("{base}-{suffix}");
    }
    for candidate in matches {
        if candidate == &base && suffix != 0 {
            continue;
        }
        if identical(&custom.join(candidate), &metadata, &key).unwrap_or(false) {
            return Ok(None);
        }
    }

    // A sibling of custom/ stays on the same filesystem but outside startup discovery.
    let temp = tempfile::Builder::new().prefix(STAGE).rand_bytes(RANDOM_LEN).tempdir_in(root)?;
    copy_verified(&source, temp.path(), &chart.files)?;
    fs::write(temp.path().join("info.yml"), serde_yaml::to_string(&info)?)?;
    let saved = validate_chart_files(temp.path())?;
    fs::rename(temp.path(), custom.join(&name))?;
    Ok(Some(LocalChart::new(format!("custom/{name}"), saved)))
}

#[cfg(test)]
mod tests;
