mod config;
mod devices;
mod engine;
mod platform;
mod recorder;
mod remuxer;
mod ring_buffer;
mod tui;
mod ui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;
use config::Config;
use devices::{DeviceManager, DeviceType};
use engine::RecordingEngine;
use ring_buffer::RingBufferManager;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "multirecording",
    about = "High-Performance Multi-Source Video & Flashback Recording for Content Creators",
    version = "0.1.0"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the native graphical interface (Flat Design)
    Gui {
        /// Use the OpenGL renderer with RGBA previews for older graphics drivers.
        #[arg(long)]
        compatibility: bool,
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },

    /// Launch the interactive Terminal User Interface (TUI) with live VU meters & keybinds
    Tui {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },

    /// List all available video capture devices (capture cards, webcams) and audio inputs
    Devices,

    /// Generate a template config.toml configuration file
    Init {
        #[arg(short, long, default_value = "config.toml")]
        path: PathBuf,
    },

    /// Start the interactive Terminal User Interface (TUI) recording & flashback studio
    Run {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },

    /// Show current buffer disk metrics and duration
    Status {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },

    /// Save a flashback clip from the current buffer (lossless remux)
    Save {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
        #[arg(short, long, default_value_t = 300)]
        duration: u64,
    },
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    crate::platform::windows::ensure_ffmpeg_in_path();

    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Gui {
        compatibility: false,
        config: PathBuf::from("config.toml"),
    });

    // Only emit tracing logs to stdout when not in full-screen TUI mode
    if !matches!(command, Commands::Tui { .. } | Commands::Run { .. }) {
        use tracing_subscriber::{filter::Targets, prelude::*};

        // wgpu logs submission waits at INFO on nearly every frame.
        let filter = Targets::new()
            .with_default(tracing::Level::INFO)
            .with_target("wgpu_core::device::resource", tracing::Level::WARN);
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer())
            .with(filter)
            .init();
    }

    match command {
        Commands::Gui { config: config_path, compatibility } => {
            let icon_bytes = include_bytes!("../MultiRecorder.png");
            set_macos_dock_icon(icon_bytes);

            let icon_data = eframe::icon_data::from_png_bytes(icon_bytes).ok();

            let mut viewport = eframe::egui::ViewportBuilder::default()
                .with_inner_size([900.0, 760.0])
                .with_min_inner_size([800.0, 600.0])
                .with_title("MultiRecording Pro");

            if let Some(icon) = icon_data {
                viewport = viewport.with_icon(icon);
            }

            let launch = |renderer| {
                let config_path = config_path.clone();
                eframe::run_native(
                    "MultiRecording Pro",
                    eframe::NativeOptions {
                        viewport: viewport.clone(),
                        renderer,
                        ..Default::default()
                    },
                    Box::new(move |cc| {
                        set_macos_dock_icon(include_bytes!("../MultiRecorder.png"));
                        Ok(Box::new(ui::MultiRecordingApp::new(cc, config_path)))
                    }),
                )
            };

            if compatibility {
                launch(eframe::Renderer::Glow)
            } else {
                match launch(eframe::Renderer::Wgpu) {
                    Err(eframe::Error::Wgpu(error)) => {
                        tracing::warn!("GPU initialization failed ({error}), retrying with OpenGL");
                        launch(eframe::Renderer::Glow)
                    }
                    result => result,
                }
            }
            .map_err(|e| anyhow::anyhow!("UI error: {}", e))?;
        }

        Commands::Devices => {
            println!("{}", "════════════════════════════════════════════════════════════════".cyan().bold());
            println!("{}", "                 DISCOVERED HARDWARE DEVICES                    ".green().bold());
            println!("{}", "════════════════════════════════════════════════════════════════".cyan().bold());

            let devices = DeviceManager::list_devices()?;

            let video_devs: Vec<_> = devices.iter().filter(|d| d.device_type == DeviceType::Video).collect();
            let audio_in_devs: Vec<_> = devices.iter().filter(|d| d.device_type == DeviceType::AudioInput).collect();
            let audio_out_devs: Vec<_> = devices.iter().filter(|d| d.device_type == DeviceType::AudioOutput).collect();

            println!("\n{}", "📹 VIDEO SOURCES (Capture Cards, Cameras, Screens):".yellow().bold());
            if video_devs.is_empty() {
                println!("  No video devices found.");
            } else {
                for dev in video_devs {
                    println!("  [{}] {}", dev.index.to_string().cyan().bold(), dev.name);
                }
            }

            println!("\n{}", "🎙 AUDIO INPUTS (Mics, HDMI Audio, Interfaces):".yellow().bold());
            if audio_in_devs.is_empty() {
                println!("  No audio inputs found.");
            } else {
                for dev in audio_in_devs {
                    println!("  [{}] {}", dev.index.to_string().cyan().bold(), dev.name);
                }
            }

            println!("\n{}", "🔊 AUDIO OUTPUTS (Speakers, AirPods, Headphones):".yellow().bold());
            if audio_out_devs.is_empty() {
                println!("  No audio outputs found.");
            } else {
                for dev in audio_out_devs {
                    println!("  • {}", dev.name.cyan().bold());
                }
            }
            #[cfg(target_os = "macos")]
            println!("\nTip: To route audio outputs (Speakers/AirPods) into a recording track, use BlackHole loopback or Multi-Output Device.");
            #[cfg(not(target_os = "macos"))]
            println!("\nTip: Audio outputs can be recorded directly using WASAPI loopback without extra drivers.");
        }

        Commands::Init { path } => {
            if path.exists() {
                println!("Config file already exists at {:?}", path);
            } else {
                let default_cfg = Config::default();
                default_cfg.save_to_file(&path)?;
                println!("✔ Created default configuration at {:?}", path);
                println!("Edit `config.toml` to select your capture card and webcam device indices.");
            }
        }

        Commands::Tui { config: config_path } | Commands::Run { config: config_path } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                let cfg = if config_path.exists() {
                    Config::load_from_file(&config_path)?
                } else {
                    let default_cfg = Config::default();
                    default_cfg.save_to_file(&config_path)?;
                    default_cfg
                };

                let mut engine = RecordingEngine::with_config_path(cfg, config_path);
                engine.run().await
            })?;
        }

        Commands::Status { config: config_path } => {
            let cfg = Config::load_from_file(&config_path)?;
            println!("Buffer Directory: {:?}", cfg.buffer_dir);
            for src in &cfg.sources {
                let mgr = RingBufferManager::new(&src.name, &cfg.buffer_dir, cfg.segment_duration_secs);
                let stats = mgr.get_stats()?;
                println!(
                    "Stream [{}]: {} segments | {:.2} MB | ~{}s buffered",
                    src.name.yellow().bold(),
                    stats.segment_count,
                    stats.total_size_mb,
                    stats.estimated_duration_secs
                );
            }
        }

        Commands::Save { config: config_path, duration } => {
            let cfg = Config::load_from_file(&config_path)?;
            let engine = RecordingEngine::new(cfg);
            engine.trigger_flashback(duration)?;
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
pub fn set_macos_dock_icon(png_bytes: &[u8]) {
    use std::ffi::c_void;
    type Id = *mut c_void;
    type Sel = *mut c_void;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        fn objc_getClass(name: *const std::os::raw::c_char) -> Id;
        fn sel_registerName(name: *const std::os::raw::c_char) -> Sel;
        fn objc_msgSend() -> ();
    }

    // SAFETY: Safe Rust cannot directly invoke macOS AppKit Objective-C runtime APIs
    // to configure the process dock icon for standalone CLI executable launches.
    // Soundness invariants maintained:
    // 1. `objc_getClass` lookups are null-checked for NSData, NSImage, and NSApplication before use.
    // 2. `objc_msgSend` is transmuted to exact C-ABI function pointer signatures matching method types.
    // 3. Allocated and initialized Objective-C object references are verified non-null before chaining.
    // 4. Memory buffer passed to `dataWithBytes:length:` is guaranteed valid for the call duration by `png_bytes`.
    unsafe {
        let cls_nsdata = objc_getClass(c"NSData".as_ptr());
        let cls_nsimage = objc_getClass(c"NSImage".as_ptr());
        let cls_nsapp = objc_getClass(c"NSApplication".as_ptr());

        if cls_nsdata.is_null() || cls_nsimage.is_null() || cls_nsapp.is_null() {
            return;
        }

        let sel_data_with_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let sel_alloc: unsafe extern "C" fn(Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let sel_init_with_data: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let sel_shared_app: unsafe extern "C" fn(Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let sel_set_icon: unsafe extern "C" fn(Id, Sel, Id) -> () =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());

        let sel_data = sel_registerName(c"dataWithBytes:length:".as_ptr());
        let sel_alloc_id = sel_registerName(c"alloc".as_ptr());
        let sel_init_id = sel_registerName(c"initWithData:".as_ptr());
        let sel_shared_id = sel_registerName(c"sharedApplication".as_ptr());
        let sel_set_icon_id = sel_registerName(c"setApplicationIconImage:".as_ptr());

        let data = sel_data_with_bytes(cls_nsdata, sel_data, png_bytes.as_ptr() as *const c_void, png_bytes.len());
        if data.is_null() {
            return;
        }

        let image_alloc = sel_alloc(cls_nsimage, sel_alloc_id);
        let image = sel_init_with_data(image_alloc, sel_init_id, data);
        if image.is_null() {
            return;
        }

        let app = sel_shared_app(cls_nsapp, sel_shared_id);
        if !app.is_null() {
            sel_set_icon(app, sel_set_icon_id, image);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_macos_dock_icon(_png_bytes: &[u8]) {}
