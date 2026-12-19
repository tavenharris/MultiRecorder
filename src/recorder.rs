use crate::config::{AudioTrackConfig, SourceConfig};
use crate::platform::CapturePlatform;
use anyhow::{bail, Context, Result};
use eframe::egui;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

pub const PREVIEW_WIDTH: usize = 960;
pub const PREVIEW_HEIGHT: usize = 540;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum PreviewFormat {
    #[default]
    Rgba,
    Nv12,
}

impl PreviewFormat {
    fn pixel_format(self) -> &'static str {
        match self {
            Self::Rgba => "rgba",
            Self::Nv12 => "nv12",
        }
    }

    pub fn frame_size(self) -> usize {
        let pixels = PREVIEW_WIDTH * PREVIEW_HEIGHT;
        match self {
            Self::Rgba => pixels * 4,
            Self::Nv12 => pixels * 3 / 2,
        }
    }

    fn filter(self, limit: u32) -> String {
        // Normalize the preview only. The shader expects studio-range BT.601.
        let color = match self {
            Self::Rgba => "",
            Self::Nv12 => ":out_color_matrix=bt601:out_range=tv",
        };
        format!("fps='if(gt(source_fps,0),min(source_fps,{limit}),{limit})',scale={PREVIEW_WIDTH}:{PREVIEW_HEIGHT}:flags=fast_bilinear:force_original_aspect_ratio=decrease{color},pad={PREVIEW_WIDTH}:{PREVIEW_HEIGHT}:(ow-iw)/2:(oh-ih)/2:black")
    }
}

fn recording_filter(resolution: Option<&str>, fps: u32, preview: Option<(PreviewFormat, u32)>) -> String {
    let rec = match resolution.and_then(|res| res.split_once('x')) {
        Some((w,h)) => format!("scale={w}:{h}:flags=fast_bilinear:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black,fps={fps}"),
        None => format!("fps={fps}"),
    };
    match preview {
        Some((format, limit)) => format!(
            "[0:v]split=2[rec_raw][prev_raw];[rec_raw]{rec}[rec];[prev_raw]{}[prev]",
            format.filter(limit)
        ),
        None => format!("[0:v]{rec}[rec]"),
    }
}

// Only swap buffers under the lock. A slow renderer skips stale frames
// without ever blocking the recording subprocess on texture uploads.
#[derive(Default)]
struct PreviewFrames {
    pending: Arc<Mutex<(Vec<u8>, bool)>>,
    format: PreviewFormat,
    throttle: Arc<AtomicU32>,
    ctx: Option<egui::Context>,
    fps: u32,
}

impl PreviewFrames {
    fn limit(&self) -> u32 {
        if self.fps == 30 {
            30
        } else {
            60
        }
    }

    fn drain(&self, mut stdout: impl std::io::Read + Send + 'static) -> thread::JoinHandle<()> {
        let pending = self.pending.clone();
        let frame_size = self.format.frame_size();
        let throttle = self.throttle.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let mut buf = vec![0; frame_size];
            let mut last = std::time::Instant::now();
            while stdout.read_exact(&mut buf).is_ok() {
                // Always drain FFmpeg. Under load, drop before waking egui or uploading.
                let interval = throttle.load(Ordering::Relaxed);
                if interval > 0 && last.elapsed() < Duration::from_millis(interval.into()) {
                    continue;
                }
                last = std::time::Instant::now();
                let mut slot = pending.lock().unwrap();
                let wake = !slot.1;
                std::mem::swap(&mut slot.0, &mut buf);
                slot.1 = true;
                drop(slot);
                if wake {
                    if let Some(ctx) = &ctx {
                        ctx.request_repaint();
                    }
                }
                buf.resize(frame_size, 0);
            }
        })
    }

    fn take(&self, scratch: &mut Vec<u8>) -> bool {
        let mut slot = self.pending.lock().unwrap();
        if !slot.1 {
            return false;
        }
        std::mem::swap(&mut slot.0, scratch);
        slot.1 = false;
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamHealth {
    pub current_fps: f32,
    pub speed_ratio: f32,
    pub is_lagging: bool,
    pub frames_processed: u64,
}

impl Default for StreamHealth {
    fn default() -> Self {
        Self {
            current_fps: 0.0,
            speed_ratio: 1.0,
            is_lagging: false,
            frames_processed: 0,
        }
    }
}

pub fn parse_progress_metrics(line: &str) -> Option<StreamHealth> {
    if !line.contains("fps=") || !line.contains("speed=") {
        return None;
    }

    let segment = line.rsplit('\r').next().unwrap_or(line);

    // Extract fps
    let fps_idx = segment.find("fps=")?;
    let after_fps = segment[fps_idx + 4..].trim_start();
    let fps_end = after_fps.find(|c: char| c.is_whitespace() || c == 'q' || c == 's' || c == 'L').unwrap_or(after_fps.len());
    let fps: f32 = after_fps[..fps_end].parse().ok()?;

    // Extract speed
    let speed_idx = segment.find("speed=")?;
    let after_speed = segment[speed_idx + 6..].trim_start();
    let speed_end = after_speed.find(|c: char| c == 'x' || c.is_whitespace()).unwrap_or(after_speed.len());
    let speed: f32 = after_speed[..speed_end].parse().ok()?;

    // Extract frame count
    let frames = if let Some(frame_idx) = segment.find("frame=") {
        let after_frame = segment[frame_idx + 6..].trim_start();
        let frame_end = after_frame.find(|c: char| !c.is_ascii_digit()).unwrap_or(after_frame.len());
        after_frame[..frame_end].parse().unwrap_or(0)
    } else {
        0
    };

    Some(StreamHealth {
        current_fps: fps,
        speed_ratio: speed,
        is_lagging: speed > 0.0 && speed < 0.98,
        frames_processed: frames,
    })
}

static RES_REGEX: OnceLock<regex::Regex> = OnceLock::new();
static FPS_REGEX: OnceLock<regex::Regex> = OnceLock::new();

fn get_res_regex() -> &'static regex::Regex {
    RES_REGEX.get_or_init(|| regex::Regex::new(r"(\d{3,5}x\d{3,5})").expect("valid resolution regex"))
}

fn get_fps_regex() -> &'static regex::Regex {
    FPS_REGEX.get_or_init(|| regex::Regex::new(r"(\d+(?:\.\d+)?)\s*(?:fps|tbr)").expect("valid fps regex"))
}

fn parse_detected_format(line: &str, default_fps: u32) -> Option<String> {
    if line.contains("Stream #0:0") && line.contains("Video:") {
        let res = get_res_regex()
            .captures(line)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        let fps = {
            get_fps_regex()
                .captures(line)
                .and_then(|c| c.get(1))
                .map(|m| {
                    let n: f32 = m.as_str().parse().unwrap_or(default_fps as f32);
                    format!("{}fps", n.round() as u32)
                })
                .unwrap_or_else(|| format!("{}fps", default_fps))
        };
        if let Some(res) = res {
            return Some(format!("{}  {}", res, fps));
        }
    }
    None
}

#[allow(dead_code)]
fn stop_child_gracefully(mut child: Child, name: &str, timeout: Duration) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    let start = std::time::Instant::now();
    let mut exited = false;
    while start.elapsed() < timeout {
        match child.try_wait() {
            Ok(Some(status)) => {
                tracing::info!("Process for [{}] exited with status: {}", name, status);
                exited = true;
                break;
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                tracing::warn!("Error waiting on process for [{}]: {}", name, e);
                break;
            }
        }
    }
    if !exited {
        tracing::warn!("Process for [{}] did not exit within {:?}; forcing termination...", name, timeout);
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct PreviewStream {
    video_device: String,
    is_screen: bool,
    fallback_attempted: bool,
    child: Option<Child>,
    frames: PreviewFrames,
    detected_format: Arc<Mutex<Option<String>>>,
}

impl PreviewStream {
    pub fn new(video_device: String, is_screen: bool) -> Self {
        Self {
            video_device,
            is_screen,
            fallback_attempted: false,
            child: None,
            frames: PreviewFrames::default(),
            detected_format: Arc::new(Mutex::new(None)),
        }
    }

    pub fn start(&mut self) -> Result<()> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-fflags", "nobuffer", "-flags", "low_delay"]);
        let platform = crate::platform::CurrentPlatform;
        cmd.args(if self.fallback_attempted {
            platform.build_preview_input_args(&self.video_device)
        } else {
            platform.preferred_preview_args(&self.video_device)
        });
        let vf = self.frames.format.filter(self.frames.limit());
        cmd.args([
            "-vf", &vf,
            "-f", "rawvideo",
            "-pix_fmt", self.frames.format.pixel_format(),
            "-threads:v", "1",
            "-flush_packets", "1",
            "pipe:1",
        ]);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn().with_context(|| {
            format!("Failed to spawn preview ffmpeg for device {}", self.video_device)
        })?;

        if let Some(stdout) = child.stdout.take() {
            self.frames.drain(stdout);
        }

        if let Some(stderr) = child.stderr.take() {
            let fmt_arc = Arc::clone(&self.detected_format);
            let is_screen = self.is_screen
                || self.video_device.eq_ignore_ascii_case("desktop")
                || self.video_device.to_lowercase().contains("screen");
            let default_fps = if is_screen && !self.fallback_attempted { 60 } else { 30 };
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                let mut found = false;
                for line in reader.lines().map_while(Result::ok) {
                    if !found {
                        if let Some(fmt_str) = parse_detected_format(&line, default_fps) {
                            if let Ok(mut lock) = fmt_arc.lock() {
                                *lock = Some(fmt_str);
                                found = true;
                            }
                        }
                    }
                }
            });
        }

        self.child = Some(child);
        Ok(())
    }

    // AVFoundation can reject a requested 60 Hz mode. Retry once at the
    // conservative rate only after the first process has released the device.
    pub fn poll_startup(&mut self) -> Result<()> {
        if self.child.is_none() {
            return Ok(());
        }
        if let Some(child) = &mut self.child {
            if let Some(status) = child.try_wait()? {
                self.child = None;
                let platform = crate::platform::CurrentPlatform;
                if !self.fallback_attempted
                    && platform.preferred_preview_args(&self.video_device)
                        != platform.build_preview_input_args(&self.video_device)
                {
                    self.fallback_attempted = true;
                    self.detected_format = Arc::new(Mutex::new(None));
                    return self.start();
                }
                bail!("Preview for {} exited ({status})", self.video_device);
            }
        }
        Ok(())
    }

    pub fn configure_preview(&mut self, ctx: &egui::Context, fps: u32, format: PreviewFormat) {
        self.frames.format = format;
        self.frames.ctx = Some(ctx.clone());
        self.frames.fps = fps;
    }

    pub fn take_preview(&self, scratch: &mut Vec<u8>) -> bool {
        self.frames.take(scratch)
    }

    pub fn get_detected_format(&self) -> Option<String> {
        self.detected_format.lock().ok().and_then(|f| f.clone())
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"q\n");
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PreviewStream {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct StreamRecorder {
    source: SourceConfig,
    audio_tracks: Vec<AudioTrackConfig>,
    audio_bitrate: String,
    child: Option<Child>,
    segment_duration_secs: u64,
    enable_preview: bool,
    recent_logs: Arc<Mutex<VecDeque<String>>>,
    log_file_path: PathBuf,
    frames: PreviewFrames,
    detected_format: Arc<Mutex<Option<String>>>,
    health_metrics: Arc<Mutex<StreamHealth>>,
}

impl StreamRecorder {
    pub fn new(
        source: SourceConfig,
        audio_tracks: Vec<AudioTrackConfig>,
        segment_duration_secs: u64,
        audio_bitrate: String,
    ) -> Self {
        Self::with_preview(source, audio_tracks, segment_duration_secs, audio_bitrate, false)
    }

    pub fn with_preview(
        source: SourceConfig,
        audio_tracks: Vec<AudioTrackConfig>,
        segment_duration_secs: u64,
        audio_bitrate: String,
        enable_preview: bool,
    ) -> Self {
        let log_dir = std::env::temp_dir().join("multirecording_logs");
        let _ = fs::create_dir_all(&log_dir);
        let log_file_path = log_dir.join(format!("{}.log", source.name));

        Self {
            source,
            audio_tracks,
            audio_bitrate,
            child: None,
            segment_duration_secs,
            enable_preview,
            recent_logs: Arc::new(Mutex::new(VecDeque::with_capacity(50))),
            log_file_path,
            frames: PreviewFrames::default(),
            detected_format: Arc::new(Mutex::new(None)),
            health_metrics: Arc::new(Mutex::new(StreamHealth::default())),
        }
    }

    pub fn throttle_preview(&self, enabled: bool) {
        // Leave some scheduling tolerance around the 15 Hz target.
        self.frames.throttle.store(if enabled { 62 } else { 0 }, Ordering::Relaxed);
    }

    pub fn get_health(&self) -> StreamHealth {
        self.health_metrics.lock().map(|h| *h).unwrap_or_default()
    }

    pub fn source_name(&self) -> &str {
        &self.source.name
    }

    pub fn get_recent_logs(&self) -> Vec<String> {
        if let Ok(logs) = self.recent_logs.lock() {
            logs.iter().cloned().collect()
        } else {
            vec![]
        }
    }

    pub fn configure_preview(&mut self, ctx: &egui::Context, fps: u32, format: PreviewFormat) {
        self.frames.format = format;
        self.frames.ctx = Some(ctx.clone());
        self.frames.fps = fps;
    }

    pub fn take_preview(&self, scratch: &mut Vec<u8>) -> bool {
        self.frames.take(scratch)
    }

    pub fn log_file_path(&self) -> &Path {
        &self.log_file_path
    }

    pub fn start(&mut self, buffer_dir: &Path) -> Result<()> {
        let segment_pattern = buffer_dir
            .join(format!("{}_%Y%m%d_%H%M%S.mp4", self.source.name))
            .to_string_lossy()
            .to_string();

        let raw_fps = self.source.fps.unwrap_or(60);
        let fps = if raw_fps < 24 { 30 } else { raw_fps };
        let gop_size = fps * self.segment_duration_secs as u32;

        let in_fps = fps.min(60);

        let enabled_tracks: Vec<&AudioTrackConfig> = self
            .audio_tracks
            .iter()
            .filter(|t| t.enabled && t.device_id != "none")
            .collect();

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y"]);

        let enabled_configs: Vec<AudioTrackConfig> = enabled_tracks.iter().map(|&t| t.clone()).collect();
        cmd.args(crate::platform::CurrentPlatform.build_recording_input_args(
            &self.source.video_device,
            in_fps,
            &enabled_configs,
        ));

        let filter = recording_filter(
            self.source.resolution.as_deref(), fps, self.enable_preview.then(|| (self.frames.format, self.frames.limit())),
        );
        cmd.args(["-filter_complex", &filter, "-map", "[rec]"]);

        // Map each audio stream as a discrete track with title/handler metadata and enabled disposition for Premiere Pro / DaVinci Resolve
        for (i, track) in enabled_tracks.iter().enumerate() {
            let input_idx = crate::platform::CurrentPlatform.audio_input_index(i);
            cmd.args(["-map", &format!("{}:a", input_idx)]);
            if (track.volume - 1.0).abs() > 0.005 {
                cmd.args([
                    &format!("-filter:a:{}", i),
                    &format!("volume={:.3}", track.volume.clamp(0.0, 4.0)),
                ]);
            }
            cmd.args([
                &format!("-metadata:s:a:{}", i),
                &format!("title={}", track.name),
                &format!("-metadata:s:a:{}", i),
                &format!("handler_name={}", track.name),
                &format!("-disposition:a:{}", i),
                "default",
            ]);
        }

        // Output framerate & GOP boundary alignment (Crucial for segmenting)
        cmd.args(["-r", &fps.to_string()]);
        cmd.args(["-g", &gop_size.to_string()]);

        // Video encoder settings
        cmd.args([
            "-c:v",
            &self.source.encoder,
            "-b:v",
            &self.source.video_bitrate,
            "-pix_fmt",
            "yuv420p",
        ]);

        // Platform-specific real-time hardware encoder optimizations to eliminate frame drops
        if self.source.encoder.contains("videotoolbox") {
            cmd.args(["-realtime", "1", "-prio_speed", "1"]);
        } else if self.source.encoder.contains("nvenc") {
            cmd.args(["-preset", "p1", "-tune", "ll", "-zerolatency", "1"]);
        } else if self.source.encoder.contains("qsv") {
            cmd.args(["-preset", "veryfast", "-low_power", "1"]);
        } else if self.source.encoder.contains("amf") {
            cmd.args(["-usage", "lowlatency"]);
        }

        // Audio encoder settings (applied to all mapped audio tracks; uniform 48kHz stereo for NLE multitrack import)
        if !enabled_tracks.is_empty() {
            cmd.args([
                "-c:a",
                "aac",
                "-b:a",
                &self.audio_bitrate,
                "-ar",
                "48000",
                "-ac",
                "2",
            ]);
        }

        // Segment muxer settings for rolling buffer
        cmd.args([
            "-f",
            "segment",
            "-segment_time",
            &self.segment_duration_secs.to_string(),
            "-segment_format",
            "mp4",
            "-reset_timestamps",
            "1",
            "-strftime",
            "1",
            &segment_pattern,
        ]);

        // Output 1: Live Preview Pipe (only when enable_preview is true)
        if self.enable_preview {
            cmd.args([
                "-map", "[prev]",
                "-f", "rawvideo",
                "-pix_fmt", self.frames.format.pixel_format(),
                "-threads:v", "1",
                "-flush_packets", "1",
                "pipe:1",
            ]);
            cmd.stdout(Stdio::piped());
        } else {
            cmd.stdout(Stdio::null());
        }

        // Setup pipes
        cmd.stdin(Stdio::piped());
        cmd.stderr(Stdio::piped());

        tracing::info!(
            "Starting recorder for source [{}] (audio tracks: {}) with cmd: {:?}",
            self.source.name,
            enabled_tracks.len(),
            cmd
        );

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn ffmpeg for source {}", self.source.name))?;

        // Background thread to continuously read live preview frames from stdout
        if let Some(stdout) = child.stdout.take() {
            self.frames.drain(stdout);
        }

        // Background thread to continuously drain stderr, avoid pipe stall, and capture live logs
        if let Some(stderr) = child.stderr.take() {
            let logs_arc = Arc::clone(&self.recent_logs);
            let log_path = self.log_file_path.clone();
            let fmt_arc = Arc::clone(&self.detected_format);
            let health_arc = Arc::clone(&self.health_metrics);

            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut file_out = File::create(&log_path).ok();
                let mut line_buf = Vec::with_capacity(256);

                let mut process_line = |line: &str| {
                    if let Some(f) = file_out.as_mut() {
                        let _ = writeln!(f, "{}", line);
                    }

                    if let Some(health) = parse_progress_metrics(line) {
                        if let Ok(mut h) = health_arc.lock() {
                            *h = health;
                        }
                    }

                    if let Some(fmt_str) = parse_detected_format(line, fps) {
                        if let Ok(mut lock) = fmt_arc.lock() {
                            lock.get_or_insert(fmt_str);
                        }
                    }

                    if let Ok(mut logs) = logs_arc.lock() {
                        if logs.len() >= 40 {
                            logs.pop_front();
                        }
                        logs.push_back(line.to_string());
                    }
                };

                loop {
                    let available = match reader.fill_buf() {
                        Ok(buf) if buf.is_empty() => break,
                        Ok(buf) => buf,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };

                    let mut consumed = 0;
                    for &b in available {
                        consumed += 1;
                        if b == b'\r' || b == b'\n' {
                            if !line_buf.is_empty() {
                                let line = String::from_utf8_lossy(&line_buf).to_string();
                                line_buf.clear();
                                process_line(&line);
                            }
                        } else {
                            line_buf.push(b);
                        }
                    }
                    reader.consume(consumed);
                }

                if !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf).to_string();
                    process_line(&line);
                }
            });
        }

        self.child = Some(child);
        Ok(())
    }

    pub fn get_detected_format(&self) -> Option<String> {
        self.detected_format.lock().ok().and_then(|f| f.clone())
    }

    /// Check if child process is healthy. If it exited, returns error with recent logs.
    pub fn check_health(&mut self) -> Result<()> {
        if let Some(child) = &mut self.child {
            match child.try_wait()? {
                Some(status) => {
                    let recent = self.get_recent_logs();
                    // The final AAC statistics often hide the original muxer failure.
                    let start = recent.iter().position(|line| line.contains("Failed to open segment"))
                        .unwrap_or_else(|| recent.len().saturating_sub(5));
                    let err_summary = recent[start..].iter().take(5).cloned().collect::<Vec<_>>().join("\n");

                    bail!(
                        "Stream [{}] stopped unexpectedly (exit: {}).\nFFmpeg details:\n{}",
                        self.source.name,
                        status,
                        if err_summary.is_empty() { "No stderr captured" } else { &err_summary }
                    );
                }
                None => Ok(()),
            }
        } else {
            bail!("Recorder not running");
        }
    }

    #[allow(dead_code)]
    pub fn is_running(&mut self) -> bool {
        if let Some(child) = &mut self.child {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        }
    }

    pub fn stop(&mut self) -> Result<()> {
        if let Some(child) = self.child.take() {
            tracing::info!("Stopping recorder for source [{}]...", self.source.name);
            stop_child_gracefully(child, &self.source.name, Duration::from_secs(3));
        }
        Ok(())
    }
}

impl Drop for StreamRecorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub struct AudioTrackMonitor {
    #[cfg(target_os = "windows")]
    _stream: Option<cpal::Stream>,
    #[cfg(not(target_os = "windows"))]
    child: Option<Child>,
    peak_left: Arc<AtomicU32>,  // (0..10000)
    peak_right: Arc<AtomicU32>, // (0..10000)
    device_identifier: String,
    #[allow(dead_code)]
    device_index: usize,
}

impl AudioTrackMonitor {
    pub fn new(device_identifier: impl Into<String>) -> Self {
        let identifier = device_identifier.into();
        let device_index = identifier.parse::<usize>().unwrap_or(0);
        let peak_left = Arc::new(AtomicU32::new(0));
        let peak_right = Arc::new(AtomicU32::new(0));

        #[cfg(target_os = "windows")]
        let stream = crate::platform::windows::start_cpal_monitor(
            &identifier,
            Arc::clone(&peak_left),
            Arc::clone(&peak_right),
        );

        #[cfg(not(target_os = "windows"))]
        let child = {
            let mut cmd = Command::new("ffmpeg");
            cmd.arg("-y");
            cmd.args(crate::platform::CurrentPlatform.build_audio_monitor_args(&identifier));
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::null());

            let mut child = cmd.spawn().ok();

            if let Some(ch) = child.as_mut() {
                if let Some(stdout) = ch.stdout.take() {
                    let peak_l = Arc::clone(&peak_left);
                    let peak_r = Arc::clone(&peak_right);
                    thread::spawn(move || {
                        use std::io::Read;
                        let mut reader = BufReader::with_capacity(1024, stdout);
                        let mut buf = [0u8; 1024]; // 128 stereo frames of 8kHz f32le = 16ms
                        while reader.read_exact(&mut buf).is_ok() {
                            let mut max_l: f32 = 0.0;
                            let mut max_r: f32 = 0.0;
                            for frame in buf.chunks_exact(8) {
                                let l = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]).abs();
                                let r = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]).abs();
                                if l > max_l {
                                    max_l = l;
                                }
                                if r > max_r {
                                    max_r = r;
                                }
                            }
                            // Scale response slightly so natural speech is well-represented in the green/amber zones
                            let boost_l = (max_l * 2.5).clamp(0.0, 1.0);
                            let boost_r = (max_r * 2.5).clamp(0.0, 1.0);
                            peak_l.store((boost_l * 10000.0) as u32, Ordering::Relaxed);
                            peak_r.store((boost_r * 10000.0) as u32, Ordering::Relaxed);
                        }
                        peak_l.store(0, Ordering::Relaxed);
                        peak_r.store(0, Ordering::Relaxed);
                    });
                }
            }
            child
        };

        Self {
            #[cfg(target_os = "windows")]
            _stream: stream,
            #[cfg(not(target_os = "windows"))]
            child,
            peak_left,
            peak_right,
            device_identifier: identifier,
            device_index,
        }
    }

    #[allow(dead_code)]
    pub fn device_index(&self) -> usize {
        self.device_index
    }

    pub fn device_identifier(&self) -> &str {
        &self.device_identifier
    }

    pub fn get_peaks(&self) -> (f32, f32) {
        #[cfg(target_os = "windows")]
        let (val_l, val_r) = (
            self.peak_left.swap(0, Ordering::Relaxed),
            self.peak_right.swap(0, Ordering::Relaxed),
        );
        #[cfg(not(target_os = "windows"))]
        let (val_l, val_r) = (
            self.peak_left.load(Ordering::Relaxed),
            self.peak_right.load(Ordering::Relaxed),
        );
        ((val_l as f32) / 10000.0, (val_r as f32) / 10000.0)
    }

    #[allow(dead_code)]
    pub fn get_peak(&self) -> f32 {
        let (l, r) = self.get_peaks();
        l.max(r)
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self._stream = None;
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

impl Drop for AudioTrackMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_renderer_only_receives_latest_complete_frame() {
        let frames = PreviewFrames { format: PreviewFormat::Nv12, ..Default::default() };
        let mut bytes = vec![1; PreviewFormat::Nv12.frame_size()];
        bytes.extend(vec![2; PreviewFormat::Nv12.frame_size()]);
        bytes.extend([3; 100]);
        frames.drain(std::io::Cursor::new(bytes)).join().unwrap();
        let mut scratch = Vec::new();
        assert!(frames.take(&mut scratch));
        assert_eq!(scratch.len(), PreviewFormat::Nv12.frame_size());
        assert!(scratch.iter().all(|b| *b == 2));
        assert!(!frames.take(&mut scratch));
    }

    #[test]
    fn preview_preserves_recorded_frames_and_caps_before_scaling() {
        assert!(PreviewFormat::Nv12.filter(60).starts_with("fps="));
        assert_eq!(recording_filter(None, 60, None), "[0:v]fps=60[rec]");
        // Compare actual output timestamps and checksums, without opening capture devices.
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            assert!(std::env::var_os("CI").is_none(), "CI requires FFmpeg");
            return;
        }
        let run = |input: u32, limit: Option<u32>, format: PreviewFormat| {
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=320x240:rate={input}:duration=1"),
                "-filter_complex",
                &recording_filter(Some("320x180"), input, limit.map(|fps| (format, fps))),
                "-map",
                "[rec]",
                "-f",
                "framemd5",
                "pipe:1",
            ]);
            if limit.is_some() {
                cmd.args([
                    "-map", "[prev]", "-pix_fmt", format.pixel_format(), "-f", "framemd5", "pipe:2",
                ]);
            }
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let count = String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter(|l| l.starts_with("0,"))
                .count();
            assert_eq!(count, limit.map_or(0, |fps| fps.min(input)) as usize);
            output.stdout
        };
        let baseline = run(60, None, PreviewFormat::Nv12);
        assert_eq!(
            String::from_utf8_lossy(&baseline)
                .lines()
                .filter(|l| l.starts_with("0,"))
                .count(),
            60
        );
        assert_eq!(run(60, Some(60), PreviewFormat::Nv12), baseline);
        assert_eq!(run(60, Some(30), PreviewFormat::Nv12), baseline);
        assert_eq!(run(60, Some(60), PreviewFormat::Rgba), baseline);
        assert_eq!(run(30, Some(60), PreviewFormat::Nv12), run(30, None, PreviewFormat::Nv12));
    }

    #[test]
    fn test_parse_progress_metrics_realtime() {
        let sample = "frame=   26 fps= 26.5 q=-0.0 size=N/A time=00:00:01.07 bitrate=N/A speed=1.07x elapsed=0:00:01.01";
        let metrics = parse_progress_metrics(sample).expect("should parse");
        assert_eq!(metrics.frames_processed, 26);
        assert!((metrics.current_fps - 26.5).abs() < 0.01);
        assert!((metrics.speed_ratio - 1.07).abs() < 0.01);
        assert!(!metrics.is_lagging);
    }

    #[test]
    fn test_parse_progress_metrics_lagging() {
        let sample = "frame=  124 fps= 24.0 q=-0.0 Lq=-0.0 size=N/A time=00:00:04.16 bitrate=N/A speed=0.85x elapsed=0:00:04.04";
        let metrics = parse_progress_metrics(sample).expect("should parse");
        assert_eq!(metrics.frames_processed, 124);
        assert!((metrics.current_fps - 24.0).abs() < 0.01);
        assert!((metrics.speed_ratio - 0.85).abs() < 0.01);
        assert!(metrics.is_lagging);
    }

    #[test]
    fn test_parse_progress_metrics_carriage_returns() {
        let sample = "frame=   10 fps=10.0 speed=1.00x\rframe=   20 fps=30.0 speed=0.92x";
        let metrics = parse_progress_metrics(sample).expect("should parse last update");
        assert_eq!(metrics.frames_processed, 20);
        assert!((metrics.current_fps - 30.0).abs() < 0.01);
        assert!((metrics.speed_ratio - 0.92).abs() < 0.01);
        assert!(metrics.is_lagging);
    }

    #[test]
    fn test_reader_splits_on_carriage_returns_and_newlines() {
        use std::io::Cursor;
        let data = b"line 1\rframe= 10 fps=30.0 speed=1.00x\rframe= 20 fps=60.0 speed=1.02x\nline 4\r\n";
        let mut reader = BufReader::new(Cursor::new(data));
        let mut lines = Vec::new();
        let mut line_buf = Vec::new();

        loop {
            let available = match reader.fill_buf() {
                Ok(buf) if buf.is_empty() => break,
                Ok(buf) => buf,
                Err(_) => break,
            };
            let mut consumed = 0;
            for &b in available {
                consumed += 1;
                if b == b'\r' || b == b'\n' {
                    if !line_buf.is_empty() {
                        lines.push(String::from_utf8_lossy(&line_buf).to_string());
                        line_buf.clear();
                    }
                } else {
                    line_buf.push(b);
                }
            }
            reader.consume(consumed);
        }

        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "line 1");
        assert_eq!(lines[1], "frame= 10 fps=30.0 speed=1.00x");
        assert_eq!(lines[2], "frame= 20 fps=60.0 speed=1.02x");
        assert_eq!(lines[3], "line 4");
    }
}

