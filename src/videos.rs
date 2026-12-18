// The video library: a file sent by the page or a link (YouTube, TikTok, Instagram...) becomes what a WhatsApp call
// carries, ready before any call.
// Flow: file (copied to the pendrive) or link (yt-dlp) → probe (duration, sound? portrait?) → one ffmpeg: H.264
//       baseline lying down at most 960 × 540 (a portrait video turned, its turn kept in meta.json), one slice per
//       frame at 15 fps (each call decodes it and encodes it again live, outgoing.rs) + 16 kHz mono PCM + a
//       thumbnail → meta.json "pronto". Every step updates the window's list.
// Folder: dados/videos/<id>/{meta.json, video.h264, audio.pcm, thumb.jpg}

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::paths;
use crate::state::SharedApp;

#[derive(Clone, Serialize, Deserialize)]
pub struct Video {
    pub id: String,
    pub name: String,
    /// baixando | convertendo | pronto | erro
    pub status: String,
    /// 0..1 of the current step.
    pub progress: f32,
    pub seconds: f64,
    pub error: Option<String>,
    pub created: i64,
    /// The turn the picture goes with, in the frame bits' count (1 = the phone turns it a quarter counter-clockwise):
    /// a video in portrait is converted lying down, the way a phone's camera sends, and turned back up over there.
    #[serde(default)]
    pub orientation: u8,
}

/// A portrait video is stored turned a quarter clockwise (lying down); this is the turn that brings it back up.
pub const PORTRAIT_TURN: u8 = 1;

pub fn folder(app: &SharedApp, id: &str) -> PathBuf {
    app.videos_dir().join(id)
}

/// Ids are made here (digits and a dash): anything else coming from the page is refused.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

fn new_id() -> String {
    let now = chrono::Local::now();
    format!("{}-{:03}", now.format("%Y%m%d%H%M%S"), now.timestamp_subsec_millis())
}

fn save(app: &SharedApp, video: &Video) {
    let dir = folder(app, &video.id);
    if let Ok(text) = serde_json::to_string_pretty(video) {
        let _ = std::fs::write(dir.join("meta.json"), text);
    }
    if let Ok(mut list) = app.videos.lock() {
        match list.iter_mut().find(|v| v.id == video.id) {
            Some(found) => *found = video.clone(),
            None => list.insert(0, video.clone()),
        }
    }
    app.repaint();
}

fn load(app: &SharedApp, id: &str) -> Option<Video> {
    let text = std::fs::read_to_string(folder(app, id).join("meta.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn get(app: &SharedApp, id: &str) -> Option<Video> {
    if !valid_id(id) {
        return None;
    }
    load(app, id)
}

/// Every video on the pendrive, newest first.
fn list(app: &SharedApp) -> Vec<Video> {
    let mut videos: Vec<Video> = std::fs::read_dir(app.videos_dir())
        .map(|d| d.filter_map(|e| e.ok()).filter_map(|e| load(app, &e.file_name().to_string_lossy())).collect())
        .unwrap_or_default();
    videos.sort_by(|a, b| b.created.cmp(&a.created));
    videos
}

/// At start: the library is read into the window's list, and what was being downloaded or converted when the
/// program closed is marked as interrupted.
pub fn load_library(app: &SharedApp) {
    let videos = list(app);
    if let Ok(mut cache) = app.videos.lock() {
        *cache = videos.clone();
    }
    for mut video in videos {
        if video.status == "baixando" || video.status == "convertendo" {
            video.status = "erro".into();
            video.error = Some("Interrompido: o programa foi fechado no meio. Envie de novo.".into());
            save(app, &video);
        }
    }
}

pub fn delete(app: &SharedApp, id: &str) {
    if !valid_id(id) {
        return;
    }
    let _ = std::fs::remove_dir_all(folder(app, id));
    if let Ok(mut list) = app.videos.lock() {
        list.retain(|v| v.id != id);
    }
    app.repaint();
}

fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
    let name = name.trim();
    if name.is_empty() { "Vídeo".into() } else { name.to_string() }
}

/// A new entry, before the bytes arrive.
pub fn create(app: &SharedApp, name: &str, status: &str) -> Video {
    let video = Video {
        id: new_id(),
        name: clean_name(name),
        status: status.into(),
        progress: 0.0,
        seconds: 0.0,
        error: None,
        created: chrono::Local::now().timestamp_millis(),
        orientation: 0,
    };
    let _ = std::fs::create_dir_all(folder(app, &video.id));
    save(app, &video);
    video
}

fn fail(app: &SharedApp, video: &mut Video, message: String) {
    log::warn!("vídeo {}: {message}", video.id);
    video.status = "erro".into();
    video.error = Some(message);
    save(app, video);
}

/// A file picked on the computer: copied to the pendrive, then converted (the copy goes when it is done).
pub fn add_file(app: SharedApp, source: PathBuf) {
    let name = source.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Vídeo".into());
    let mut video = create(&app, &name, "convertendo");
    tokio::spawn(async move {
        let extension = source.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_else(|| "mp4".into());
        let original = folder(&app, &video.id).join(format!("original.{extension}"));
        if let Err(error) = tokio::fs::copy(&source, &original).await {
            return fail(&app, &mut video, format!("Não consegui copiar o arquivo: {error}"));
        }
        if let Err(error) = convert(&app, &mut video, &original).await {
            fail(&app, &mut video, error);
        }
        let _ = tokio::fs::remove_file(&original).await;
    });
}

/// A link: yt-dlp downloads it (video + sound merged by our ffmpeg), then it is converted.
pub fn add_link(app: SharedApp, url: String) {
    let mut video = create(&app, &url, "baixando");
    tokio::spawn(async move {
        let dir = folder(&app, &video.id);
        let mut command = paths::command(&paths::tool(&app.base, "yt-dlp"));
        command
            .arg("--no-playlist")
            .arg("--newline")
            .arg("--no-simulate")
            .args(["--print", "before_dl:TITLE:%(title)s"])
            // --print silences everything else: the progress comes back as its own line
            .arg("--progress")
            .args(["--progress-template", "download:PROGRESS:%(progress._percent)s"])
            .args(["-f", "bv*[height<=1280]+ba/b[height<=1280]/bv*+ba/b"])
            .args(["--merge-output-format", "mp4"]);
        // Picture and sound come apart and ffmpeg joins them: the pendrive's, or the system's (found on PATH)
        if let Some(ffmpeg) = paths::bundled(&app.base, "ffmpeg") {
            command.arg("--ffmpeg-location").arg(ffmpeg);
        }
        command
            .arg("-P")
            .arg(&dir)
            .args(["-o", "original.%(ext)s"])
            .arg(&url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return fail(&app, &mut video, format!("Não consegui abrir o yt-dlp: {error}")),
        };
        let stderr = child.stderr.take();
        let errors = tokio::spawn(async move {
            let mut text = String::new();
            if let Some(stderr) = stderr {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.contains("ERROR") {
                        text = line;
                    }
                }
            }
            text
        });
        if let Some(stdout) = child.stdout.take() {
            let mut lines = BufReader::new(stdout).lines();
            let mut last_sent = 0.0f32;
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(title) = line.strip_prefix("TITLE:") {
                    if video.name.starts_with("http") {
                        video.name = clean_name(title);
                        save(&app, &video);
                    }
                } else if let Some(percent) = line.strip_prefix("PROGRESS:").and_then(|p| p.trim().parse::<f32>().ok()) {
                    video.progress = percent / 100.0;
                    if (video.progress - last_sent).abs() >= 0.02 {
                        last_sent = video.progress;
                        save(&app, &video);
                    }
                }
            }
        }
        let status = child.wait().await;
        let errors = errors.await.unwrap_or_default();
        // The joined file (original.mp4); never a piece left behind (original.f398.mp4) or one half written
        let original = std::fs::read_dir(&dir).ok().and_then(|d| {
            d.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| {
                p.file_name().is_some_and(|n| {
                    let n = n.to_string_lossy();
                    n.starts_with("original.") && n.matches('.').count() == 1 && !n.ends_with(".part")
                })
            })
        });
        for leftover in std::fs::read_dir(&dir).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default() {
            let piece = leftover.file_name().is_some_and(|n| n.to_string_lossy().starts_with("original.")) && Some(&leftover) != original.as_ref();
            if piece {
                let _ = std::fs::remove_file(leftover);
            }
        }
        let Some(original) = original.filter(|_| status.as_ref().is_ok_and(|s| s.success())) else {
            let reason = if errors.is_empty() { "o link não foi baixado".to_string() } else { errors.replace("ERROR: ", "") };
            return fail(&app, &mut video, format!("Não consegui baixar: {reason}"));
        };
        video.status = "convertendo".into();
        video.progress = 0.0;
        save(&app, &video);
        if let Err(error) = convert(&app, &mut video, &original).await {
            fail(&app, &mut video, error);
        }
        let _ = tokio::fs::remove_file(&original).await;
    });
}

/// What ffmpeg says about the input: its duration and whether it has picture and sound.
struct Probe {
    seconds: f64,
    picture: bool,
    sound: bool,
    /// Taller than wide as it plays (the file's rotation already applied, like ffmpeg's decoder does).
    portrait: bool,
}

/// The picture's size in ffmpeg's stream line ("…, 576x1280 [SAR 1:1 …]"); the codec tag ("0x31637661") is not one.
fn frame_size(line: &str) -> Option<(u32, u32)> {
    line.split([',', ' ']).find_map(|part| {
        let (w, h) = part.split_once('x')?;
        let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
        ((16..=16_384).contains(&w) && (16..=16_384).contains(&h)).then_some((w, h))
    })
}

async fn probe(app: &SharedApp, input: &Path) -> Result<Probe, String> {
    let output = paths::command(&paths::tool(&app.base, "ffmpeg"))
        .args(["-hide_banner", "-i"])
        .arg(input)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Não consegui abrir o ffmpeg: {e}"))?;
    let text = String::from_utf8_lossy(&output.stderr);
    let seconds = text
        .split("Duration: ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|clock| {
            let parts: Vec<f64> = clock.trim().split(':').filter_map(|p| p.parse().ok()).collect();
            (parts.len() == 3).then(|| parts[0] * 3600.0 + parts[1] * 60.0 + parts[2])
        })
        .unwrap_or(0.0);
    let video_line = text.lines().find(|l| l.contains("Stream #") && l.contains("Video:") && !l.contains("attached pic"));
    let picture = video_line.is_some();
    let sound = text.lines().any(|l| l.contains("Stream #") && l.contains("Audio:"));
    // A phone's video is often stored lying down with a quarter turn to apply ("displaymatrix: rotation of -90.00
    // degrees", or "rotate: 90" in older ffmpeg): ffmpeg's decoder applies it, so the size swaps
    let turned = text.lines().map(str::trim).any(|l| {
        (l.starts_with("displaymatrix") && (l.contains("rotation of 90") || l.contains("rotation of -90")))
            || (l.starts_with("rotate") && (l.ends_with(" 90") || l.ends_with(" -90") || l.ends_with(" 270")))
    });
    let portrait = video_line.and_then(frame_size).is_some_and(|(w, h)| if turned { w > h } else { h > w });
    Ok(Probe { seconds, picture, sound, portrait })
}

async fn convert(app: &SharedApp, video: &mut Video, input: &Path) -> Result<(), String> {
    let info = probe(app, input).await?;
    if !info.picture {
        return Err("Esse arquivo não tem imagem de vídeo.".into());
    }
    let dir = folder(app, &video.id);
    let mut command = paths::command(&paths::tool(&app.base, "ffmpeg"));
    command.args(["-y", "-hide_banner", "-nostats", "-loglevel", "error", "-progress", "pipe:1", "-i"]).arg(input);
    // The picture always lying down in a 640 × 360 frame (16:9), the way a phone sends its camera (it sent us 320 × 180
    // and then 480 × 270, 18/12/2026): the video fits inside it with black bars, because the phone stretches any other
    // shape to fill its screen (a 640 × 288 Boris came out stretched). A portrait video is turned a quarter clockwise
    // here and every picture carries the turn back (PORTRAIT_TURN). Then 15 fps, baseline, one slice per frame, a
    // keyframe every 2 s with the headers repeated. A call decodes it and encodes it again live (outgoing.rs), so it is
    // kept at a good quality. No "-tune zerolatency": it turns on sliced threads, one slice per core (8 on an 8-core
    // PC, measured 18/12/2026), and slices=1 does not undo it.
    video.orientation = if info.portrait { PORTRAIT_TURN } else { 0 };
    command
        .args(["-map", "0:v:0", "-an", "-sn"])
        .args([
            "-vf",
            "fps=15,transpose=dir=clock:passthrough=landscape,scale=640:360:force_original_aspect_ratio=decrease:force_divisible_by=2,pad=640:360:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=yuv420p",
        ])
        .args(["-c:v", "libx264", "-profile:v", "baseline", "-level", "3.1", "-preset", "veryfast"])
        .args(["-x264-params", "slices=1:sliced-threads=0:aud=1:keyint=30:min-keyint=30:scenecut=0:bframes=0:repeat-headers=1"])
        .args(["-crf", "20", "-maxrate", "2500k", "-bufsize", "5000k", "-f", "h264"])
        .arg(dir.join("video.h264"));
    if info.sound {
        command.args(["-map", "0:a:0", "-vn", "-sn", "-ac", "1", "-ar", "16000", "-f", "s16le"]).arg(dir.join("audio.pcm"));
    }
    command
        .args(["-map", "0:v:0", "-an", "-sn", "-vf", "thumbnail=30,scale=360:-2", "-frames:v", "1"])
        .arg(dir.join("thumb.jpg"));
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|e| format!("Não consegui abrir o ffmpeg: {e}"))?;
    let stderr = child.stderr.take();
    let errors = tokio::spawn(async move {
        let mut text = String::new();
        if let Some(stderr) = stderr {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if text.len() < 600 {
                    text.push_str(&line);
                    text.push('\n');
                }
            }
        }
        text
    });
    if let Some(stdout) = child.stdout.take() {
        let mut lines = BufReader::new(stdout).lines();
        let mut last_sent = 0.0f32;
        while let Ok(Some(line)) = lines.next_line().await {
            let Some(micros) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) else { continue };
            if info.seconds > 0.0 {
                video.progress = ((micros / 1_000_000.0) / info.seconds).clamp(0.0, 1.0) as f32;
                if (video.progress - last_sent).abs() >= 0.02 {
                    last_sent = video.progress;
                    save(app, video);
                }
            }
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let errors = errors.await.unwrap_or_default();
    if !status.success() {
        return Err(format!("A conversão falhou: {}", errors.lines().next().unwrap_or("erro do ffmpeg")));
    }
    if !info.sound {
        // No sound in the file: the call carries silence
        let _ = std::fs::write(dir.join("audio.pcm"), []);
    }
    let units = std::fs::read(dir.join("video.h264")).map(|d| split_units(&d).len()).unwrap_or(0);
    if units == 0 {
        return Err("A conversão não gerou nenhum quadro de vídeo.".into());
    }
    let audio_samples = std::fs::metadata(dir.join("audio.pcm")).map(|m| m.len() / 2).unwrap_or(0);
    video.seconds = (units as f64 / 15.0).max(audio_samples as f64 / 16_000.0);
    video.status = "pronto".into();
    video.progress = 1.0;
    video.error = None;
    save(app, video);
    log::info!("vídeo {} pronto ({:.1} s)", video.id, video.seconds);
    Ok(())
}

/// The access units of an Annex-B stream, split at the delimiters (00 00 00 01 09), with "is a keyframe".
pub fn split_units(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 && data[i + 4] & 0x1f == 9 {
            starts.push(i);
            i += 4;
        }
        i += 1;
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = starts.get(index + 1).copied().unwrap_or(data.len());
            let unit = data[start..end].to_vec();
            let key = is_keyframe(&unit);
            (unit, key)
        })
        .collect()
}

pub fn is_keyframe(unit: &[u8]) -> bool {
    unit.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 5)
}

#[cfg(test)]
mod tests {
    use super::frame_size;

    #[test]
    fn the_size_in_ffmpegs_stream_line_not_the_codec_tag() {
        let line = "  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(progressive), 576x1280 [SAR 1:1 DAR 9:20], 2237 kb/s, 30 fps";
        assert_eq!(frame_size(line), Some((576, 1280)));
        assert_eq!(frame_size("Stream #0:0: Video: vp9, yuv420p(tv), 1920x1080, SAR 1:1"), Some((1920, 1080)));
        assert_eq!(frame_size("Stream #0:1: Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz"), None);
    }
}
