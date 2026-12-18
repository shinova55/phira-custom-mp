use super::*;
use crate::{mp::panel::install_room_chart_at, scene::compress_folder};
use prpr::scene::SimpleRecord;
use std::{io::Cursor, thread};

const YAML: &str = "id: 42
uploader: 19
updated: 2025-01-01T00:00:00Z
name: Example
charter: Chart artist
composer: Composer
illustrator: Illustrator
level: Hard
offset: 0.125
useRpe170Speed: true
unlockVideo: media/intro.mp4
";

fn cache(root: &Path, yaml: &str) -> (String, VerifiedChart) {
    let src = tempfile::tempdir().unwrap();
    fs::create_dir(src.path().join("media")).unwrap();
    fs::write(src.path().join("info.yml"), yaml).unwrap();
    for name in ["chart.json", "song.mp3", "background.png", "media/intro.mp4", "media/extra.bin"] {
        fs::write(src.path().join(name), name).unwrap();
    }
    let mut zip = Cursor::new(Vec::new());
    compress_folder(src.path(), &mut zip).unwrap();
    install(root, zip.into_inner())
}

fn install(root: &Path, bytes: Vec<u8>) -> (String, VerifiedChart) {
    let hash = hex::encode(Sha256::digest(&bytes));
    let chart = install_room_chart_at(&root.join("mp-local"), bytes, &hash).unwrap();
    (hash, chart)
}

#[test]
fn repack_and_normalized_manual_import_are_silent_duplicates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, verified) = cache(root, YAML);
    let first = publish(root, &digest, Some(verified), &[])?.unwrap();
    let saved = root.join(&first.local_path);
    assert!(first.local_path.starts_with("custom/mp-"));
    assert!(!saved.join(CACHE_MANIFEST).exists());
    assert_eq!(fs::read(saved.join("media/extra.bin"))?, b"media/extra.bin");
    let info = validate_chart_files(&saved)?;
    assert!(info.id.is_none() && info.uploader.is_none() && info.updated.is_none());
    assert_eq!(info.offset, 0.125);
    assert_eq!(info.use_rpe_170_speed, Some(true));
    assert_eq!(info.use_attach_ui_fix, None);
    assert_eq!(info.unlock_video.as_deref(), Some("media/intro.mp4"));
    let original = validate_room_chart_cache(&root.join("mp-local").join(&digest), &digest)?;
    assert_eq!(original.info.id, Some(42));

    // Exercise the actual host packaging and receiver paths with rewritten metadata.
    let mut zip = Cursor::new(Vec::new());
    compress_folder(&saved, &mut zip)?;
    let (second, snapshot) = install(root, zip.into_inner());
    assert_ne!(digest, second);
    assert!(publish(root, &second, Some(snapshot), &[])?.is_none());

    // A manual import can have a UUID, an explicit legacy attach-UI flag and different YAML.
    let manual = root.join("custom/manual");
    fs::rename(saved, &manual)?;
    fs::write(manual.join("info.yml"), format!("# manual import\n{YAML}useAttachUiFix: false\n"))?;
    let mut data = Data::default();
    data.charts.push(LocalChart::new("custom/manual".into(), validate_chart_files(&manual)?));
    data.charts.push(LocalChart::new("download/42".into(), info));
    data.charts.push(LocalChart::new("custom/unrelated".into(), ChartInfo::default()));
    let matches = candidates(&data, "Example");
    assert_eq!(matches, ["manual"]);
    assert!(publish(root, &digest, None, &matches)?.is_none());
    assert_eq!(fs::read_dir(root.join("custom"))?.count(), 1);
    Ok(())
}

#[test]
fn edited_copies_and_records_survive_reception_and_deletion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, _) = cache(root, YAML);
    let mut data = Data::default();
    let mut first = publish(root, &digest, None, &[])?.unwrap();
    first.record = Some(SimpleRecord {
        score: 990000,
        accuracy: 0.99,
        full_combo: true,
    });
    let edited = root.join(&first.local_path);
    let duplicate = LocalChart::new(first.local_path.clone(), ChartInfo::default());
    assert!(register(&mut data, first));
    assert!(!register(&mut data, duplicate));
    fs::write(edited.join("chart.json"), b"local edit")?;
    let new = publish(root, &digest, None, &candidates(&data, "Example"))?.unwrap();
    let restored = root.join(&new.local_path);
    assert_ne!(edited, restored);
    assert!(register(&mut data, new));
    assert_eq!(data.charts[0].record.as_ref().unwrap().score, 990000);
    assert_eq!(fs::read(edited.join("chart.json"))?, b"local edit");
    assert_eq!(fs::read(restored.join("chart.json"))?, b"chart.json");
    assert!(publish(root, &digest, None, &[])?.is_none());

    fs::remove_dir_all(edited)?;
    data.charts.remove(0);
    assert!(publish(root, &digest, None, &candidates(&data, "Example"))?.is_none());
    fs::remove_dir_all(restored)?;
    data.charts.clear();
    let original = publish(root, &digest, None, &[])?.unwrap();
    assert!(register(&mut data, original));
    let (other, _) = cache(root, &YAML.replace("0.125", "0.25"));
    assert!(publish(root, &other, None, &candidates(&data, "Example"))?.is_some());
    Ok(())
}

#[test]
fn concurrent_repacked_archives_publish_once_before_registration() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (a, _) = cache(root, YAML);
    let (b, _) = cache(root, &format!("# repacked\n{YAML}"));
    assert_ne!(a, b);
    let count = thread::scope(|scope| {
        let jobs: Vec<_> = [&a, &b, &a, &b]
            .into_iter()
            .map(|digest| scope.spawn(move || publish(root, digest, None, &[]).unwrap().is_some()))
            .collect();
        jobs.into_iter().map(|job| job.join().unwrap() as usize).sum::<usize>()
    });
    assert_eq!(count, 1);
    assert_eq!(fs::read_dir(root.join("custom"))?.count(), 1);
    Ok(())
}

#[test]
fn picker_is_explicit_and_revalidates_only_the_selected_entry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (a, _) = cache(root, YAML);
    let (b, _) = cache(root, &YAML.replace("Example", "Other"));
    let paths = root.join("mp-local");
    fs::create_dir(paths.join("c".repeat(64)))?;
    let choices = list_cache(&paths)?;
    assert_eq!(choices.len(), 2);
    assert!(!root.join("custom").exists());
    fs::write(paths.join(&a).join("song.mp3"), "tampered")?;
    assert!(publish(root, &choices[0].digest, None, &[]).is_err());
    assert_eq!(choices[1].digest, b);
    assert_eq!(publish(root, &b, None, &[])?.unwrap().info.name, "Other");
    assert_eq!(fs::read_dir(root.join("custom"))?.count(), 1);
    assert!(publish(root, "../other", None, &[]).is_err());
    Ok(())
}

#[test]
fn failed_publication_keeps_the_ready_snapshot_and_allows_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, snapshot) = cache(root, YAML);
    let custom = root.join("custom");
    fs::write(&custom, b"occupied")?;
    assert!(publish(root, &digest, Some(snapshot), &[]).is_err());
    assert_eq!(fs::read(&custom)?, b"occupied");
    validate_room_chart_cache(&root.join("mp-local").join(&digest), &digest)?;
    fs::remove_file(custom)?;
    assert!(publish(root, &digest, None, &[])?.is_some());
    Ok(())
}

#[test]
fn changed_cache_and_abandoned_staging_never_leak_partial_imports() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, snapshot) = cache(root, YAML);
    fs::write(root.join("mp-local").join(&digest).join("song.mp3"), b"sameSize")?;
    assert!(publish(root, &digest, Some(snapshot), &[]).is_err());
    assert_eq!(fs::read_dir(root.join("custom"))?.count(), 0);
    let abandoned = tempfile::Builder::new().prefix(STAGE).rand_bytes(RANDOM_LEN).tempdir_in(root)?.keep();
    let unrelated = root.join(".mp-import-my-files");
    fs::create_dir(&unrelated)?;
    let lock = lock_file(root)?;
    lock.lock()?;
    cleanup(root)?;
    assert!(abandoned.exists());
    drop(lock);
    cleanup(root)?;
    assert!(!abandoned.exists());
    assert!(unrelated.exists());
    assert!(root.join("mp-local").join(digest).exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn neither_symlinked_assets_nor_staging_links_are_followed() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, verified) = cache(root, YAML);
    let source = root.join("mp-local").join(&digest);
    let asset = source.join("song.mp3");
    fs::rename(&asset, root.join("outside"))?;
    symlink(root.join("outside"), asset)?;
    symlink(&source, root.join(format!("{STAGE}abcdefghijklmnop")))?;
    cleanup(root)?;
    assert!(source.exists());
    assert!(publish(root, &digest, Some(verified), &[]).is_err());
    assert!(publish(root, &digest, None, &[]).is_err());
    Ok(())
}

#[test]
fn restart_after_publication_recovers_offline_without_cache_or_index_entry() -> Result<()> {
    // Run the real resolver in a dedicated process with a private working
    // directory. Other tests never see an override of DATA_PATH or cwd.
    const CHILD: &str = "PHIRA_TEST_RECOVERY_ROOT";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir()?;
        let test = thread::current();
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test.name().unwrap(), "--nocapture"])
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .output()?;
        assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
        assert!(dir.path().join("data/data.json").is_file());
        return Ok(());
    }
    let dir = std::env::current_dir()?;
    assert_eq!(dir.canonicalize()?, std::path::PathBuf::from(std::env::var_os(CHILD).unwrap()).canonicalize()?);
    let runtime = tokio::runtime::Runtime::new()?;
    let root = dir.join("data/charts");
    let data_dir = dir.join("data");
    let (digest, snapshot) = cache(&root, YAML);
    let mut data: Data = serde_json::from_str(r#"{"config":{}}"#)?;
    assert!(data.config.mp_chart_autosave);
    data.config.mp_chart_autosave = false;
    enqueue(&data, digest.clone(), "Example", None);
    assert!(SAVES.with(|s| s.borrow().is_empty()));
    runtime.block_on(data.init())?;
    assert!(data.charts.is_empty());
    crate::write_data(&data_dir, &data)?;
    let read = || -> Result<Data> { Ok(serde_json::from_slice(&fs::read(data_dir.join("data.json"))?)?) };
    assert!(!read()?.config.mp_chart_autosave);

    data.config.mp_chart_autosave = true;
    let _guard = runtime.enter();
    enqueue(&data, digest, "Example", Some(snapshot));
    // Simulate gameplay: no UI tick, connection or library registration.
    let task = SAVES.with(|s| s.borrow_mut().pop().unwrap());
    for _ in 0..500 {
        if task.ok() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(task.ok());
    drop(task);
    fs::remove_dir_all(root.join("mp-local"))?;
    let mut recovered = read()?;
    assert!(recovered.charts.is_empty());
    runtime.block_on(recovered.init())?;
    assert_eq!(recovered.charts.len(), 1);
    let chart = &recovered.charts[0];
    assert!(chart.info.id.is_none() && chart.info.uploader.is_none());
    assert_eq!(chart.info.name, "Example");
    assert_eq!(chart.info.charter, "Chart artist");
    assert_eq!(chart.info.composer, "Composer");
    assert_eq!(chart.info.illustrator, "Illustrator");
    assert!(chart.info.has_unlock);
    validate_chart_files(&root.join(&chart.local_path))?;
    crate::write_data(&data_dir, &recovered)?;
    let mut again = read()?;
    runtime.block_on(again.init())?;
    assert_eq!(again.charts.len(), 1);
    assert_eq!(again.charts[0].local_path, chart.local_path);
    Ok(())
}

#[test]
fn invalid_manifest_paths_fail_before_copy_or_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (digest, snapshot) = cache(root, YAML);
    let source = root.join("mp-local").join(&digest);
    let stage = root.join("stage");
    fs::create_dir(&stage)?;
    fs::write(root.join("mp-local/outside"), b"secret")?;
    let outside = root.join("outside");
    let absolute = outside.to_string_lossy().replace('\\', "/");
    for name in [
        "../outside",
        "media/../../outside",
        &absolute,
        "/absolute",
        "C:drive",
        "C:/drive",
        r"C:\drive",
        r"\\server\share",
        "//server/share",
        "a:b",
        "media/song.mp3:stream",
        r"a\b",
        r"media\../outside",
        "a//b",
        "a/./b",
        "./a",
        "a/",
        "",
        ".",
        "..",
        "a\0b",
    ] {
        let mut files = snapshot.files.clone();
        files.push((name.to_owned(), 6, String::new()));
        let err = copy_verified(&source, &stage, &files).unwrap_err();
        assert!(err.to_string().contains("invalid multiplayer chart filename"), "{name:?}: {err}");
        assert_eq!(fs::read_dir(&stage)?.count(), 0);
        let forged = VerifiedChart {
            info: snapshot.info.clone(),
            files,
        };
        assert!(publish(root, &digest, Some(forged), &[]).is_err(), "{name:?}");
        assert!(!outside.exists());
        assert_eq!(fs::read(root.join("mp-local/outside"))?, b"secret");
        assert_eq!(fs::read_dir(root.join("custom"))?.count(), 0);
        assert!(!fs::read_dir(root)?.flatten().any(|e| e.file_name().to_string_lossy().starts_with(STAGE)));
    }
    Ok(())
}

#[test]
fn recovery_scrubs_only_generated_mp_paths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let raw = format!("{YAML}created: 2024-01-01T00:00:00Z\nchartUpdated: 2024-02-01T00:00:00Z\n");
    fs::write(dir.path().join("info.yml"), &raw)?;
    let rt = tokio::runtime::Runtime::new()?;
    let key = "a".repeat(64);
    for suffix in ["", "-1", "-23"] {
        let chart = rt.block_on(LocalChart::recover_custom(dir.path(), format!("custom/mp-{key}{suffix}")))?;
        let info = chart.info;
        assert!(info.id.is_none() && info.uploader.is_none() && info.created.is_none() && info.updated.is_none() && info.chart_updated.is_none());
        assert_eq!(info.charter, "Chart artist");
        assert_eq!(info.composer, "Composer");
        assert_eq!(info.illustrator, "Illustrator");
    }
    for path in ["custom/manual", "custom/mp-song", &format!("custom/mp-{key}-backup")] {
        let info = rt.block_on(LocalChart::recover_custom(dir.path(), path.to_owned()))?.info;
        assert!(info.id.is_none() && info.uploader.is_some() && info.created.is_some() && info.updated.is_some() && info.chart_updated.is_some());
    }
    assert_eq!(fs::read_to_string(dir.path().join("info.yml"))?, raw);
    Ok(())
}

#[test]
fn attach_ui_identity_follows_runtime_and_preserves_distinct_versions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for (flag, expected) in [("", true), ("useAttachUiFix: false\n", false), ("useAttachUiFix: true\n", true)] {
        let (digest, chart) = cache(root, &format!("{YAML}{flag}"));
        assert_eq!(publish(root, &digest, Some(chart), &[])?.is_some(), expected);
    }
    assert_eq!(fs::read_dir(root.join("custom"))?.count(), 2);
    Ok(())
}

#[test]
#[ignore = "manual synthetic persistence timing"]
fn large_library_persistence_timing() -> Result<()> {
    use std::time::Instant;
    let dir = tempfile::tempdir()?;
    let mut data = Data::default();
    for i in 0..10_000 {
        let mut info: ChartInfo = serde_yaml::from_str(YAML)?;
        info.name = format!("Synthetic chart {i}");
        info.intro = "test".repeat(25);
        data.charts.push(LocalChart::new(format!("custom/{i}"), info));
    }
    let writer = crate::index::Writer::new();
    let mut samples = Vec::new();
    for i in 0..12 {
        let start = Instant::now();
        let paths = candidates(&data, "Synthetic chart 9876");
        assert_eq!(paths.len(), 1);
        let filtered = start.elapsed();
        let snapshot = data.clone();
        let copied = start.elapsed();
        let bytes = serde_json::to_vec(&snapshot)?;
        let encoded = start.elapsed();
        writer.replace(dir.path(), writer.reserve(), &bytes, Mode::Interactive)?;
        let atomic = start.elapsed();
        writer.replace(dir.path(), writer.reserve(), &bytes, Mode::Checkpoint)?;
        let synced = start.elapsed();
        if i == 0 {
            println!("10000 charts, {} bytes, 2 warmups, 10 samples (microseconds)", bytes.len());
        }
        if i >= 2 {
            samples.push([
                filtered,
                copied - filtered,
                encoded - copied,
                atomic - encoded,
                synced - atomic,
                atomic - copied,
                copied,
            ]);
        }
    }
    for (i, label) in [
        "filter",
        "clone",
        "serialize",
        "atomic",
        "checkpoint",
        "old serialize+atomic",
        "new filter+clone",
    ]
    .iter()
    .enumerate()
    {
        let mut times: Vec<_> = samples.iter().map(|s| s[i].as_micros()).collect();
        times.sort();
        println!("{label}: median={} max={}", (times[4] + times[5]) / 2, times[9]);
    }
    Ok(())
}

#[test]
fn publication_and_index_errors_are_distinct_and_duplicates_are_silent() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let _guard = runtime.enter();
    let publication = Save::pending();
    *publication.get() = Some(Err(anyhow::anyhow!("copy failed")));
    let duplicate = Save::pending();
    *duplicate.get() = Some(Ok(None));
    SAVES.with(|jobs| jobs.borrow_mut().extend([publication, duplicate]));
    let index = Task::pending();
    *index.get() = Some(Err(anyhow::anyhow!("persist failed")));
    CHECKPOINTS.with(|jobs| jobs.borrow_mut().push(index));
    let mut notices = Vec::new();
    assert!(!drain(|notice| notices.push(notice)));
    assert_eq!(notices, [Notice::IndexFailed, Notice::PublicationFailed]);
    assert!(!drain(|_| panic!("completed task notified twice")));
}
