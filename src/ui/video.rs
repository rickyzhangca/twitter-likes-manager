//! Inline video playback. GPUI has no video element, so frames are
//! decoded by an `ffmpeg` child process (real-time paced, fixed size, BGRA)
//! and shown as images. Clicking the tile still opens the file with sound.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use gpui_kit::{App, RenderImage, Window};

/// Longest side of decoded frames inline, and in the lightbox.
pub const INLINE_SIDE: f32 = 854.;
// GPUI's sprite atlas doesn't show streamed frames larger than 1024 px.
pub const LIGHTBOX_SIDE: f32 = 1024.;

/// Frame size for a video of this width/height ratio (16:9 when unknown); even sides.
fn frame_size(aspect: Option<f32>, max_side: f32) -> (u32, u32) {
    let aspect = aspect.unwrap_or(16. / 9.).clamp(0.25, 4.);
    let (w, h) = if aspect >= 1. {
        (max_side, max_side / aspect)
    } else {
        (max_side * aspect, max_side)
    };
    let even = |side: f32| ((side / 2.).round() as u32).max(1) * 2;
    (even(w), even(h))
}

#[derive(Default)]
struct Shared {
    latest: Option<Vec<u8>>,
    done: bool,
}

pub struct VideoPlayer {
    pub path: PathBuf,
    width: u32,
    height: u32,
    frame: Option<Arc<RenderImage>>,
    shared: Arc<Mutex<Shared>>,
    child: Child,
    /// `ffplay` playing the sound track, when sound is on.
    audio: Option<Child>,
    finished: bool,
}

pub fn ffmpeg_path() -> Option<PathBuf> {
    // Apps started from Finder don't inherit the shell's PATH.
    [
        "/opt/homebrew/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/usr/bin/ffmpeg",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.exists())
    .or_else(|| {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("ffmpeg"))
                .find(|path| path.exists())
        })
    })
}

/// Width/height of a video's picture, read with ffprobe (next to ffmpeg).
pub fn probe_aspect(ffmpeg: &Path, path: &Path) -> Option<f32> {
    let output = Command::new(ffmpeg.with_file_name("ffprobe"))
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args([
            "stream=width,height:stream_side_data=rotation",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let mut size = lines.next()?.split(',');
    let width: f32 = size.next()?.trim().parse().ok()?;
    let height: f32 = size.next()?.trim().parse().ok()?;
    // Phone videos may be stored sideways with a rotation flag.
    let rotated = lines.any(|line| matches!(line.trim(), "90" | "-90" | "270" | "-270"));
    (width > 0. && height > 0.).then(|| {
        if rotated {
            height / width
        } else {
            width / height
        }
    })
}

impl VideoPlayer {
    pub fn start(
        ffmpeg: &Path,
        path: &Path,
        aspect: Option<f32>,
        max_side: f32,
        looped: bool,
        sound: bool,
    ) -> Option<Self> {
        let (width, height) = frame_size(aspect, max_side);
        let filter = format!(
            "scale={width}:{height}:force_original_aspect_ratio=decrease,\
             pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,format=bgra"
        );
        let mut command = Command::new(ffmpeg);
        command.args(["-v", "error", "-nostdin", "-re"]);
        if looped {
            command.args(["-stream_loop", "-1"]);
        }
        let mut child = command
            .arg("-i")
            .arg(path)
            .args([
                "-an", "-vf", &filter, "-f", "rawvideo", "-pix_fmt", "bgra", "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        // Sound comes from a separate ffplay started at the same moment; both run in real time.
        let ffplay = ffmpeg.with_file_name("ffplay");
        let audio = (sound && ffplay.exists())
            .then(|| {
                let mut command = Command::new(&ffplay);
                command.args(["-nodisp", "-autoexit", "-vn", "-loglevel", "quiet"]);
                if looped {
                    command.args(["-loop", "0"]);
                }
                command
                    .arg(path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()
            })
            .flatten();
        if let Some(audio) = &audio {
            // If the app quits without dropping the player, don't leave sound playing.
            let script = format!(
                "while kill -0 {app} 2>/dev/null && kill -0 {audio} 2>/dev/null; do sleep 1; done; kill {audio} 2>/dev/null",
                app = std::process::id(),
                audio = audio.id()
            );
            if let Ok(mut watchdog) = Command::new("/bin/sh")
                .args(["-c", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                // Reap it when it exits so it doesn't linger as a zombie.
                std::thread::spawn(move || {
                    let _ = watchdog.wait();
                });
            }
        }

        let mut stdout = child.stdout.take()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let writer = shared.clone();
        std::thread::spawn(move || {
            let size = (width * height * 4) as usize;
            loop {
                let mut buffer = vec![0u8; size];
                if stdout.read_exact(&mut buffer).is_err() {
                    break;
                }
                writer.lock().unwrap().latest = Some(buffer);
            }
            writer.lock().unwrap().done = true;
        });

        Some(Self {
            path: path.to_owned(),
            width,
            height,
            frame: None,
            shared,
            child,
            audio,
            finished: false,
        })
    }

    /// Swaps in the newest decoded frame. Returns true when the picture changed.
    pub fn pump(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let (latest, done) = {
            let mut shared = self.shared.lock().unwrap();
            (shared.latest.take(), shared.done)
        };
        if done && latest.is_none() {
            self.finished = true;
        }
        let Some(bytes) = latest else {
            return false;
        };
        let Some(buffer) = image::RgbaImage::from_raw(self.width, self.height, bytes) else {
            return false;
        };
        let next = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        if let Some(previous) = self.frame.replace(next) {
            // Each frame is a texture in the sprite atlas; free it right away.
            cx.drop_image(previous, Some(window));
        }
        true
    }

    pub fn frame(&self) -> Option<Arc<RenderImage>> {
        self.frame.clone()
    }

    /// Played to the end (never true for looped playback).
    pub fn finished(&self) -> bool {
        self.finished
    }

    pub fn stop(mut self, window: &mut Window, cx: &mut App) {
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, Some(window));
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(audio) = &mut self.audio {
            let _ = audio.kill();
            let _ = audio.wait();
        }
    }
}
