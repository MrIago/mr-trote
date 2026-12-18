// The call on screen: their picture and ours decoded here (OpenH264), their voice and our video's sound on the speakers.
// Flow: the call's live frames → [1] their sound, [4] ours → a short buffer each → mixed → the output device
//                                                                                  (resampled from 16 kHz)
//                               → [2] their picture / [3] ours → one decoder thread each → RGBA, turned upright
//                               → the latest picture of each, read by the window when it draws.
// A picture of theirs that fails to decode breaks the ones after it: the decoder waits for their next keyframe and
// asks for it at once. Every 5 s the log says how their picture decoded.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::calls::Call;

/// A decoded picture, ready to become a texture.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Default)]
pub struct Screen {
    pub picture: Mutex<Option<Picture>>,
    /// Bumped on every new picture: the window uploads a texture only when it changed.
    pub generation: AtomicU64,
}

pub struct Live {
    pub peer: Arc<Screen>,
    pub own: Arc<Screen>,
    pub muted: Arc<AtomicBool>,
    _sound: Option<cpal::Stream>,
}

/// 16 kHz samples of one voice waiting to be played; kept short so it does not drift behind.
const MAX_BUFFERED: usize = 16_000 / 2;

#[derive(Default)]
struct Voice {
    queue: VecDeque<f32>,
    /// Where the resampler stands between the first two samples of the queue.
    position: f64,
}

impl Voice {
    fn push(&mut self, pcm: &[u8]) {
        self.queue.extend(pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0));
        let extra = self.queue.len().saturating_sub(MAX_BUFFERED);
        self.queue.drain(..extra);
    }

    /// The next output sample, linearly resampled from 16 kHz (`step` = 16 kHz / the device's rate); silence while the
    /// queue runs dry, without moving on.
    fn next(&mut self, step: f64) -> f32 {
        if self.queue.len() < 2 {
            return 0.0;
        }
        let index = self.position as usize;
        let fraction = (self.position - index as f64) as f32;
        let a = self.queue.get(index).copied().unwrap_or(0.0);
        let b = self.queue.get(index + 1).copied().unwrap_or(a);
        self.position += step;
        let used = (self.position as usize).min(self.queue.len());
        self.queue.drain(..used);
        self.position -= used as f64;
        a + (b - a) * fraction
    }
}

/// Their voice and what we send (the video's sound), played together.
#[derive(Default)]
struct Voices {
    theirs: Voice,
    ours: Voice,
}

type SoundBuffer = Arc<Mutex<Voices>>;

/// One access unit for a decoder: the bytes, the sender's rotation, and whether it is a keyframe.
type Unit = (Vec<u8>, u8, bool);

impl Live {
    /// Starts showing a call. Lives on the window's thread (the sound stream must stay there).
    pub fn attach(call: &Arc<Call>, ctx: egui::Context, runtime: &tokio::runtime::Handle) -> Self {
        let peer = Arc::new(Screen::default());
        let own = Arc::new(Screen::default());
        let muted = Arc::new(AtomicBool::new(false));
        let buffer: SoundBuffer = Arc::new(Mutex::new(Voices::default()));
        let sound = match open_speakers(buffer.clone(), muted.clone()) {
            Ok(stream) => Some(stream),
            Err(error) => {
                log::warn!("sem som: {error}");
                None
            }
        };

        let peer_tx = spawn_decoder(peer.clone(), ctx.clone(), "de quem atendeu", Some(call.clone()));
        let own_tx = spawn_decoder(own.clone(), ctx, "do Mr. Trote", None);
        let mut frames = call.out.subscribe();
        let call = call.clone();
        runtime.spawn(async move {
            // A picture the decoder had no room for breaks the ones after it: skip to the next keyframe
            let (mut peer_skip, mut own_skip) = (false, false);
            loop {
                let frame = match frames.recv().await {
                    Ok(frame) => frame,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                match frame.first() {
                    Some(1) => {
                        if let Ok(mut voices) = buffer.lock() {
                            voices.theirs.push(&frame[1..]);
                        }
                    }
                    Some(4) => {
                        if let Ok(mut voices) = buffer.lock() {
                            voices.ours.push(&frame[1..]);
                        }
                    }
                    Some(2) if frame.len() > 3 => {
                        let key = frame[1] & 1 == 1;
                        if peer_skip && !key {
                            call.ask_peer_keyframe();
                            continue;
                        }
                        peer_skip = peer_tx.try_send((frame[3..].to_vec(), frame[2] & 3, key)).is_err();
                    }
                    Some(3) if frame.len() > 3 => {
                        let key = frame[1] & 1 == 1;
                        if own_skip && !key {
                            continue;
                        }
                        own_skip = own_tx.try_send((frame[3..].to_vec(), frame[2] & 3, key)).is_err();
                    }
                    _ => {}
                }
            }
        });
        Self { peer, own, muted, _sound: sound }
    }
}

/// One decoder thread: access units in, the latest picture out (turned upright by the sender's rotation), and every
/// 5 s the numbers in the log. With the call (their picture), a failed picture asks the phone for a keyframe.
fn spawn_decoder(screen: Arc<Screen>, ctx: egui::Context, name: &'static str, theirs: Option<Arc<Call>>) -> SyncSender<Unit> {
    let (tx, rx): (SyncSender<Unit>, Receiver<Unit>) = sync_channel(60);
    std::thread::spawn(move || {
        let Ok(mut decoder) = Decoder::new() else {
            log::warn!("decodificador de vídeo não abriu");
            return;
        };
        let mut broken = false;
        let mut numbers = Numbers::default();
        while let Ok((unit, rotation, keyframe)) = rx.recv() {
            numbers.report(name);
            if broken && !keyframe {
                numbers.skipped += 1;
                continue;
            }
            let began = Instant::now();
            let yuv = match decoder.decode(&unit) {
                Ok(Some(yuv)) => yuv,
                Ok(None) => continue,
                Err(_) => {
                    broken = true;
                    numbers.failed += 1;
                    if let Some(call) = &theirs {
                        call.ask_peer_keyframe_now();
                    }
                    continue;
                }
            };
            broken = false;
            let (width, height) = yuv.dimensions();
            if width == 0 || height == 0 {
                continue;
            }
            let mut rgba = vec![0u8; width * height * 4];
            yuv.write_rgba8(&mut rgba);
            let picture = upright(Picture { width, height, rgba }, rotation);
            numbers.size = (picture.width, picture.height);
            if let Ok(mut slot) = screen.picture.lock() {
                *slot = Some(picture);
            }
            screen.generation.fetch_add(1, Ordering::Relaxed);
            ctx.request_repaint();
            numbers.shown(began.elapsed());
        }
    });
    tx
}

/// How their picture decoded since the last line in the log.
struct Numbers {
    since: Instant,
    shown: u32,
    failed: u32,
    skipped: u32,
    total: Duration,
    slowest: Duration,
    size: (usize, usize),
}

impl Default for Numbers {
    fn default() -> Self {
        Self { since: Instant::now(), shown: 0, failed: 0, skipped: 0, total: Duration::ZERO, slowest: Duration::ZERO, size: (0, 0) }
    }
}

impl Numbers {
    fn shown(&mut self, took: Duration) {
        self.shown += 1;
        self.total += took;
        self.slowest = self.slowest.max(took);
    }

    fn report(&mut self, name: &str) {
        if self.since.elapsed() < Duration::from_secs(5) {
            return;
        }
        let average = self.total.as_secs_f64() * 1000.0 / f64::from(self.shown.max(1));
        log::info!(
            "tela {name}: {} imagens em 5 s ({}×{}), {} com defeito, {} puladas até o próximo quadro-chave, {average:.1} ms por imagem (a mais lenta {} ms)",
            self.shown,
            self.size.0,
            self.size.1,
            self.failed,
            self.skipped,
            self.slowest.as_millis()
        );
        *self = Self { size: self.size, ..Self::default() };
    }
}

/// Undoes the turn the sender told: 1 → a quarter counter-clockwise, 3 → a quarter clockwise, 2 → half a turn (the
/// library's own player does the same, and it held a phone upright on 13/11/2026; the recording turns by the same rule).
fn upright(picture: Picture, rotation: u8) -> Picture {
    let (w, h) = (picture.width, picture.height);
    let source = &picture.rgba;
    match rotation {
        1 | 3 => {
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    // Counter-clockwise for 1, clockwise for 3; the new picture is h wide and w tall
                    let (nx, ny) = if rotation == 1 { (y, w - 1 - x) } else { (h - 1 - y, x) };
                    let from = (y * w + x) * 4;
                    let to = (ny * h + nx) * 4;
                    out[to..to + 4].copy_from_slice(&source[from..from + 4]);
                }
            }
            Picture { width: h, height: w, rgba: out }
        }
        2 => {
            let mut out = vec![0u8; w * h * 4];
            for i in 0..w * h {
                let to = (w * h - 1 - i) * 4;
                out[to..to + 4].copy_from_slice(&source[i * 4..i * 4 + 4]);
            }
            Picture { width: w, height: h, rgba: out }
        }
        _ => picture,
    }
}

/// The default speakers, playing both voices at whatever rate the device runs (the same sample on every channel).
fn open_speakers(buffer: SoundBuffer, muted: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("nenhuma saída de som")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let config = supported.config();
    let channels = config.channels as usize;
    let step = 16_000.0 / config.sample_rate as f64;
    let error = |e: cpal::Error| log::warn!("som: {e}");

    // One lock per block the device asks for, not per sample: the audio thread must never wait long
    let mix = move |samples: usize, put: &mut dyn FnMut(usize, f32)| {
        let silent = muted.load(Ordering::Relaxed);
        let Ok(mut voices) = buffer.lock() else {
            (0..samples).for_each(|i| put(i, 0.0));
            return;
        };
        for i in 0..samples {
            let value = voices.theirs.next(step) + voices.ours.next(step);
            put(i, if silent { 0.0 } else { value.clamp(-1.0, 1.0) });
        }
    };

    let stream = match format {
        cpal::SampleFormat::I16 => device.build_output_stream::<i16, _, _>(
            config,
            move |data, _| {
                mix(data.len() / channels, &mut |i, value| {
                    data[i * channels..(i + 1) * channels].fill((value * 32767.0) as i16);
                })
            },
            error,
            None,
        ),
        _ => device.build_output_stream::<f32, _, _>(
            config,
            move |data, _| {
                mix(data.len() / channels, &mut |i, value| data[i * channels..(i + 1) * channels].fill(value));
            },
            error,
            None,
        ),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::{Picture, Voice, Voices, upright};

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn both_voices_play_together_and_a_dry_one_waits() {
        let mut voices = Voices::default();
        voices.theirs.push(&pcm(&[8192, 8192, 8192, 8192]));
        voices.ours.push(&pcm(&[4096, 4096, 4096, 4096]));
        // At the source's own rate the mix is the sum of both, sample by sample
        let mixed = voices.theirs.next(1.0) + voices.ours.next(1.0);
        assert!((mixed - 0.375).abs() < 1e-6, "{mixed}");
        // A voice with less than two samples gives silence and keeps what it has for later
        let mut dry = Voice::default();
        dry.push(&pcm(&[16384]));
        assert_eq!(dry.next(1.0), 0.0);
        assert_eq!(dry.queue.len(), 1);
    }

    /// A 3 × 2 picture whose pixels are numbered 1..6 (row by row), one byte per channel.
    fn picture() -> Picture {
        Picture { width: 3, height: 2, rgba: (1..=6u8).flat_map(|p| [p, p, p, p]).collect() }
    }

    fn pixels(picture: &Picture) -> Vec<u8> {
        picture.rgba.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn the_same_turns_as_the_library_player() {
        // 1 → counter-clockwise (c f / b e / a d), 3 → clockwise (d a / e b / f c), 2 → half a turn
        assert_eq!(pixels(&upright(picture(), 1)), vec![3, 6, 2, 5, 1, 4]);
        assert_eq!(pixels(&upright(picture(), 3)), vec![4, 1, 5, 2, 6, 3]);
        assert_eq!(pixels(&upright(picture(), 2)), vec![6, 5, 4, 3, 2, 1]);
        let turned = upright(picture(), 1);
        assert_eq!((turned.width, turned.height), (2, 3));
    }
}
