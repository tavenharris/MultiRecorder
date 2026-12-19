use super::{Config, ExportRecord};
use crate::remuxer::Remuxer;
use crate::ring_buffer::RingBufferManager;
use anyhow::{bail, Context, Result};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct Export {
    config: Config,
    duration: Duration,
    reply: mpsc::Sender<Result<ExportRecord>>,
}

pub(super) struct BufferWorker {
    size: Arc<Mutex<f64>>,
    requests: Option<mpsc::Sender<Export>>,
    task: Option<thread::JoinHandle<()>>,
}

impl BufferWorker {
    pub fn start(managers: Vec<RingBufferManager>, window: Option<Duration>) -> Self {
        let (requests, rx) = mpsc::channel::<Export>();
        let size = Arc::new(Mutex::new(0.0));
        let result = size.clone();
        let task = thread::spawn(move || {
            let mut last_eviction = Instant::now();
            loop {
                if let Some(age) =
                    window.filter(|_| last_eviction.elapsed() >= Duration::from_secs(5))
                {
                    for manager in &managers {
                        let _ = manager.evict_older_than(age);
                    }
                    last_eviction = Instant::now();
                }
                let total = managers
                    .iter()
                    .filter_map(|m| m.get_stats().ok())
                    .map(|s| s.total_size_mb)
                    .sum();
                *result.lock().unwrap() = total;
                // Serialize exports with eviction so selected files stay available throughout remux.
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(job) => {
                        let result = export(&managers, &job.config, job.duration, window.is_some());
                        let _ = job.reply.send(result);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self {
            size,
            requests: Some(requests),
            task: Some(task),
        }
    }

    pub fn submit(
        &self,
        config: Config,
        duration: Duration,
    ) -> mpsc::Receiver<Result<ExportRecord>> {
        let (reply, rx) = mpsc::channel();
        let _ = self.requests.as_ref().unwrap().send(Export {
            config,
            duration,
            reply,
        });
        rx
    }

    pub fn size_mb(&self) -> f64 {
        *self.size.lock().unwrap()
    }
}

impl Drop for BufferWorker {
    fn drop(&mut self) {
        // Finish any eviction before another session can reuse the directory.
        self.requests.take();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

fn export(
    managers: &[RingBufferManager],
    config: &Config,
    duration: Duration,
    flashback: bool,
) -> Result<ExportRecord> {
    let timestamp = Remuxer::generate_session_timestamp();
    let prefix = if flashback { "Flashback" } else { "Recording" };
    let ext = if config.output_format.trim().is_empty() {
        "mp4"
    } else {
        &config.output_format
    };
    // Snapshot all sources before remuxing so WAV export cannot shift the second clip.
    let mut inputs = Vec::new();
    for (idx, manager) in managers.iter().enumerate() {
        let paths = if flashback {
            manager.get_segments_for_duration(duration)?
        } else {
            manager
                .list_segments()?
                .into_iter()
                .map(|s| s.path)
                .collect()
        };
        if paths.is_empty() {
            if flashback {
                bail!("No segments ready for {} yet", manager.source_name());
            }
            continue;
        }
        inputs.push((idx, paths));
    }
    let (primary, first) = inputs.first().context("No segments captured")?;
    let tc = config
        .embed_timecode
        .then(|| Remuxer::extract_start_timecode_from_segments(first));
    let output_dir = config.export_dir(prefix, &timestamp)?;
    let mut files = Vec::new();
    let mut failures = Vec::new();
    for (idx, paths) in &inputs {
        let manager = &managers[*idx];
        let path = output_dir.join(format!(
            "{prefix}_{timestamp}_{}.{ext}",
            manager.source_name()
        ));
        match Remuxer::stitch_segments(paths, &path, tc.as_deref()) {
            Ok(()) => files.push(path),
            Err(e) => failures.push(format!("{}: {e}", manager.source_name())),
        }
    }
    if !failures.is_empty() {
        bail!("{}", failures.join(", "));
    }
    let path = files[0].clone();
    if *primary == 0 {
        files.extend(Remuxer::export_separate_audio_tracks(
            &path,
            &output_dir,
            prefix,
            &timestamp,
            &config.audio_tracks,
            tc.as_deref(),
        )?);
    }
    let size_mb = files
        .iter()
        .filter_map(|p| p.metadata().ok())
        .map(|m| m.len() as f64 / 1048576.0)
        .sum();
    if !flashback {
        for manager in managers {
            let _ = manager.wipe_all();
        }
    }
    Ok(ExportRecord {
        timestamp,
        path,
        duration_secs: duration.as_secs(),
        size_mb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn exports_keep_flashback_inputs_until_continuous_finalization() {
        let dir = std::env::temp_dir().join(format!(
            "mr_worker_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let segment = dir.join("game_20261218_130000.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-c:v",
                "mpeg4",
            ])
            .arg(&segment)
            .status();
        if status.is_err() && std::env::var_os("CI").is_none() {
            fs::remove_dir(&dir).unwrap();
            return;
        }
        assert!(status.unwrap().success());
        let config = Config {
            output_dir: dir.join("clips"),
            audio_tracks: crate::config::default_audio_tracks()[..1].to_vec(),
            ..Config::default()
        };
        fs::copy(&segment, dir.join("cam_20261218_130000.mp4")).unwrap();
        let managers = vec![
            RingBufferManager::new("game", &dir, 1),
            RingBufferManager::new("cam", &dir, 1),
        ];
        let mut flat = config.clone();
        flat.group_exports = false;
        let saved = export(&managers, &flat, Duration::from_secs(1), true).unwrap();
        assert_eq!(saved.path.parent(), Some(flat.output_dir.as_path()));
        assert_eq!(fs::read_dir(&flat.output_dir).unwrap().count(), 3);
        for window in [Some(Duration::from_secs(60)), None] {
            let worker = BufferWorker::start(managers.clone(), window);
            let rx = worker.submit(config.clone(), Duration::from_secs(1));
            drop(worker);
            let export = rx.recv().unwrap().unwrap();
            assert!(export.path.is_file());
            let prefix = if window.is_some() {
                "Flashback"
            } else {
                "Recording"
            };
            let folder = config
                .output_dir
                .join(format!("{prefix}_{}", export.timestamp));
            assert_eq!(export.path.parent(), Some(folder.as_path()));
            let other = config.export_dir(prefix, &export.timestamp).unwrap();
            assert_ne!(other, folder);
            assert!(folder
                .join(format!("{prefix}_{}_cam.mp4", export.timestamp))
                .is_file());
            assert!(fs::read_dir(&folder).unwrap().any(|file| {
                file.unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "wav")
            }));
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
            assert_eq!(segment.is_file(), window.is_some());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
