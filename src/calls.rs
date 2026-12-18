// The call: Mr. Trote rings someone on WhatsApp with video, and what they see is not a camera.
// Modes:  vídeo   — a converted video from the library (picture + sound), from the moment they answer
//         espelho — their own picture and voice sent back to them, as their phone encoded it, with their turn
// Flow: phone → WhatsApp JID (is_on_whatsapp) → video call with our channels → ringing (60 s at most)
//       → answered (call signaling, not audio: the library sends silence while it rings) → our picture is encoded
//         live (outgoing.rs), our sound goes by the clock → their picture and sound go to the window live, and what
//         we send goes there too, as a preview → it ends (video over, hung up on either side) → recording built.
// Our picture goes lying down, like a phone's camera, with the turn that brings it up in every picture's frame bits
// (what their phone turns it by; the call announces it too). Each picture goes with the moment it was due (the
// library stamps every packet with the time since then, as WhatsApp's own apps do) and with the library's
// error-correction packets: WhatsApp's apps never ask for a lost packet again, they rebuild it from those (ZapFast, a
// client on this library, saw several times fewer freezes with them).
// The recording sets their picture back by the lag their voice comes with, so lips and voice meet.
// Live frames (Call::out): [1, PCM s16le 16 kHz] their sound · [2, flags, rotation, AU] their picture ·
//                          [3, flags, rotation, AU] our picture · [4, PCM s16le 16 kHz] our sound.
//                          The rest (answered, progress, ended) the window reads on Call.
// Every 5 s the log says what went each way: frames, keyframes, the loss the phone reports, the bit rate, their sound.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, broadcast};
use whatsapp_rust::Jid;
use whatsapp_rust::voip::{
    CallEvent, CallEvents, CallHandle, KeyframeUrgency, TimedVideoFrame, VideoFrame, VideoSource, VideoState,
};
use whatsapp_rust::wacore::types::call::{CallAction, IncomingCall};

use crate::outgoing::{self, MAX_BPS, MIN_BPS, START_BPS};
use crate::paths;
use crate::state::{SharedApp, Status};
use crate::videos;

pub const SAMPLE_RATE: u64 = 16_000;
/// The library takes and gives 60 ms frames.
pub const FRAME_SAMPLES: usize = 960;
const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the log tells what went each way.
const REPORT_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Video,
    Mirror,
}

pub struct StartRequest {
    pub phone: String,
    pub mode: Mode,
    pub video_id: Option<String>,
    /// The video starts over until someone hangs up.
    pub repeat: bool,
    /// Video mode: the picture goes without its sound (silence in its place). With a voiced sound the phone ties
    /// our picture to it and plays it slowed and skipping; with silence it plays smoothly (18/12/2026).
    pub mute: bool,
    pub record: bool,
}

/// Our picture on its way to the library: access units with their capture time.
#[derive(Clone)]
struct OurVideo {
    timed: async_channel::Receiver<TimedVideoFrame>,
    legacy: async_channel::Receiver<Vec<u8>>,
}

impl VideoSource for OurVideo {
    fn frames(&self) -> async_channel::Receiver<Vec<u8>> {
        self.legacy.clone()
    }
    fn timed_frames(&self) -> Option<async_channel::Receiver<TimedVideoFrame>> {
        Some(self.timed.clone())
    }
}

/// A live frame for the window (first byte = kind).
pub type Out = Arc<Vec<u8>>;

/// What went each way since the last report (the window shows none of it; the log does).
#[derive(Default)]
struct Counters {
    their_frames: AtomicU32,
    their_keys: AtomicU32,
    /// The longest wait between two of their pictures.
    their_gap_ms: AtomicU32,
    their_rotation: AtomicU8,
    our_frames: AtomicU32,
    our_keys: AtomicU32,
    our_bytes: AtomicU64,
    /// Our pictures the library's queue had no room for.
    our_refused: AtomicU32,
    /// Times the library said the phone needs a keyframe of ours.
    keyframe_asks: AtomicU32,
    /// Our pictures the library dropped before sending (the relay path was full).
    library_dropped: AtomicU32,
    /// The worst loss the phone reported about what we send (fraction of 256).
    loss: AtomicU8,
    /// The worst arrival jitter the phone reported about our picture, and the longest round trip (ms).
    jitter_ms: AtomicU32,
    rtt_ms: AtomicU32,
    /// What the phone sent back about our picture: keyframe requests (PLI/FIR), resend requests (NACK), and how
    /// many bit rate ceilings (REMB/TMMBR); the last ceiling, in kbit/s.
    fb_keyframe: AtomicU32,
    fb_nack: AtomicU32,
    fb_rate: AtomicU32,
    fb_other: AtomicU32,
    rate_kbps: AtomicU32,
    /// A rate request in a layout we do not read was logged once.
    rate_unread: AtomicBool,
    /// What the phone says it receives of our picture (the 24 bytes WhatsApp adds to its report on our video): the
    /// rate now, in kbit/s, and everything since the picture began, in KB. Latest of each.
    phone_kbps: AtomicU32,
    phone_received_kb: AtomicU32,
    /// Times that rate came under three quarters of what we sent, and capped ours.
    receive_caps: AtomicU32,
    /// The six words of those 24 bytes, latest: only the first and the last are known (bytes and rate); the log shows
    /// all six, to learn whether the others say how the phone shows our picture.
    phone_words: Mutex<Option<[u32; 6]>>,
    /// WhatsApp's own rate message ("PRST", payload-specific feedback 15): the number it carries (field 1.1) and its
    /// field 4. Not documented anywhere; logged to learn what it is (18/12/2026: 174009 and 1, while we sent 500 kbit/s).
    prst_value: AtomicU32,
    prst_flag: AtomicU32,
    /// RTCP packet types the phone sent, by type (200 SR, 201 RR, 202 SDES, 204 APP, 205/206 feedback, 207 XR).
    rtcp_types: Mutex<std::collections::BTreeMap<u8, u32>>,
    /// Their sound as the library hands it over (16 kHz samples: 80,000 in 5 s is real time), and the longest wait
    /// between two pieces.
    their_sound_samples: AtomicU32,
    their_sound_gap_ms: AtomicU32,
}

/// How far back what we sent is measured, to set beside what the phone says it receives.
const RECEIVE_SPAN: Duration = Duration::from_secs(3);

/// Our picture's bytes sent, sampled each time the phone reports (the last [`RECEIVE_SPAN`]), and the cap the phone's
/// receive rate set on ours: (bit/s, until when).
#[derive(Default)]
struct Receiving {
    sent: std::collections::VecDeque<(Instant, u64)>,
    cap: Option<(u32, Instant)>,
}

pub struct Call {
    pub call_id: String,
    pub phone: String,
    pub mode: Mode,
    pub video_name: Option<String>,
    pub total_seconds: f64,
    app: SharedApp,
    handle: CallHandle,
    pub out: broadcast::Sender<Out>,
    mic_tx: async_channel::Sender<Vec<i16>>,
    video_tx: async_channel::Sender<TimedVideoFrame>,
    _legacy_tx: async_channel::Sender<Vec<u8>>,
    pub active: AtomicBool,
    active_notify: Notify,
    /// Our next picture must be a keyframe (the phone lost its picture, or one of ours did not go out).
    want_key: AtomicBool,
    /// The bit rate our encoder aims at, moved by the phone's loss reports, and the most it climbs to (both set by
    /// our picture's size, outgoing::rates_for).
    video_bps: AtomicU32,
    max_bps: AtomicU32,
    rate_changed: Mutex<Instant>,
    /// The ceiling the phone asked for (REMB/TMMBR), 0 while it has not: what it says its link takes.
    phone_ceiling: AtomicU32,
    /// Our picture's bytes since the call began, and what the phone says it receives set beside them.
    our_bytes_total: AtomicU64,
    receiving: Mutex<Receiving>,
    pub ended: AtomicBool,
    /// Their video is showing (they can turn the camera off).
    pub peer_video: AtomicBool,
    /// Seconds of our video played (in a loop, the position in it).
    pub progress: AtomicU64,
    clock: Instant,
    answered: Mutex<Option<Instant>>,
    recorder: Mutex<Option<Recorder>>,
    /// The turn our pictures go with, in the frame bits' count (the window and the recording turn them up by it).
    own_rotation: AtomicU8,
    asked_peer_key: Mutex<Instant>,
    counters: Counters,
    /// Both pictures' H.264 as it went each way, in a capturing development run (capture.rs).
    streams: Option<Mutex<crate::capture::Streams>>,
}

impl Call {
    /// Seconds since they answered.
    pub fn talking_seconds(&self) -> Option<u64> {
        self.answered.lock().ok().and_then(|a| a.map(|at| at.elapsed().as_secs()))
    }

    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Video => "video",
            Mode::Mirror => "espelho",
        }
    }

    /// What our encoder aims at: the rate the loss reports allow, never above the ceiling the phone asked for, nor,
    /// while it lasts, above what the phone says it receives (85% of either: room for the packets' own weight, the
    /// error correction and the sound).
    pub fn video_bps(&self) -> u32 {
        let mut bps = self.video_bps.load(Ordering::Relaxed);
        match self.phone_ceiling.load(Ordering::Relaxed) {
            // Until the phone says what it takes, the rate its own camera starts at
            0 => bps = bps.min(MIN_BPS),
            ceiling => bps = bps.min(ceiling / 100 * 85),
        }
        if let Some((cap, _)) = self.receiving.lock().ok().and_then(|r| r.cap.filter(|(_, until)| Instant::now() < *until)) {
            bps = bps.min(cap / 100 * 85);
        }
        bps.max(MIN_BPS)
    }

    /// The phone's word on our picture: `received` bytes since it began, `bitrate` bit/s now. Below three quarters of
    /// what we sent over the last 3 s (once 500 KB arrived: it counts from nothing), ours goes under what it gets for
    /// 10 s, so the queue that built up drains (ZapFast's rule, on the same library). The pre-encoded file of the
    /// direct mode cannot follow it; the log still shows it.
    fn on_phone_receiving(&self, received: u32, bitrate: u32) {
        let c = &self.counters;
        c.phone_kbps.store(bitrate / 1000, Ordering::Relaxed);
        c.phone_received_kb.store(received / 1000, Ordering::Relaxed);
        let now = Instant::now();
        let total = self.our_bytes_total.load(Ordering::Relaxed);
        let Ok(mut receiving) = self.receiving.lock() else { return };
        receiving.sent.push_back((now, total));
        while receiving.sent.get(1).is_some_and(|(at, _)| now.duration_since(*at) >= RECEIVE_SPAN) {
            receiving.sent.pop_front();
        }
        let Some(&(since, before)) = receiving.sent.front() else { return };
        let span = now.duration_since(since);
        if span < Duration::from_secs(1) || received <= 500_000 || bitrate == 0 {
            return;
        }
        let sent_bps = total.saturating_sub(before) as f64 * 8.0 / span.as_secs_f64();
        if f64::from(bitrate) < sent_bps * 0.75 {
            receiving.cap = Some((bitrate, now + Duration::from_secs(10)));
            c.receive_caps.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Our picture's size, once its first one is decoded: the rate starts where that size needs it and climbs no
    /// further than it is worth (outgoing::rates_for).
    pub fn fit_rate_to_picture(&self, width: usize, height: usize) {
        let (start, max) = outgoing::rates_for(width, height);
        self.max_bps.store(max, Ordering::Relaxed);
        self.video_bps.store(start, Ordering::Relaxed);
        if let Ok(mut changed) = self.rate_changed.lock() {
            *changed = Instant::now();
        }
        log::info!("nossa imagem: {width} × {height}, começa a {} kbit/s e sobe até {}", start / 1000, max / 1000);
    }

    /// true once per request: the encoder makes its next picture a keyframe.
    pub fn take_keyframe_request(&self) -> bool {
        self.want_key.swap(false, Ordering::Relaxed)
    }

    /// The 90 kHz RTP time of an instant of this call.
    pub fn rtp_at(&self, at: Instant) -> u32 {
        (at.saturating_duration_since(self.clock).as_millis() as u64 * 90) as u32
    }

    /// One access unit of ours: to the library, to the recording and to the window's preview. `captured` is when the
    /// picture was due (a camera's capture): the library's clock shares no origin with ours, so it goes over by its
    /// age, and the phone reads from it how long the picture took to leave. The picture goes with our turn in its own
    /// frame bits, which is what the phone turns it by (the turn announced by the call did not move it: 18/12/2026).
    /// false = the library's queue had no room (the next picture must stand alone: the ones after this one would
    /// refer to it).
    pub fn send_own(&self, unit: &[u8], keyframe: bool, timestamp: u32, captured: Instant) -> bool {
        let captured_at = whatsapp_rust::wacore::time::Instant::now() - captured.elapsed();
        let rotation = self.own_rotation.load(Ordering::Relaxed);
        let frame = TimedVideoFrame::builder()
            .data(unit.to_vec())
            .timestamp(timestamp)
            .captured_at(captured_at)
            .frame_info(frame_info_bits(unit, keyframe, rotation))
            .build();
        if self.video_tx.try_send(frame).is_err() {
            self.want_key.store(true, Ordering::Relaxed);
            self.counters.our_refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.counters.our_frames.fetch_add(1, Ordering::Relaxed);
        self.counters.our_keys.fetch_add(u32::from(keyframe), Ordering::Relaxed);
        self.counters.our_bytes.fetch_add(unit.len() as u64, Ordering::Relaxed);
        self.our_bytes_total.fetch_add(unit.len() as u64, Ordering::Relaxed);
        if let Some(Ok(mut streams)) = self.streams.as_ref().map(Mutex::lock) {
            streams.ours(unit);
        }
        if let Ok(mut recorder) = self.recorder.lock() {
            if let Some(r) = recorder.as_mut() {
                r.write_video(OWN_PICTURE, unit, keyframe, rotation);
            }
        }
        let mut bytes = Vec::with_capacity(3 + unit.len());
        bytes.push(3u8);
        bytes.push(u8::from(keyframe));
        bytes.push(rotation);
        bytes.extend_from_slice(unit);
        let _ = self.out.send(Arc::new(bytes));
        true
    }

    /// Tells their phone the turn our pictures go with. WhatsApp's `<video device_orientation>` counts quarter turns
    /// the other way round from the frame bits (the library's device_orientation_as_frame_rotation: a phone "announced
    /// 1 and stamped its pictures 3"), so the frame bits' 1 is announced as 3. While it rings, the library keeps the
    /// value and announces it when they answer.
    async fn announce_turn(&self, rotation: u8) {
        let announced = rotation.wrapping_neg() & 3;
        if let Err(error) = self.handle.set_video_orientation(announced).await {
            log::warn!("não consegui avisar o giro da nossa imagem: {error}");
        }
    }

    /// One 60 ms frame of our sound (the library drops any other length): to the library, to the recording, and in
    /// video mode to the window, so the person at the computer hears the video the phone hears (in mirror mode it is
    /// their own voice, which the window already plays).
    fn send_sound(&self, frame: Vec<i16>) {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES);
        if let Ok(mut recorder) = self.recorder.lock() {
            if let Some(r) = recorder.as_mut() {
                r.write(Side::Mic, &frame);
            }
        }
        if self.mode == Mode::Video {
            let mut bytes = Vec::with_capacity(1 + frame.len() * 2);
            bytes.push(4u8);
            for sample in &frame {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            let _ = self.out.send(Arc::new(bytes));
        }
        let _ = self.mic_tx.try_send(frame);
    }

    /// Asks the other side for a keyframe, at most once a second (a picture of theirs was left out).
    pub fn ask_peer_keyframe(&self) {
        if let Ok(mut at) = self.asked_peer_key.lock() {
            if at.elapsed() < Duration::from_secs(1) {
                return;
            }
            *at = Instant::now();
        }
        self.handle.request_peer_keyframe(KeyframeUrgency::Coalesced);
    }

    /// Asks for a keyframe now: a decoder of theirs failed (the library still waits 200 ms between two).
    pub fn ask_peer_keyframe_now(&self) {
        self.handle.request_peer_keyframe(KeyframeUrgency::Immediate);
    }

    /// The phone's loss report about what we send: down at once when it loses, up slowly while it does not.
    fn on_loss(&self, fraction_lost: u8) {
        let loss = f64::from(fraction_lost) / 256.0;
        let Ok(mut changed) = self.rate_changed.lock() else { return };
        let now = self.video_bps();
        let next = if loss > 0.10 {
            (f64::from(now) * (1.0 - 0.5 * loss)) as u32
        } else if loss < 0.02 && changed.elapsed() >= Duration::from_secs(1) {
            (f64::from(now) * 1.08) as u32
        } else {
            return;
        };
        let next = next.clamp(MIN_BPS, self.max_bps.load(Ordering::Relaxed).max(MIN_BPS));
        if next != now {
            self.video_bps.store(next, Ordering::Relaxed);
            *changed = Instant::now();
        }
    }

    /// The library dropped pictures of ours before sending them: the path to the relay is full.
    fn on_backpressure(&self) {
        let next = ((f64::from(self.video_bps()) * 0.75) as u32).max(MIN_BPS);
        self.video_bps.store(next, Ordering::Relaxed);
        if let Ok(mut changed) = self.rate_changed.lock() {
            *changed = Instant::now();
        }
    }

    pub async fn hang_up(&self) {
        let _ = Box::pin(self.handle.terminate()).await;
    }
}

/// The frame-info bits a phone's camera puts on a picture beside the keyframe bit (the library sets that one): the
/// turn in the low two, and on every picture but a keyframe 0x20, plus 0x10 when nothing refers to it (its slice's
/// nal_ref_idc is 0). Read from the phone's own packets on 18/12/2026: 0x09 on its keyframes, 0x21 and 0x31 in turn.
fn frame_info_bits(unit: &[u8], keyframe: bool, rotation: u8) -> u8 {
    let rotation = rotation & 3;
    if keyframe {
        return rotation;
    }
    let unreferenced = unit
        .windows(4)
        .find(|w| w[..3] == [0, 0, 1] && matches!(w[3] & 0x1f, 1 | 5))
        .is_some_and(|w| w[3] & 0x60 == 0);
    let layer = if unreferenced { 0x10 } else { 0 };
    0x20 | layer | rotation
}

/// Call signaling seen by the number: the other side answering is the moment the video starts.
pub fn on_signal(app: &SharedApp, call: &IncomingCall) {
    if let CallAction::Accept { call_id, .. } = &call.action {
        if let Some(live) = app.current_call().filter(|c| &c.call_id == call_id) {
            mark_active(app, &live);
        }
    }
}

fn mark_active(app: &SharedApp, call: &Arc<Call>) {
    if call.active.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Ok(mut answered) = call.answered.lock() {
        *answered = Some(Instant::now());
    }
    call.active_notify.notify_waiters();
    app.repaint();
    log::info!("{} atendeu", call.phone);
}

/// Only digits; a Brazilian number typed without the country code gets 55.
pub fn normalize_phone(phone: &str) -> Option<String> {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let digits = if (10..=11).contains(&digits.len()) { format!("55{digits}") } else { digits };
    (11..=15).contains(&digits.len()).then_some(digits)
}

pub async fn start(app: &SharedApp, request: StartRequest) -> Result<Arc<Call>, String> {
    if app.current_call().is_some() {
        return Err("Já tem uma ligação em andamento.".into());
    }
    let client = {
        let session = app.session.lock().await;
        if session.status != Status::Connected {
            return Err("Conecte o WhatsApp primeiro.".into());
        }
        session.handle.as_ref().map(|h| h.client()).ok_or("Conecte o WhatsApp primeiro.")?
    };
    let phone = normalize_phone(&request.phone).ok_or("Número inválido. Use DDD + número, ex.: 31 98765-4321.")?;
    let mode = request.mode;

    // The video, read whole before ringing (a few MB): nothing can stall once they answer
    let mut media = None;
    let mut video_name = None;
    let mut total_seconds = 0.0;
    let mut own_turn = 0;
    if mode == Mode::Video {
        let id = request.video_id.as_deref().ok_or("Escolha um vídeo.")?;
        let video = videos::get(app, id).filter(|v| v.status == "pronto").ok_or("Esse vídeo não está pronto.")?;
        own_turn = video.orientation & 3;
        let dir = videos::folder(app, id);
        let loaded = tokio::task::spawn_blocking(move || -> Option<(Vec<(Vec<u8>, bool)>, Vec<i16>)> {
            let units = videos::split_units(&std::fs::read(dir.join("video.h264")).ok()?);
            let pcm = std::fs::read(dir.join("audio.pcm")).unwrap_or_default();
            let samples = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            Some((units, samples))
        })
        .await
        .ok()
        .flatten()
        .filter(|(units, _)| !units.is_empty())
        .ok_or("Não consegui ler o vídeo convertido.")?;
        total_seconds = video.seconds;
        video_name = Some(video.name);
        media = Some(loaded);
    }

    // Does the number have WhatsApp, and how does WhatsApp name it (the Brazilian ninth digit may differ)?
    let found = Box::pin(client.contacts().is_on_whatsapp(&[Jid::pn(&phone)]))
        .await
        .map_err(|e| format!("Não consegui consultar o número: {e}"))?;
    let registered = found.into_iter().find(|r| r.is_registered).ok_or("Esse número não tem WhatsApp.")?;
    let peer = if registered.jid.is_lid() { registered.pn_jid.unwrap_or(registered.jid) } else { registered.jid };
    let peer = peer.to_non_ad();

    let (mic_tx, mic_rx) = async_channel::bounded::<Vec<i16>>(64);
    let (speaker_tx, speaker_rx) = async_channel::bounded::<Vec<i16>>(64);
    let (video_tx, timed) = async_channel::bounded::<TimedVideoFrame>(8);
    let (legacy_tx, legacy) = async_channel::bounded::<Vec<u8>>(1);
    let (peer_tx, peer_rx) = async_channel::bounded::<VideoFrame>(16);
    let source = OurVideo { timed, legacy };
    let handle = Box::pin(client.voip().call(&peer).audio(mic_rx, speaker_tx).video(source, peer_tx).start())
        .await
        .map_err(|e| format!("A ligação não saiu: {e}"))?;
    let events = handle.take_events();
    // The library's error-correction packets stay on (its default for 1:1 calls since 22/10/2026). Turning them off
    // on 18/12 changed nothing on the phone, and WhatsApp's apps rebuild a lost packet from them instead of asking
    // for it again.

    let (out, _) = broadcast::channel(1024);
    let call = Arc::new(Call {
        call_id: handle.call_id().to_string(),
        phone: format!("+{phone}"),
        mode,
        video_name,
        total_seconds,
        app: app.clone(),
        handle,
        out,
        mic_tx,
        video_tx,
        _legacy_tx: legacy_tx,
        active: AtomicBool::new(false),
        active_notify: Notify::new(),
        want_key: AtomicBool::new(false),
        video_bps: AtomicU32::new(START_BPS),
        max_bps: AtomicU32::new(MAX_BPS),
        rate_changed: Mutex::new(Instant::now()),
        phone_ceiling: AtomicU32::new(0),
        our_bytes_total: AtomicU64::new(0),
        receiving: Mutex::new(Receiving::default()),
        ended: AtomicBool::new(false),
        peer_video: AtomicBool::new(true),
        progress: AtomicU64::new(0),
        clock: Instant::now(),
        answered: Mutex::new(None),
        recorder: Mutex::new(None),
        own_rotation: AtomicU8::new(own_turn),
        asked_peer_key: Mutex::new(Instant::now() - Duration::from_secs(5)),
        counters: Counters::default(),
        streams: crate::capture::enabled().then(|| crate::capture::Streams::open(&app.captures_dir())).flatten().map(Mutex::new),
    });
    if own_turn != 0 {
        call.announce_turn(own_turn).await;
    }
    if request.record {
        match Recorder::start(&app.recordings_dir(), &call.call_id, mode == Mode::Mirror) {
            Ok(recorder) => *call.recorder.lock().map_err(|_| "gravação")? = Some(recorder),
            Err(error) => log::warn!("gravação não começou: {error}"),
        }
    }
    if let Ok(mut current) = app.call.lock() {
        *current = Some(call.clone());
    }
    log::info!("ligando para {} ({})", call.phone, call.mode_name());
    if let Ok(mut last) = app.last_call.lock() {
        *last = None;
    }
    app.repaint();

    pump_peer_sound(&call, speaker_rx.clone());
    pump_peer_picture(&call, peer_rx.clone());
    if let Some(events) = events {
        watch_events(&call, events);
    }
    report(&call);
    match media {
        Some((units, pcm)) => {
            let player = call.clone();
            tokio::spawn(async move { play(player, units, pcm, request.repeat, request.mute).await });
        }
        None => {
            // Mirror: nothing to do until they answer and their picture arrives; ring timeout still applies
            let waiter = call.clone();
            tokio::spawn(async move {
                if !wait_answer(&waiter).await {
                    waiter.hang_up().await;
                }
            });
        }
    }

    let (end_app, end_call) = (app.clone(), call.clone());
    tokio::spawn(async move {
        end_call.handle.wait_ended().await;
        speaker_rx.close();
        peer_rx.close();
        finish(&end_app, &end_call).await;
    });
    Ok(call)
}

/// Waits for the answer: false = nobody answered in time (or the call ended while ringing).
async fn wait_answer(call: &Arc<Call>) -> bool {
    let notified = call.active_notify.notified();
    if call.active.load(Ordering::Relaxed) {
        return true;
    }
    tokio::select! {
        _ = notified => true,
        _ = tokio::time::sleep(RING_TIMEOUT) => call.active.load(Ordering::Relaxed),
    }
}

/// Their sound: to the page, to the recording, and in mirror mode back to them. The library hands it over in 20 ms
/// pieces (its playout tick) and takes ours only in 60 ms frames, so the mirror joins three pieces into one.
fn pump_peer_sound(call: &Arc<Call>, speaker_rx: async_channel::Receiver<Vec<i16>>) {
    let call = call.clone();
    tokio::spawn(async move {
        let mut last: Option<Instant> = None;
        let mut echo: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES * 2);
        while let Ok(frame) = speaker_rx.recv().await {
            let now = Instant::now();
            if let Some(at) = last {
                call.counters.their_sound_gap_ms.fetch_max(now.duration_since(at).as_millis() as u32, Ordering::Relaxed);
            }
            last = Some(now);
            call.counters.their_sound_samples.fetch_add(frame.len() as u32, Ordering::Relaxed);
            let active = call.active.load(Ordering::Relaxed);
            if active {
                if let Ok(mut recorder) = call.recorder.lock() {
                    if let Some(r) = recorder.as_mut() {
                        r.write(Side::Peer, &frame);
                    }
                }
            }
            let mut bytes = Vec::with_capacity(1 + frame.len() * 2);
            bytes.push(1u8);
            for sample in &frame {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            let _ = call.out.send(Arc::new(bytes));
            if active && call.mode == Mode::Mirror {
                echo.extend_from_slice(&frame);
                while echo.len() >= FRAME_SAMPLES {
                    call.send_sound(echo.drain(..FRAME_SAMPLES).collect());
                }
            }
        }
    });
}

/// Their picture: to the page, to the recording, and in mirror mode straight back to them.
fn pump_peer_picture(call: &Arc<Call>, peer_rx: async_channel::Receiver<VideoFrame>) {
    let call = call.clone();
    tokio::spawn(async move {
        // Nothing of their picture can be shown or recorded before a keyframe: ask for one until it comes
        let mut seen_key = false;
        // The mirror missed a picture (or has not started): it waits for their next keyframe
        let mut mirror_waits = true;
        let mut last: Option<Instant> = None;
        let mut total: u64 = 0;
        while let Ok(frame) = peer_rx.recv().await {
            let now = Instant::now();
            if let Some(at) = last {
                call.counters.their_gap_ms.fetch_max(now.duration_since(at).as_millis() as u32, Ordering::Relaxed);
            }
            last = Some(now);
            total += 1;
            let rotation = frame.orientation & 3;
            call.counters.their_frames.fetch_add(1, Ordering::Relaxed);
            call.counters.their_keys.fetch_add(u32::from(frame.keyframe), Ordering::Relaxed);
            call.counters.their_rotation.store(rotation, Ordering::Relaxed);
            if frame.keyframe {
                seen_key = true;
            } else if !seen_key {
                call.ask_peer_keyframe();
            }
            if let Ok(mut recorder) = call.recorder.lock() {
                if let Some(r) = recorder.as_mut() {
                    r.write_video(0, &frame.data, frame.keyframe, rotation);
                }
            }
            if let Some(Ok(mut streams)) = call.streams.as_ref().map(Mutex::lock) {
                streams.theirs(&frame.data);
            }
            let mut bytes = Vec::with_capacity(3 + frame.data.len());
            bytes.push(2u8);
            bytes.push(u8::from(frame.keyframe));
            bytes.push(rotation);
            bytes.extend_from_slice(&frame.data);
            let _ = call.out.send(Arc::new(bytes));

            if call.mode != Mode::Mirror || !call.active.load(Ordering::Relaxed) {
                continue;
            }
            // The mirror: their pictures go back as their phone encoded them (the stream their phone decodes best,
            // nothing decoded or encoded here), with the same turn, so their phone shows them as it shows its camera
            if mirror_waits {
                if !frame.keyframe {
                    call.ask_peer_keyframe();
                    continue;
                }
                mirror_waits = false;
            }
            if call.own_rotation.swap(rotation, Ordering::Relaxed) != rotation {
                let turner = call.clone();
                tokio::spawn(async move { turner.announce_turn(rotation).await });
            }
            if !call.send_own(&frame.data, frame.keyframe, call.rtp_at(now), now) {
                // The library had no room for one: the pictures after it would refer to it
                mirror_waits = true;
                call.ask_peer_keyframe_now();
            }
        }
        log::info!("imagem de {}: {total} quadros recebidos na ligação", call.phone);
    });
}

/// The call's own events: the phone asking for a keyframe of ours, its loss reports, their camera on or off.
fn watch_events(call: &Arc<Call>, mut events: CallEvents) {
    let call = call.clone();
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            match event {
                // Not a reason to stop sending: the next picture becomes a keyframe, the ones in between still help.
                // The mirror has no encoder of its own: it asks their phone for the keyframe it then sends back.
                CallEvent::VideoKeyframeNeeded => {
                    if call.mode == Mode::Mirror {
                        call.ask_peer_keyframe_now();
                    } else {
                        call.want_key.store(true, Ordering::Relaxed);
                    }
                    call.counters.keyframe_asks.fetch_add(1, Ordering::Relaxed);
                }
                CallEvent::RtcpReceived { packet_types, reports_audio, reports_video, report_blocks, feedback, .. } => {
                    let c = &call.counters;
                    if let Ok(mut types) = c.rtcp_types.lock() {
                        for kind in &packet_types {
                            *types.entry(*kind).or_default() += 1;
                        }
                    }
                    if reports_video {
                        if let Some(worst) = report_blocks.iter().map(|block| block.fraction_lost).max() {
                            c.loss.fetch_max(worst, Ordering::Relaxed);
                            call.on_loss(worst);
                        }
                        for block in &report_blocks {
                            // Jitter in the picture's 90 kHz clock; the round trip from our last report's NTP time
                            c.jitter_ms.fetch_max(block.jitter / 90, Ordering::Relaxed);
                            if let Some(rtt) = round_trip_ms(block.last_sender_report, block.delay_since_last_sender_report) {
                                c.rtt_ms.fetch_max(rtt, Ordering::Relaxed);
                            }
                        }
                        // A report on our video alone carries what the phone received of it
                        if !reports_audio {
                            if let Some(block) = report_blocks.first() {
                                if let Some((received, bitrate)) = phone_receiving(&block.profile_extension) {
                                    call.on_phone_receiving(received, bitrate);
                                }
                                if let (Ok(mut words), Some(read)) = (c.phone_words.lock(), report_words(&block.profile_extension)) {
                                    *words = Some(read);
                                }
                            }
                        }
                    }
                    for item in &feedback {
                        match (item.packet_type, item.fmt) {
                            (206, 1) | (206, 4) => c.fb_keyframe.fetch_add(1, Ordering::Relaxed),
                            (205, 1) => c.fb_nack.fetch_add(1, Ordering::Relaxed),
                            (206, 15) | (205, 3) => {
                                if let Some(bps) = phone_ceiling_bps(item.packet_type, &item.fci) {
                                    call.phone_ceiling.store(bps, Ordering::Relaxed);
                                    c.rate_kbps.store(bps / 1000, Ordering::Relaxed);
                                } else if let Some((value, flag)) = prst(&item.fci) {
                                    // The phone's estimate of what it can take from us, in bit/s: it starts near
                                    // 150 kbit/s and climbs as our picture arrives well. Sent past it, the phone
                                    // queued our pictures and played them in slow motion (18/12/2026).
                                    c.prst_value.store(value, Ordering::Relaxed);
                                    c.prst_flag.store(flag, Ordering::Relaxed);
                                    if value > 0 {
                                        call.phone_ceiling.store(value, Ordering::Relaxed);
                                        c.rate_kbps.store(value / 1000, Ordering::Relaxed);
                                    }
                                } else if !c.rate_unread.swap(true, Ordering::Relaxed) {
                                    // A layout we do not read yet: its bytes once, to learn what the phone asks for
                                    let bytes: String = item.fci.iter().take(32).map(|b| format!("{b:02x}")).collect();
                                    log::info!("pedido de taxa do celular num formato desconhecido (tipo {}, fmt {}): {bytes}", item.packet_type, item.fmt);
                                }
                                c.fb_rate.fetch_add(1, Ordering::Relaxed)
                            }
                            _ => c.fb_other.fetch_add(1, Ordering::Relaxed),
                        };
                    }
                }
                CallEvent::OutboundMediaDropped { video_access_units, .. } => {
                    call.counters.library_dropped.fetch_add(video_access_units, Ordering::Relaxed);
                    call.on_backpressure();
                }
                CallEvent::PeerVideoStateChanged { state, orientation, .. } => {
                    log::info!("câmera de {}: {state:?}, orientação anunciada {orientation:?}", call.phone);
                    match state {
                        VideoState::Enabled | VideoState::UpgradeAccept => {
                            call.peer_video.store(true, Ordering::Relaxed);
                            call.app.repaint();
                        }
                        VideoState::Stopped | VideoState::Disabled | VideoState::Paused => {
                            call.peer_video.store(false, Ordering::Relaxed);
                            call.app.repaint();
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    });
}

/// The round trip from a phone's report (RFC 3550 §6.4.1): now in NTP's middle 32 bits, minus the time of our report
/// it saw, minus how long it held it, in 1/65536 s. None before it saw one of ours, or when the result makes no sense
/// (the library's report clock would not be the wall clock).
fn round_trip_ms(last_report: u32, held: u32) -> Option<u32> {
    if last_report == 0 {
        return None;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    let seconds = now.as_secs() + 2_208_988_800;
    let fraction = (u64::from(now.subsec_nanos()) << 32) / 1_000_000_000;
    let middle = (((seconds & 0xFFFF) << 16) | (fraction >> 16)) as u32;
    let units = middle.wrapping_sub(last_report).wrapping_sub(held);
    let ms = u64::from(units) * 1000 / 65_536;
    (ms < 10_000).then_some(ms as u32)
}

/// The bit rate a phone asks for: REMB (payload-specific feedback 15: "REMB", a 6-bit exponent and an 18-bit mantissa)
/// or TMMBR (transport feedback 3: after the SSRC, a 6-bit exponent and a 17-bit mantissa).
fn phone_ceiling_bps(packet_type: u8, fci: &[u8]) -> Option<u32> {
    let (exponent, mantissa) = match packet_type {
        206 if fci.len() >= 8 && &fci[..4] == b"REMB" => {
            (fci[5] >> 2, (u64::from(fci[5] & 3) << 16) | (u64::from(fci[6]) << 8) | u64::from(fci[7]))
        }
        205 if fci.len() >= 8 => (fci[4] >> 2, (u64::from(fci[4] & 3) << 15) | (u64::from(fci[5]) << 7) | (u64::from(fci[6]) >> 1)),
        _ => return None,
    };
    let bps = mantissa.checked_shl(u32::from(exponent))?;
    (bps > 0).then(|| bps.min(u64::from(u32::MAX)) as u32)
}

/// What a phone says it received of our video, from the 24 bytes WhatsApp appends to its report block on it
/// (big-endian words): all the bytes since the video began (word 0) and the rate it receives at now, bit/s (word 5).
/// Read as ZapFast reads it (video_rate.rs, peer_receiving).
fn phone_receiving(extension: &[u8]) -> Option<(u32, u32)> {
    let words = report_words(extension)?;
    Some((words[0], words[5]))
}

/// The 24 bytes as six big-endian words.
fn report_words(extension: &[u8]) -> Option<[u32; 6]> {
    let mut words = [0u32; 6];
    for (at, word) in words.iter_mut().enumerate() {
        *word = u32::from_be_bytes(extension.get(at * 4..at * 4 + 4)?.try_into().ok()?);
    }
    Some(words)
}

/// WhatsApp's "PRST" message (payload-specific feedback 15): "PRST", a 16-bit length, then a protobuf. Seen on
/// 18/12/2026 as `PRST 0008 | 0a 04 08 b9cf0a 20 01` = { 1: { 1: 174009 }, 4: 1 }. The two numbers, field 1.1 and
/// field 4; what they mean is not known yet.
fn prst(fci: &[u8]) -> Option<(u32, u32)> {
    if fci.get(..4)? != b"PRST" {
        return None;
    }
    let length = usize::from(u16::from_be_bytes(fci.get(4..6)?.try_into().ok()?));
    let message = fci.get(6..6 + length)?;
    let (mut value, mut flag) = (None, 0u32);
    let mut fields = Protobuf(message);
    while let Some((number, field)) = fields.next_field() {
        match (number, field) {
            (1, Field::Bytes(inner)) => {
                let mut inner = Protobuf(inner);
                while let Some((number, field)) = inner.next_field() {
                    if let (1, Field::Varint(v)) = (number, field) {
                        value = u32::try_from(v).ok();
                    }
                }
            }
            (4, Field::Varint(v)) => flag = u32::try_from(v).unwrap_or(u32::MAX),
            _ => {}
        }
    }
    Some((value?, flag))
}

/// Just enough protobuf to read [`prst`]: varints and length-delimited fields.
struct Protobuf<'a>(&'a [u8]);

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

impl<'a> Protobuf<'a> {
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first()?;
            self.0 = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    /// The next field, or None at the end or on anything else (fixed-width fields are not expected here).
    fn next_field(&mut self) -> Option<(u64, Field<'a>)> {
        let key = self.varint()?;
        match key & 7 {
            0 => Some((key >> 3, Field::Varint(self.varint()?))),
            2 => {
                let length = usize::try_from(self.varint()?).ok()?;
                let bytes = self.0.get(..length)?;
                self.0 = &self.0[length..];
                Some((key >> 3, Field::Bytes(bytes)))
            }
            _ => None,
        }
    }
}

/// Every 5 s, one line in the log with what went each way and what the library saw on the wire.
fn report(call: &Arc<Call>) {
    let call = call.clone();
    tokio::spawn(async move {
        let mut before = call.handle.media_stats();
        let mut tick = tokio::time::interval(REPORT_EVERY);
        tick.tick().await;
        loop {
            tick.tick().await;
            if call.ended.load(Ordering::Relaxed) {
                break;
            }
            if !call.active.load(Ordering::Relaxed) {
                continue;
            }
            let stats = call.handle.media_stats();
            let c = &call.counters;
            let take = |counter: &AtomicU32| counter.swap(0, Ordering::Relaxed);
            let sent_kbps = c.our_bytes.swap(0, Ordering::Relaxed) * 8 / REPORT_EVERY.as_secs() / 1000;
            log::info!(
                "5 s · recebido: {} quadros ({} chave, giro {}, maior pausa {} ms) · enviado: {} quadros ({} chave, {sent_kbps} kbit/s, alvo {} kbit/s, {} sem vaga) · celular: perda {}%, {} pedidos de quadro-chave · biblioteca: {} pacotes perdidos, {} buracos, {} recuperados, {} reenvios pedidos pelo celular, {} quadros deles sem vaga no programa, {} quadros-chave pedidos por nós, {} nossos descartados antes de sair",
                take(&c.their_frames),
                take(&c.their_keys),
                c.their_rotation.load(Ordering::Relaxed),
                take(&c.their_gap_ms),
                take(&c.our_frames),
                take(&c.our_keys),
                call.video_bps() / 1000,
                take(&c.our_refused),
                u32::from(c.loss.swap(0, Ordering::Relaxed)) * 100 / 256,
                take(&c.keyframe_asks),
                stats.video_rtp_lost.saturating_sub(before.video_rtp_lost),
                stats.video_gaps_skipped.saturating_sub(before.video_gaps_skipped),
                stats.video_fec_recovered.saturating_sub(before.video_fec_recovered),
                stats.video_nack_requested.saturating_sub(before.video_nack_requested),
                stats.video_sink_dropped.saturating_sub(before.video_sink_dropped),
                stats.peer_keyframe_requests.saturating_sub(before.peer_keyframe_requests),
                take(&c.library_dropped),
            );
            // What the phone says about our picture, and their sound against the clock (5.00 s of it in 5 s is real
            // time); the recording's sound tracks should stay near 0 ms from the call's clock
            let drift = call.recorder.lock().ok().and_then(|r| r.as_ref().map(Recorder::drift_ms));
            let shown = |ms: Option<i64>| ms.map(|ms| format!("{ms:+} ms")).unwrap_or_else(|| "—".into());
            let (ours, theirs) = drift.unwrap_or((None, None));
            let types = c.rtcp_types.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default();
            let types: Vec<String> = types.iter().map(|(kind, n)| format!("{kind}×{n}")).collect();
            let words = c.phone_words.lock().ok().and_then(|w| *w);
            let words = words.map(|w| w.iter().map(u32::to_string).collect::<Vec<_>>().join(" ")).unwrap_or_else(|| "—".into());
            log::info!(
                "5 s · celular sobre a nossa imagem: recebe {} kbit/s ({} KB desde o começo; {} vezes abaixo de 3/4 do enviado; palavras {words}), variação {} ms, ida e volta {} ms, pede {} kbit/s ({} pedidos de taxa, PRST {} / {}, {} de quadro-chave, {} de reenvio, {} outros), relatórios {} · som deles: {:.2} s, maior pausa {} ms · gravação: nosso som {}, o deles {} do relógio",
                c.phone_kbps.load(Ordering::Relaxed),
                c.phone_received_kb.load(Ordering::Relaxed),
                take(&c.receive_caps),
                take(&c.jitter_ms),
                take(&c.rtt_ms),
                c.rate_kbps.load(Ordering::Relaxed),
                take(&c.fb_rate),
                c.prst_value.load(Ordering::Relaxed),
                c.prst_flag.load(Ordering::Relaxed),
                take(&c.fb_keyframe),
                take(&c.fb_nack),
                take(&c.fb_other),
                types.join(" "),
                f64::from(take(&c.their_sound_samples)) / SAMPLE_RATE as f64,
                take(&c.their_sound_gap_ms),
                shown(ours),
                shown(theirs),
            );
            before = stats;
        }
    });
}

/// Video mode: once they answer, the file's picture (encoded live, outgoing.rs) and sound go out by the clock.
async fn play(call: Arc<Call>, units: Vec<(Vec<u8>, bool)>, pcm: Vec<i16>, repeat: bool, mute: bool) {
    if !wait_answer(&call).await {
        call.hang_up().await;
        return;
    }
    let started = Instant::now();
    let picture_seconds = units.len() as f64 / outgoing::FPS;
    let sound_seconds = pcm.len() as f64 / SAMPLE_RATE as f64;
    let length = picture_seconds.max(sound_seconds).max(0.5);
    outgoing::play_file(call.clone(), units, started, length, repeat);
    let mut sent_sound: u64 = 0;
    let mut told = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !call.ended.load(Ordering::Relaxed) {
        tick.tick().await;
        let elapsed = started.elapsed().as_secs_f64();
        if !repeat && elapsed >= length + 0.5 {
            log::info!("vídeo terminou, desligando");
            call.hang_up().await;
            break;
        }
        // Sound: every 60 ms frame that is due (silence past the end of the file's sound)
        let due_sound = (elapsed * SAMPLE_RATE as f64 / FRAME_SAMPLES as f64) as u64;
        while sent_sound < due_sound {
            let at = (sent_sound as f64 * FRAME_SAMPLES as f64 / SAMPLE_RATE as f64) % if repeat { length } else { f64::MAX };
            let start = (at * SAMPLE_RATE as f64) as usize;
            let frame: Vec<i16> = if mute {
                vec![0; FRAME_SAMPLES]
            } else {
                (0..FRAME_SAMPLES).map(|i| pcm.get(start + i).copied().unwrap_or(0)).collect()
            };
            call.send_sound(frame);
            sent_sound += 1;
        }
        let shown = (elapsed % length) as u64;
        if elapsed as u64 != told {
            told = elapsed as u64;
            call.progress.store(if repeat { shown } else { told }, Ordering::Relaxed);
            call.app.repaint();
        }
    }
}

/// The call is over: out of the program's state, the page is told, the recording is built.
async fn finish(app: &SharedApp, call: &Arc<Call>) {
    call.ended.store(true, Ordering::Relaxed);
    call.active_notify.notify_waiters();
    if let Ok(mut current) = app.call.lock() {
        if current.as_ref().is_some_and(|c| c.call_id == call.call_id) {
            *current = None;
        }
    }
    let seconds = call.answered.lock().ok().and_then(|a| a.map(|at| at.elapsed().as_secs()));
    let answered = seconds.is_some();
    log::info!("ligação para {} terminou ({})", call.phone, seconds.map(|s| format!("{s} s")).unwrap_or("não atendeu".into()));
    let building = answered && call.recorder.lock().map(|r| r.is_some()).unwrap_or(false);
    let phone = call.phone.clone();
    app.update_last_call(|last| {
        last.phone = phone;
        last.answered = answered;
        last.seconds = seconds;
        last.building = building;
    });

    let recorder = call.recorder.lock().ok().and_then(|mut r| r.take());
    let Some(recorder) = recorder else { return };
    if !answered {
        recorder.discard();
        return;
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %Hh%M").to_string();
    let label = match (&call.mode, &call.video_name) {
        (Mode::Mirror, _) => "espelho".to_string(),
        (Mode::Video, Some(name)) => safe_file_name(name),
        _ => "video".to_string(),
    };
    let target = app.recordings_dir().join(format!("{stamp} {} {label}", call.phone));
    let ffmpeg = paths::tool(&app.base, "ffmpeg");
    match recorder.finish(&ffmpeg, target, call.phone.clone()).await {
        Ok(path) => {
            log::info!("gravação pronta: {}", path.display());
            app.update_last_call(|last| {
                last.building = false;
                last.recording = Some(path);
            });
        }
        Err(error) => {
            log::warn!("gravação não montada: {error}");
            app.update_last_call(|last| {
                last.building = false;
                last.recording_error = Some(error);
            });
        }
    }
}

fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { ' ' })
        .take(40)
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() { "video".into() } else { cleaned }
}

// ---------- Recording: both sounds and both pictures written while it goes on, one file at the end ----------

#[derive(Clone, Copy)]
pub enum Side {
    /// What we send (the video's sound, or their echoed voice).
    Mic,
    /// The other side.
    Peer,
}

/// How far a sound track may be from the call's clock before it is put back in step. A frame that arrives late or
/// early by less than this (a busy computer) goes right after the previous one: writing silence before every late
/// frame pushed the rest of the sound later each time, a delay that only grew. 150 ms: the calls' logs show the
/// tracks within 42 ms of the clock, and a stall past this would leave the sound that far from its picture for good.
const DRIFT_SAMPLES: u64 = SAMPLE_RATE * 3 / 20;
/// Whose picture a video track is: ours, or theirs (0).
const OWN_PICTURE: u8 = 255;
/// How much later than their picture their voice reaches us: the library holds their sound in its playout buffer
/// (primed at 120 ms, then between 60 and 120 ms) and their phone sends it in 60 ms packets (a sample waits 30 ms on
/// average to leave), while their picture comes straight through. Worked out from the library's constants, not
/// measured yet: the one recording measured had its pictures 4 s early (the ffmpeg flag above), which hid this.
/// Their picture waits this long in the recording, so lips and voice meet.
const THEIR_SOUND_LAG: Duration = Duration::from_millis(120);

struct Track {
    path: PathBuf,
    file: BufWriter<File>,
    samples: u64,
}

impl Track {
    fn create(path: PathBuf) -> std::io::Result<Self> {
        Ok(Self { file: BufWriter::new(File::create(&path)?), path, samples: 0 })
    }

    /// Writes the frame after the previous one, unless the track is far from the clock: a real silence (the sound
    /// stopped coming, or the call had not been answered yet) becomes silence, and a track that ran ahead leaves the
    /// frame out until the clock catches up. `clock_samples` is when the frame arrived, so it began one frame earlier.
    /// The track's first frame goes exactly where it began: a ring shorter than the tolerance put the whole sound
    /// that much ahead of its picture (0.4 s in the recorder's test, 18/12/2026).
    fn write(&mut self, frame: &[i16], clock_samples: u64) {
        let start = clock_samples.saturating_sub(frame.len() as u64);
        let tolerance = if self.samples == 0 { 0 } else { DRIFT_SAMPLES };
        if self.samples > start + tolerance {
            return;
        }
        if start > self.samples + tolerance {
            let gap = start - self.samples;
            let silence = vec![0u8; 3_200];
            let mut left = gap * 2;
            while left > 0 {
                let n = left.min(silence.len() as u64) as usize;
                if self.file.write_all(&silence[..n]).is_err() {
                    return;
                }
                left -= n as u64;
            }
            self.samples += gap;
        }
        for sample in frame {
            if self.file.write_all(&sample.to_le_bytes()).is_err() {
                return;
            }
        }
        self.samples += frame.len() as u64;
    }
}

/// The rotation of a picture from a moment on (seconds since its track began).
type Turns = Vec<(f64, u8)>;

/// One picture written while the call goes on: an ffmpeg that only wraps the access units into Matroska, each one
/// stamped with the moment ffmpeg read it.
struct VideoTrack {
    path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    /// Where the picture begins in the recording (from its start, with the picture's lag): set by its first keyframe.
    offset: Option<Duration>,
    /// When that first keyframe went in: the rotation changes count from it.
    began: Option<Instant>,
    /// Every rotation the picture came with: a phone turned mid-call keeps each part upright in the recording.
    turns: Turns,
}

impl VideoTrack {
    /// No `-fflags nobuffer`: with it ffmpeg threw away every picture it read while working out the stream (about 4 s
    /// of OpenH264's, which carries no frame rate; 2 s of x264's), and the picture then began that much early in the
    /// recording, ahead of its sound (measured 18/12/2026: 90 of 150 pictures kept, the first one at 3.96 s).
    /// Made when the recording starts, before any picture: the first picture is read the moment it is written. An
    /// ffmpeg opened by the first picture read it only once it was running (tens of ms here, more from a pendrive on
    /// Windows), and the whole picture then sat that much early, ahead of its sound.
    fn create(ffmpeg: &PathBuf, path: PathBuf) -> std::io::Result<Self> {
        let mut child = paths::std_command(ffmpeg)
            .args(["-y", "-loglevel", "error", "-use_wallclock_as_timestamps", "1", "-f", "h264", "-i", "pipe:0", "-c", "copy", "-f", "matroska"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { path, child, stdin, offset: None, began: None, turns: Vec::new() })
    }

    /// The first picture must be a keyframe: it sets where the picture begins (`offset`). false = not written.
    fn write_first(&mut self, unit: &[u8], keyframe: bool, offset: Duration) -> bool {
        if self.offset.is_none() {
            if !keyframe {
                return false;
            }
            self.offset = Some(offset);
            self.began = Some(Instant::now());
        }
        self.write(unit);
        true
    }

    fn write(&mut self, unit: &[u8]) {
        let Some(stdin) = self.stdin.as_mut() else { return };
        if stdin.write_all(unit).is_err() {
            self.stdin = None;
        }
    }

    fn close(mut self) -> Option<(PathBuf, Duration, Turns)> {
        drop(self.stdin.take());
        let _ = self.child.wait();
        let size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let Some(offset) = self.offset.filter(|_| size >= 1024) else {
            let _ = std::fs::remove_file(&self.path);
            return None;
        };
        Some((self.path, offset, self.turns))
    }
}

pub struct Recorder {
    start: Instant,
    folder: PathBuf,
    ffmpeg: PathBuf,
    mic: Track,
    peer: Track,
    pictures: HashMap<u8, VideoTrack>,
    /// Mirror mode: what we send is their own picture and voice, so it carries the same lag as theirs.
    mirror: bool,
}

impl Recorder {
    /// Both pictures' ffmpegs start here, waiting (see [`VideoTrack::create`]); one that does not start is tried again
    /// by its first picture, and logged there.
    fn start(dir: &std::path::Path, call_id: &str, mirror: bool) -> std::io::Result<Self> {
        let safe: String = call_id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let folder = dir.join(format!(".em-andamento-{safe}"));
        std::fs::create_dir_all(&folder)?;
        let base = crate::paths::base_dir();
        let ffmpeg = paths::tool(&base, "ffmpeg");
        let pictures = [0, OWN_PICTURE]
            .into_iter()
            .filter_map(|who| VideoTrack::create(&ffmpeg, folder.join(format!("{who}.mkv"))).ok().map(|track| (who, track)))
            .collect();
        Ok(Self {
            start: Instant::now(),
            mic: Track::create(folder.join("mic.raw"))?,
            peer: Track::create(folder.join("peer.raw"))?,
            pictures,
            ffmpeg,
            folder,
            mirror,
        })
    }

    /// How long a picture waits in the recording to meet its sound: theirs (and in the mirror, ours, which is theirs)
    /// by the lag their voice comes with; the video's picture not at all (its sound goes out by the same clock).
    fn picture_lag(&self, who: u8) -> Duration {
        if who != OWN_PICTURE || self.mirror { THEIR_SOUND_LAG } else { Duration::ZERO }
    }

    /// How far each sound track is from the call's clock, in ms (+ = ahead): ours and theirs, None before it began.
    fn drift_ms(&self) -> (Option<i64>, Option<i64>) {
        let clock = self.start.elapsed().as_millis() as i64;
        let of = |track: &Track| (track.samples > 0).then(|| track.samples as i64 * 1000 / SAMPLE_RATE as i64 - clock);
        (of(&self.mic), of(&self.peer))
    }

    fn write(&mut self, side: Side, frame: &[i16]) {
        let clock = self.start.elapsed().as_millis() as u64 * SAMPLE_RATE / 1000;
        match side {
            Side::Mic => self.mic.write(frame, clock),
            Side::Peer => self.peer.write(frame, clock),
        }
    }

    fn write_video(&mut self, who: u8, unit: &[u8], keyframe: bool, rotation: u8) {
        if !self.pictures.contains_key(&who) {
            if !keyframe {
                return;
            }
            match VideoTrack::create(&self.ffmpeg, self.folder.join(format!("{who}.mkv"))) {
                Ok(track) => {
                    self.pictures.insert(who, track);
                }
                Err(error) => {
                    log::warn!("gravação do vídeo não começou: {error}");
                    return;
                }
            }
        }
        let offset = self.start.elapsed() + self.picture_lag(who);
        let Some(track) = self.pictures.get_mut(&who) else { return };
        if !track.write_first(unit, keyframe, offset) {
            return;
        }
        let rotation = rotation & 3;
        if track.turns.last().is_none_or(|(_, last)| *last != rotation) {
            let at = track.began.map_or(0.0, |began| began.elapsed().as_secs_f64());
            track.turns.push((at, rotation));
        }
    }

    fn discard(self) {
        let folder = self.folder.clone();
        let pictures: Vec<VideoTrack> = self.pictures.into_values().collect();
        drop((self.mic, self.peer));
        std::thread::spawn(move || {
            for track in pictures {
                let _ = track.close();
            }
            let _ = std::fs::remove_dir_all(folder);
        });
    }

    /// Builds the file: their picture and ours side by side with both voices (MP4), or the voices alone (M4A).
    async fn finish(mut self, ffmpeg: &std::path::Path, target: PathBuf, peer_name: String) -> Result<PathBuf, String> {
        for track in [&mut self.mic, &mut self.peer] {
            if track.samples == 0 {
                track.write(&[0i16; FRAME_SAMPLES], 0);
            }
            let _ = track.file.flush();
        }
        // The whole length, to the millisecond (whole seconds cut up to one off the end of the call)
        let seconds = format!("{:.3}", (self.mic.samples.max(self.peer.samples) as f64 / SAMPLE_RATE as f64).max(1.0));
        let (mic, peer, folder) = (self.mic.path.clone(), self.peer.path.clone(), self.folder.clone());
        let pictures = std::mem::take(&mut self.pictures);
        drop(self);
        let mut closed: HashMap<u8, (PathBuf, Duration, Turns)> = tokio::task::spawn_blocking(move || {
            pictures.into_iter().filter_map(|(who, track)| track.close().map(|file| (who, file))).collect()
        })
        .await
        .map_err(|e| e.to_string())?;

        let sound_inputs = |command: &mut tokio::process::Command| {
            command
                .args(["-y", "-loglevel", "error", "-f", "s16le", "-ar", "16000", "-ac", "1", "-i"])
                .arg(&mic)
                .args(["-f", "s16le", "-ar", "16000", "-ac", "1", "-i"])
                .arg(&peer);
        };
        let result = if closed.is_empty() {
            let out = target.with_extension("m4a");
            let mut command = paths::command(ffmpeg);
            sound_inputs(&mut command);
            command.args(["-filter_complex", "amix=inputs=2:duration=longest:normalize=0", "-c:a", "aac", "-b:a", "64k"]).arg(&out);
            match command.output().await {
                Ok(output) if output.status.success() => Ok(out),
                Ok(output) => Err(String::from_utf8_lossy(&output.stderr).to_string()),
                Err(error) => Err(error.to_string()),
            }
        } else {
            let out = target.with_extension("mp4");
            let tiles = vec![
                Tile { name: peer_name, picture: closed.remove(&0) },
                Tile { name: "Mr. Trote".into(), picture: closed.remove(&OWN_PICTURE) },
            ];
            let mut built = Err("ffmpeg não montou o vídeo".to_string());
            for labels in [true, false] {
                let mut command = paths::command(ffmpeg);
                sound_inputs(&mut command);
                // A phone changes its picture's size during the call (320 × 180, then 480 × 270): ffmpeg would rebuild
                // the whole filter on it, restarting every picture's clock, and both halves froze from there
                // (18/12/2026, at 17 s). Without the rebuild, the scale in the filter takes each new size as it comes.
                for tile in &tiles {
                    if let Some((path, _, _)) = &tile.picture {
                        command.args(["-reinit_filter", "0", "-i"]).arg(path);
                    }
                }
                command
                    .args(["-filter_complex", &grid_filter(&tiles, labels), "-map", "[v]", "-map", "[a]", "-t", &seconds])
                    .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "24", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "96k", "-movflags", "+faststart"])
                    .arg(&out);
                match command.output().await {
                    Ok(output) if output.status.success() => {
                        built = Ok(out.clone());
                        break;
                    }
                    // Without a font the names cannot be drawn: built again without them
                    Ok(output) => built = Err(String::from_utf8_lossy(&output.stderr).chars().take(300).collect()),
                    Err(error) => {
                        built = Err(error.to_string());
                        break;
                    }
                }
            }
            built
        };
        let _ = std::fs::remove_dir_all(folder);
        result
    }
}

struct Tile {
    name: String,
    picture: Option<(PathBuf, Duration, Turns)>,
}

const FRAME_W: u32 = 1280;
const FRAME_H: u32 = 720;

fn tile_name(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '+' | '-' | '.')).take(28).collect::<String>().trim().to_string()
}

/// The filter that undoes WhatsApp's rotation (the same turn as outgoing.rs and the window: 1 → a quarter
/// counter-clockwise, 3 → a quarter clockwise).
fn upright_filter(rotation: u8) -> &'static str {
    match rotation & 3 {
        1 => "transpose=cclock,",
        3 => "transpose=clock,",
        2 => "hflip,vflip,",
        _ => "",
    }
}

/// Both voices mixed, and the two tiles side by side (a tile with no picture shows the name). A picture that turned
/// during the call is cut where it turned, each part set upright and fitted, then joined again.
fn grid_filter(tiles: &[Tile], labels: bool) -> String {
    let w = (FRAME_W / 2) & !1;
    let h = FRAME_H;
    let fit = format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=0x151B2E,setsar=1");
    let mut filter = format!("[0:a][1:a]amix=inputs=2:duration=longest:normalize=0[a];color=c=0x0B1020:s={FRAME_W}x{FRAME_H}:r=15[b0]");
    let mut input = 2;
    for (index, tile) in tiles.iter().enumerate() {
        let x = index as u32 * w;
        let name = tile_name(&tile.name);
        if let Some((_, offset, turns)) = &tile.picture {
            if turns.len() <= 1 {
                let upright = turns.first().map(|(_, rotation)| upright_filter(*rotation)).unwrap_or("");
                filter.push_str(&format!(";[{input}:v]setpts=PTS-STARTPTS,fps=15,{upright}{fit}"));
            } else {
                let parts = turns.len();
                filter.push_str(&format!(";[{input}:v]setpts=PTS-STARTPTS,fps=15,split={parts}"));
                for part in 0..parts {
                    filter.push_str(&format!("[p{index}_{part}]"));
                }
                for (part, (from, rotation)) in turns.iter().enumerate() {
                    let until = turns.get(part + 1).map(|(to, _)| format!(":end={to:.3}")).unwrap_or_default();
                    filter.push_str(&format!(
                        ";[p{index}_{part}]trim=start={from:.3}{until},setpts=PTS-STARTPTS,{}{fit}[q{index}_{part}]",
                        upright_filter(*rotation)
                    ));
                }
                filter.push(';');
                for part in 0..parts {
                    filter.push_str(&format!("[q{index}_{part}]"));
                }
                filter.push_str(&format!("concat=n={parts}:v=1:a=0"));
            }
            filter.push_str(&format!(",tpad=start_duration={:.3}:color=0x151B2E", offset.as_secs_f64()));
            if labels && !name.is_empty() {
                filter.push_str(&format!(",drawtext=text='{name}':fontcolor=white:fontsize=22:x=14:y=h-th-14:box=1:boxcolor=black@0.5:boxborderw=6"));
            }
            input += 1;
        } else {
            filter.push_str(&format!(";color=c=0x1F2A56:s={w}x{h}:r=15"));
            if labels && !name.is_empty() {
                filter.push_str(&format!(",drawtext=text='{name}':fontcolor=white:fontsize=40:x=(w-tw)/2:y=(h-th)/2"));
            }
        }
        let next = if index + 1 == tiles.len() { "[v]".to_string() } else { format!("[b{}]", index + 1) };
        filter.push_str(&format!("[t{index}];[b{index}][t{index}]overlay={x}:0{next}"));
    }
    filter
}

#[cfg(test)]
mod tests {
    use super::{OWN_PICTURE, Recorder, THEIR_SOUND_LAG, VideoTrack, phone_ceiling_bps, round_trip_ms};
    use std::time::{Duration, Instant};

    /// The recording keeps every picture from the first one, at the time it came: the ffmpeg flag that dropped the
    /// first seconds while it worked out the stream (and put the picture 4 s ahead of its sound) must not come back.
    #[test]
    fn the_recorded_picture_keeps_its_first_seconds() {
        let dir = std::env::temp_dir().join(format!("mr-trote-faixa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        // 3 s of a test picture at 15 a second, with a delimiter before each picture (what splits them)
        let source = dir.join("fonte.h264");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=15", "-t", "3"])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-profile:v", "baseline", "-x264-params", "aud=1:keyint=15", "-f", "h264"])
            .arg(&source)
            .status()
            .expect("ffmpeg");
        assert!(made.success());
        let units = crate::videos::split_units(&std::fs::read(&source).expect("source"));
        assert_eq!(units.len(), 45);
        let mut track = VideoTrack::create(&"ffmpeg".into(), dir.join("faixa.mkv")).expect("track");
        let began = Instant::now();
        for (index, (unit, keyframe)) in units.iter().enumerate() {
            let due = began + Duration::from_secs_f64(index as f64 / 15.0);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            assert!(track.write_first(unit, *keyframe, Duration::ZERO));
        }
        let (path, _, _) = track.close().expect("a recorded track");
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(&path)
            .output()
            .expect("ffprobe");
        let times: Vec<f64> = String::from_utf8_lossy(&probe.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(times.len(), 45, "every picture kept");
        assert!(times[0] < 0.1, "the first picture at the start, not after ffmpeg's analysis: {}", times[0]);
        assert!((times[44] - times[0] - 44.0 / 15.0).abs() < 0.2, "the pictures keep the time they came: {}", times[44]);
    }

    /// A whole call through the recorder, written as a call writes it, and the file it builds: every flash of a
    /// picture meets its beep. Ours goes out with its sound on one clock; theirs comes with their voice
    /// THEIR_SOUND_LAG behind (the library's playout buffer), which the recording takes back. Checked on the finished
    /// MP4, in both halves.
    #[test]
    fn a_recorded_call_keeps_each_picture_with_its_sound() {
        use super::{FRAME_SAMPLES, SAMPLE_RATE, Side};
        let dir = std::env::temp_dir().join(format!("mr-trote-sinc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        // Flashes three pictures long, by picture number from the answer: ours at 1.0 s and 2.6 s, theirs at 1.8 s
        // and 3.4 s
        let (ours, theirs) = ([15u64, 39], [27u64, 51]);
        let source = |name: &str, at: &[u64]| {
            let path = dir.join(name);
            let when: Vec<String> = at.iter().map(|n| format!("between(n,{n},{})", n + 2)).collect();
            let made = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=c=black:s=320x240:r=15:d=4.4", "-vf"])
                .arg(format!("drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='{}'", when.join("+")))
                .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-profile:v", "baseline", "-x264-params", "aud=1:keyint=15", "-f", "h264"])
                .arg(&path)
                .status()
                .expect("ffmpeg");
            assert!(made.success());
            crate::videos::split_units(&std::fs::read(&path).expect("source"))
        };
        let (our_units, their_units) = (source("nosso.h264", &ours), source("deles.h264", &theirs));
        // The beeps: 200 ms of 1 kHz from the flash's first picture
        let beeps = |at: &[u64]| {
            let mut pcm = vec![0i16; FRAME_SAMPLES * 74];
            for n in at {
                let first = (n * SAMPLE_RATE / 15) as usize;
                for i in 0..(SAMPLE_RATE / 5) as usize {
                    pcm[first + i] = ((i as f64 * std::f64::consts::TAU * 1000.0 / SAMPLE_RATE as f64).sin() * 12_000.0) as i16;
                }
            }
            pcm
        };
        let (our_pcm, their_pcm) = (beeps(&ours), beeps(&theirs));

        let mut recorder = Recorder::start(&dir, "sinc", false).expect("recorder");
        // It rings for a while before they answer
        std::thread::sleep(Duration::from_millis(400));
        let answered = Instant::now();
        enum Write<'a> {
            Picture(u8, &'a (Vec<u8>, bool)),
            Sound(Side, &'a [i16]),
        }
        let mut writes: Vec<(Duration, Write)> = Vec::new();
        for (i, unit) in our_units.iter().enumerate() {
            writes.push((Duration::from_secs_f64(i as f64 / 15.0), Write::Picture(OWN_PICTURE, unit)));
        }
        for (i, unit) in their_units.iter().enumerate() {
            writes.push((Duration::from_secs_f64(i as f64 / 15.0) + Duration::from_millis(3), Write::Picture(0, unit)));
        }
        // A sound frame is handed over once its 60 ms are over, as a microphone hands it
        for (k, frame) in our_pcm.chunks_exact(FRAME_SAMPLES).enumerate() {
            writes.push((Duration::from_millis(60 * (k as u64 + 1)), Write::Sound(Side::Mic, frame)));
        }
        for (k, frame) in their_pcm.chunks_exact(FRAME_SAMPLES).enumerate() {
            writes.push((Duration::from_millis(60 * (k as u64 + 1)) + THEIR_SOUND_LAG, Write::Sound(Side::Peer, frame)));
        }
        writes.sort_by_key(|(at, _)| *at);
        for (at, write) in &writes {
            if let Some(wait) = (answered + *at).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            match write {
                Write::Picture(who, (unit, keyframe)) => recorder.write_video(*who, unit, *keyframe, 0),
                Write::Sound(side, frame) => recorder.write(*side, frame),
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let built = runtime
            .block_on(recorder.finish(std::path::Path::new("ffmpeg"), dir.join("ligacao"), "Teste".into()))
            .expect("the recording is built");

        // The first picture of each white run in a tile (the middle of the picture, away from the name), in seconds
        let flashes = |left: u32| {
            let out = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&built)
                .args(["-vf", &format!("crop=320:240:{}:240,scale=8:8,format=gray", left + 160), "-f", "rawvideo", "-"])
                .output()
                .expect("ffmpeg");
            let white: Vec<bool> = out.stdout.chunks_exact(64).map(|f| f.iter().map(|&b| u32::from(b)).sum::<u32>() / 64 > 128).collect();
            (0..white.len()).filter(|&i| white[i] && (i == 0 || !white[i - 1])).map(|i| i as f64 / 15.0).collect::<Vec<f64>>()
        };
        // Where each beep begins in the mixed sound, by 5 ms
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&built)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "s16le", "-"])
            .output()
            .expect("ffmpeg");
        let loud: Vec<bool> = out
            .stdout
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .collect::<Vec<u16>>()
            .chunks(80)
            .map(|w| w.iter().copied().max().unwrap_or(0) > 4_000)
            .collect();
        let beeps: Vec<f64> = (0..loud.len()).filter(|&i| loud[i] && (i == 0 || !loud[i - 1])).map(|i| i as f64 * 0.005).collect();
        let (our_flashes, their_flashes) = (flashes(640), flashes(0));
        // MRTROTE_KEEP=1 keeps the call's files to look at
        if std::env::var_os("MRTROTE_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            eprintln!("arquivos em {}", dir.display());
        }

        assert_eq!((our_flashes.len(), their_flashes.len(), beeps.len()), (2, 2, 4), "flashes {our_flashes:?} {their_flashes:?}, beeps {beeps:?}");
        // A flash is on the recording's 15 a second: it may sit up to a picture from its beep, no more
        for flash in our_flashes.iter().chain(&their_flashes) {
            let nearest = beeps.iter().map(|beep| beep - flash).min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap_or(f64::MAX);
            assert!(nearest.abs() < 0.07, "the flash at {flash:.3} s has its beep {:+.0} ms away (beeps {beeps:?})", nearest * 1000.0);
        }
    }

    #[test]
    fn the_ceiling_a_phone_asks_for() {
        // REMB: "REMB", one SSRC, exponent 1 and mantissa 250,000 → 500 kbit/s
        let remb = [b'R', b'E', b'M', b'B', 1, (1 << 2) | 3, 0xD0, 0x90, 0, 0, 0, 1];
        assert_eq!(phone_ceiling_bps(206, &remb), Some(500_000));
        // TMMBR: the SSRC, then exponent 2 and a 17-bit mantissa of 100,000 → 400 kbit/s (overhead bits left at 0)
        let mantissa: u32 = 100_000;
        let tmmbr = [0, 0, 0, 1, (2 << 2) | (mantissa >> 15) as u8, (mantissa >> 7) as u8, ((mantissa & 0x7f) << 1) as u8, 0];
        assert_eq!(phone_ceiling_bps(205, &tmmbr), Some(400_000));
        assert_eq!(phone_ceiling_bps(206, b"NOTREMB!"), None);
        assert_eq!(round_trip_ms(0, 0), None, "before the phone saw a report of ours there is no round trip");
    }

    /// Our pictures carry the frame bits the phone's own camera pictures carry (its packets, 18/12/2026).
    #[test]
    fn our_pictures_are_marked_as_a_phone_marks_its_own() {
        let key = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 0x4d, 0, 0, 0, 1, 0x65, 0x88];
        let referenced = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x61, 0x9a];
        let unreferenced = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x01, 0x9a];
        assert_eq!(super::frame_info_bits(&key, true, 1), 0x01, "a keyframe: the turn only (the library adds 0x08)");
        assert_eq!(super::frame_info_bits(&referenced, false, 1), 0x21);
        assert_eq!(super::frame_info_bits(&unreferenced, false, 1), 0x31);
        assert_eq!(super::frame_info_bits(&unreferenced, false, 4 | 3), 0x33, "only two bits of turn");
    }

    /// The bytes a phone sent in a real call (18/12/2026, 13h27): its PRST message, and the receive report's
    /// extension laid out as ZapFast reads it.
    #[test]
    fn what_the_phone_says_it_receives() {
        let fci = [0x50, 0x52, 0x53, 0x54, 0x00, 0x08, 0x0a, 0x04, 0x08, 0xb9, 0xcf, 0x0a, 0x20, 0x01, 0x00, 0x00];
        assert_eq!(super::prst(&fci), Some((174_009, 1)));
        assert_eq!(super::prst(b"REMB\x00\x08"), None);
        assert_eq!(super::prst(&fci[..9]), None, "a message cut short is not read");
        let mut extension = vec![0u8; 24];
        extension[..4].copy_from_slice(&1_234_567u32.to_be_bytes());
        extension[20..].copy_from_slice(&480_000u32.to_be_bytes());
        assert_eq!(super::phone_receiving(&extension), Some((1_234_567, 480_000)));
        assert_eq!(super::phone_receiving(&extension[..20]), None);
    }

    #[test]
    fn their_picture_waits_for_their_voice() {
        let dir = std::env::temp_dir().join(format!("mr-trote-teste-{}", std::process::id()));
        let video = Recorder::start(&dir, "video", false).expect("recorder");
        assert_eq!(video.picture_lag(0), THEIR_SOUND_LAG);
        assert_eq!(video.picture_lag(OWN_PICTURE), Duration::ZERO, "the video's picture goes with its own sound");
        let mirror = Recorder::start(&dir, "espelho", true).expect("recorder");
        assert_eq!(mirror.picture_lag(OWN_PICTURE), THEIR_SOUND_LAG, "the mirror sends their picture and voice back");
        video.discard();
        mirror.discard();
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(dir);
    }
}
