use super::{MultiRecordingApp, RecordingMode};
use crate::config::SourceConfig;
use crate::devices::{Device, DeviceManager, DeviceType};
use crate::recorder::{AudioTrackMonitor, PreviewStream, StreamRecorder};
use crate::ring_buffer::RingBufferManager;
use std::time::{Duration, Instant};

impl MultiRecordingApp {
    pub fn refresh_devices(&mut self) {
        match DeviceManager::list_devices() {
            Ok(devices) => {
                let count = devices.len();
                self.discovered_devices = devices;
                self.has_loopback = DeviceManager::has_loopback_device(&self.discovered_devices);
                self.sync_device_selections();
                self.sync_audio_monitors();
                self.stop_preview_streams();
                self.ensure_preview_streams();
                if count == 0 {
                    self.status_message = Some((
                        "⚠️ 0 devices discovered. Please ensure FFmpeg is installed and accessible in PATH.".to_string(),
                        Instant::now(),
                        true,
                    ));
                } else {
                    self.status_message = Some((
                        format!(
                            "Devices refreshed: {} sources found (Loopback: {})",
                            count,
                            if self.has_loopback { "Active" } else { "Not Installed" }
                        ),
                        Instant::now(),
                        false,
                    ));
                }
            }
            Err(e) => {
                self.status_message = Some((
                    format!("⚠️ Device discovery error: {e}"),
                    Instant::now(),
                    true,
                ));
            }
        }
    }

    pub fn sync_audio_monitors(&mut self) {
        #[cfg(target_os = "macos")]
        if self.is_recording {
            for i in 0..5 {
                if let Some(mut old) = self.audio_monitors[i].take() {
                    old.stop();
                }
                self.audio_levels[i] = (0.0, 0.0);
            }
            return;
        }

        for i in 0..5 {
            let track = self.config.audio_tracks.get(i);
            if let Some(track) = track {
                if track.enabled {
                    let found_dev = self
                        .discovered_devices
                        .iter()
                        .find(|d| d.id == track.device_id)
                        .or_else(|| {
                            let clean = track
                                .device_id
                                .strip_prefix("out:")
                                .or_else(|| track.device_id.strip_prefix("in:"))
                                .or_else(|| track.device_id.strip_prefix("audio="))
                                .unwrap_or(&track.device_id);
                            self.discovered_devices
                                .iter()
                                .find(|d| d.id == clean || d.name.contains(clean))
                        })
                        .or_else(|| {
                            if track.device_id == "wasapi"
                                || track.device_id == "default"
                                || track.name.to_lowercase().contains("desktop")
                            {
                                self.discovered_devices
                                    .iter()
                                    .find(|d| d.device_type == DeviceType::AudioOutput)
                            } else {
                                None
                            }
                        });

                    if let Some(dev) = found_dev {
                        let monitor_id = if let Some(av_idx) = dev.av_index {
                            av_idx.to_string()
                        } else {
                            dev.id.clone()
                        };
                        let need_spawn = match &self.audio_monitors[i] {
                            Some(m) => m.device_identifier() != monitor_id,
                            None => true,
                        };
                        if need_spawn {
                            if let Some(mut old) = self.audio_monitors[i].take() {
                                old.stop();
                            }
                            self.audio_monitors[i] = Some(AudioTrackMonitor::new(monitor_id));
                        }
                        continue;
                    }
                }
            }
            if let Some(mut old) = self.audio_monitors[i].take() {
                old.stop();
            }
            self.audio_levels[i] = (0.0, 0.0);
        }
    }

    pub fn ensure_preview_streams(&mut self) {
        if self.is_recording {
            self.stop_preview_streams();
            return;
        }

        // Preview stream 1
        let dev1 = self
            .video_devices()
            .into_iter()
            .find(|d| d.index == self.game_video_idx)
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.game_video_idx.to_string());
        if self.preview_stream_1.is_none() {
            let is_screen = self
                .video_devices()
                .iter()
                .find(|d| d.index == self.game_video_idx)
                .map(|d| d.name.to_lowercase().contains("screen") || d.id.eq_ignore_ascii_case("desktop"))
                .unwrap_or(false);
            let mut ps1 = PreviewStream::new(dev1, is_screen);
            ps1.configure_preview(&self.preview_ctx, self.config.preview_fps, self.previews.format());
            if let Err(error) = ps1.start() {
                self.status_message = Some((error.to_string(), Instant::now(), true));
            }
            self.preview_stream_1 = Some(ps1);
        }

        // Preview stream 2 (only if distinct video device)
        let dev2 = self
            .video_devices()
            .into_iter()
            .find(|d| d.index == self.cam_video_idx)
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.cam_video_idx.to_string());
        if self.cam_video_idx != self.game_video_idx && self.preview_stream_2.is_none() {
            let is_screen = self
                .video_devices()
                .iter()
                .find(|d| d.index == self.cam_video_idx)
                .map(|d| d.name.to_lowercase().contains("screen") || d.id.eq_ignore_ascii_case("desktop"))
                .unwrap_or(false);
            let mut ps2 = PreviewStream::new(dev2, is_screen);
            ps2.configure_preview(&self.preview_ctx, self.config.preview_fps, self.previews.format());
            if let Err(error) = ps2.start() {
                self.status_message = Some((error.to_string(), Instant::now(), true));
            }
            self.preview_stream_2 = Some(ps2);
        }

        self.sync_audio_monitors();
    }

    pub fn stop_preview_streams(&mut self) {
        if let Some(mut ps1) = self.preview_stream_1.take() {
            ps1.stop();
        }
        if let Some(mut ps2) = self.preview_stream_2.take() {
            ps2.stop();
        }
        #[cfg(target_os = "macos")]
        for i in 0..5 {
            if let Some(mut old) = self.audio_monitors[i].take() {
                old.stop();
            }
            self.audio_levels[i] = (0.0, 0.0);
        }
        self.preview_rates = Default::default();
        self.previews.reset();
        self.preview_load = Default::default();
    }

    pub(crate) fn sync_device_selections(&mut self) {
        let fixes = self.config.sanitize_for_platform(&self.discovered_devices);
        if !fixes.is_empty() {
            for fix in &fixes {
                tracing::info!("Startup hardware/OS compatibility auto-heal: {}", fix);
            }
            let _ = self.config.save_to_file(&self.config_path);
            if self.status_message.is_none() {
                self.status_message = Some((
                    format!(
                        "✔ Auto-configured {} setting{} for this machine's hardware & OS.",
                        fixes.len(),
                        if fixes.len() == 1 { "" } else { "s" }
                    ),
                    Instant::now(),
                    false,
                ));
            }
        }

        let v_devs: Vec<(usize, String, String)> = self
            .video_devices()
            .into_iter()
            .map(|d| (d.index, d.id.clone(), d.name.clone()))
            .collect();
        let valid_v_indices: Vec<usize> = v_devs.iter().map(|(idx, _, _)| *idx).collect();

        let find_v_idx = |device_str: &str, fallback_pos: usize| -> usize {
            if let Some((idx, _, _)) = v_devs.iter().find(|(_, id, _)| id == device_str) {
                return *idx;
            }
            let clean = device_str.strip_prefix("video:").unwrap_or(device_str).trim();
            if let Some((idx, _, _)) = v_devs
                .iter()
                .find(|(_, id, name)| name == device_str || name == clean || id == clean)
            {
                return *idx;
            }
            if let Ok(num) = clean.parse::<usize>() {
                if valid_v_indices.contains(&num) {
                    return num;
                }
            }
            valid_v_indices
                .get(fallback_pos)
                .or_else(|| valid_v_indices.first())
                .copied()
                .unwrap_or(0)
        };

        if let Some(src) = self.config.sources.first() {
            self.game_video_idx = find_v_idx(&src.video_device, 0);
        }
        if self.config.sources.len() > 1 {
            let src2 = &self.config.sources[1];
            self.cam_video_idx = find_v_idx(&src2.video_device, 1);
        }
    }

    pub(crate) fn video_devices(&self) -> Vec<&Device> {
        self.discovered_devices
            .iter()
            .filter(|d| d.device_type == DeviceType::Video)
            .collect()
    }

    pub(crate) fn audio_devices(&self) -> Vec<&Device> {
        self.discovered_devices
            .iter()
            .filter(|d| {
                d.device_type == DeviceType::AudioInput || d.device_type == DeviceType::AudioOutput
            })
            .collect()
    }

    pub fn format_interval_label(secs: u64) -> String {
        if secs < 60 {
            format!("{}s", secs)
        } else if secs % 3600 == 0 {
            format!("{}h", secs / 3600)
        } else if secs % 60 == 0 {
            format!("{}m", secs / 60)
        } else if secs >= 3600 {
            format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
        } else {
            format!("{}m {}s", secs / 60, secs % 60)
        }
    }

    /// Formats an audio device label to a fixed character length (truncating with '…' if longer,
    /// or right-padding to `max_chars` so all device selector buttons maintain identical width).
    pub fn format_fixed_audio_label(raw: &str, max_chars: usize) -> String {
        if max_chars == 0 {
            return String::new();
        }
        let char_count = raw.chars().count();
        if char_count > max_chars {
            let truncated: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
            format!("{}…", truncated)
        } else {
            format!("{:<width$}", raw, width = max_chars)
        }
    }

    pub fn start_engine(&mut self, mode: RecordingMode) {
        if self.pending_export.is_some() {
            self.status_message = Some(("Finishing the previous export…".into(), Instant::now(), false));
            return;
        }
        if self.is_recording {
            return;
        }

        // Pre-validate audio tracks via HAL
        if let Err(warning) = crate::platform::CurrentPlatform.validate_audio_tracks(
            &self.config.audio_tracks,
            &self.discovered_devices,
        ) {
            self.status_message = Some((warning, Instant::now(), true));
            return;
        }

        if let Err(error) = self.config.prepare_recording_dirs() {
            self.status_message = Some((format!("{error:#}"), Instant::now(), true));
            return;
        }

        let (_, in_fps_1) = self.parse_input_res_fps(0);
        let (_, in_fps_2) = self.parse_input_res_fps(1);

        self.stop_preview_streams();

        // Wipe any previous un-saved cached segments in buffer_dir when starting a fresh session
        let _ = RingBufferManager::wipe_buffer_dir(&self.config.buffer_dir);

        // Sync dropdown selections and hardware-clamped framerates into config
        let dev_id1 = self
            .video_devices()
            .into_iter()
            .find(|d| d.index == self.game_video_idx)
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.game_video_idx.to_string());
        let dev_id2 = self
            .video_devices()
            .into_iter()
            .find(|d| d.index == self.cam_video_idx)
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.cam_video_idx.to_string());

        if let Some(src1) = self.config.sources.first_mut() {
            src1.video_device = dev_id1;
            let cur = src1.fps.unwrap_or(in_fps_1);
            src1.fps = Some(if cur < 24 { in_fps_1 } else { cur.min(in_fps_1) });
        }
        if self.config.sources.len() > 1 {
            let src2 = &mut self.config.sources[1];
            src2.video_device = dev_id2;
            let cur = src2.fps.unwrap_or(in_fps_2);
            src2.fps = Some(if cur < 24 { in_fps_2 } else { cur.min(in_fps_2) });
        }

        // Map audio device indices
        for track in &mut self.config.audio_tracks {
            if let Some(dev) = self.discovered_devices.iter().find(|d| d.id == track.device_id) {
                if let Some(av_idx) = dev.av_index {
                    track.device_index = av_idx;
                }
            }
        }

        let _ = self.config.save_to_file(&self.config_path);

        self.managers.clear();
        self.recorders.clear();

        // If both sources point to the same device index (e.g. only 1 webcam/screen available),
        // only launch Stream 1 to avoid AVFoundation hardware device contention errors.
        let sources_to_record: Vec<SourceConfig> =
            if self.config.sources.len() > 1 && self.game_video_idx == self.cam_video_idx {
                vec![self.config.sources[0].clone()]
            } else {
                self.config.sources.clone()
            };

        for src in &sources_to_record {
            self.managers.push(RingBufferManager::new(
                &src.name,
                &self.config.buffer_dir,
                self.config.segment_duration_secs,
            ));
        }

        let mut success = true;
        for (i, src) in sources_to_record.iter().enumerate() {
            // Primary video stream attaches all discrete audio tracks (1..5);
            // Secondary video stream attaches Track 1 if sync_audio_to_secondary is enabled for NLE waveform sync.
            let tracks = if i == 0 {
                self.config.audio_tracks.clone()
            } else if i == 1 && self.config.sync_audio_to_secondary {
                if let Some(t1) = self
                    .config
                    .audio_tracks
                    .iter()
                    .find(|t| t.enabled && t.device_id != "none")
                    .cloned()
                {
                    vec![t1]
                } else {
                    vec![]
                }
            } else {
                vec![]
            };
            let mut recorder = StreamRecorder::with_preview(
                src.clone(),
                tracks,
                self.config.segment_duration_secs,
                self.config.audio_bitrate.clone(),
                self.config.enable_recording_preview,
            );
            recorder.configure_preview(&self.preview_ctx, self.config.preview_fps, self.previews.format());
            if let Err(e) = recorder.start(&self.config.buffer_dir) {
                self.status_message = Some((
                    format!("Failed to start stream [{}]: {}", src.name, e),
                    Instant::now(),
                    true,
                ));
                success = false;
                break;
            }
            self.recorders.push(recorder);
        }

        if success {
            self.buffer_worker = Some(super::BufferWorker::start(
                self.managers.clone(),
                (mode == RecordingMode::Flashback).then(|| Duration::from_secs(self.config.buffer_duration_secs)),
            ));
            self.is_recording = true;
            self.recording_mode = Some(mode);
            self.recording_started_at = Some(Instant::now());
            let status_text = match mode {
                RecordingMode::Continuous => {
                    "🎬 Continuous recording LIVE! Forward recording until you click Stop.".to_string()
                }
                RecordingMode::Flashback => {
                    if sources_to_record.len() == 1 && self.config.sources.len() > 1 {
                        "Flashback active! Stream 1 live (Stream 2 standby: select a 2nd video device).".to_string()
                    } else {
                        "Flashback active! Live multi-source buffer running...".to_string()
                    }
                }
            };
            self.status_message = Some((status_text, Instant::now(), false));
        } else {
            self.stop_engine();
        }
    }

    pub fn stop_engine(&mut self) {
        if self.recording_mode == Some(RecordingMode::Continuous) {
            self.stop_continuous_recording();
            return;
        }

        self.buffer_worker = None;
        self.poll_export();
        for recorder in &mut self.recorders {
            let _ = recorder.stop();
        }
        self.recorders.clear();

        // Wipe all cached segments from the buffer on stop (only saved clips are kept)
        let _ = RingBufferManager::wipe_buffer_dir(&self.config.buffer_dir);
        for mgr in &self.managers {
            let _ = mgr.wipe_all();
        }
        self.managers.clear();

        self.preview_rates = Default::default();
        self.previews.reset();
        self.preview_load = Default::default();
        self.is_recording = false;
        self.recording_mode = None;
        self.recording_started_at = None;
        self.ensure_preview_streams();
        self.status_message = Some((
            "Flashback stopped. Buffer reset & cleared.".to_string(),
            Instant::now(),
            false,
        ));
    }

    /// Stops continuous forward recording and losslessly concatenates all segments into the final video file(s)
    pub fn stop_continuous_recording(&mut self) {
        if !self.is_recording {
            return;
        }

        // 1. Stop all recorders to ensure all segments are flushed to disk
        for recorder in &mut self.recorders {
            let _ = recorder.stop();
        }
        self.recorders.clear();

        let elapsed = self
            .recording_started_at
            .map(|t| t.elapsed())
            .unwrap_or(Duration::from_secs(0));
        self.submit_export(elapsed);
        self.managers.clear();
        self.preview_rates = Default::default();
        self.previews.reset();
        self.preview_load = Default::default();
        self.is_recording = false;
        self.recording_mode = None;
        self.recording_started_at = None;
        self.ensure_preview_streams();
    }

    pub fn trigger_flashback(&mut self, duration_secs: u64) {
        if self.recording_mode == Some(RecordingMode::Flashback) {
            self.submit_export(Duration::from_secs(duration_secs));
        }
    }

    fn submit_export(&mut self, duration: Duration) {
        if let Some(worker) = &self.buffer_worker {
            if self.pending_export.is_none() {
                self.pending_export = Some(worker.submit(self.config.clone(), duration));
                self.status_message = Some(("Saving recording…".into(), Instant::now(), false));
            } else {
                self.status_message = Some((
                    "Export in progress. Try again when it finishes.".into(),
                    Instant::now(),
                    false,
                ));
            }
        }
    }

    pub(super) fn poll_export(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(rx) = &self.pending_export else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("Buffer worker stopped")),
        };
        self.pending_export = None;
        if !self.is_recording {
            self.buffer_worker = None;
        }
        let (message, error) = match result {
            Ok(export) => {
                let message = format!("Saved {} ({:.1} MB)", export.path.display(), export.size_mb);
                self.recent_exports.insert(0, export);
                (message, false)
            }
            Err(e) => (format!("Export failed: {e}"), true),
        };
        self.status_message = Some((message, Instant::now(), error));
    }
}
