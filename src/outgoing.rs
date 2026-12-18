// Our picture in video mode, encoded here while the call goes on (OpenH264): one slice per picture (a phone shows
// only the keyframes of a stream cut in slices), each picture led by an access unit delimiter (the boundary an
// encoder like x264 writes, and ZapFast adds to OpenH264's), a keyframe the moment the other side asks for one, and
// the bit rate starting from the picture's size and following the loss the phone reports.
// Flow: the converted file's pictures (lying down, at most 960 × 540, videos.rs) → decoded in order on the call's
//       clock → encoded → the library. The phone turns them up by the turn the call announced (calls.rs).
// A keyframe is forced when the library says the phone lost its picture, or when a picture of ours did not fit the
// library's queue (the ones after it would refer to it). The mirror does not come through here: it sends their own
// pictures back as they came.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode, UsageType};
use openh264::formats::YUVSource;

use crate::calls::Call;

/// Pictures a second: ours, and the converted file's.
pub const FPS: f64 = 15.0;
/// 90 kHz RTP clock ticks between two of our pictures.
const STRIDE: u32 = 6_000;
/// The bit rate a call starts at before its picture's size is known, and the range the phone's loss reports move it
/// in (WhatsApp Web sends 1280 × 720 at up to 2 Mbit/s; our pictures are at most 960 × 540).
pub const START_BPS: u32 = 700_000;
pub const MIN_BPS: u32 = 150_000;
pub const MAX_BPS: u32 = 1_200_000;
/// Bits per pixel of a picture, at our 15 a second: where a call starts, and the most it climbs to. The rate follows
/// the picture's size: 960 × 432 starts at 622 kbit/s, 480 × 216 at 156. Past a quarter of a bit a pixel the picture
/// hardly looks better, and a phone has more to decode (ZapFast moves to a larger picture past that point instead).
const START_BITS_PER_PIXEL: f64 = 0.10;
const MAX_BITS_PER_PIXEL: f64 = 0.25;

/// The rate a picture of this size starts at, and the most it may climb to, inside [MIN_BPS, MAX_BPS].
pub fn rates_for(width: usize, height: usize) -> (u32, u32) {
    let per_second = (width * height) as f64 * FPS;
    let rate = |bits: f64| ((per_second * bits) as u32).clamp(MIN_BPS, MAX_BPS);
    (rate(START_BITS_PER_PIXEL), rate(MAX_BITS_PER_PIXEL))
}
/// A keyframe every 4 s even when nobody asks: a request lost on the way never leaves their picture broken for long.
const KEYFRAME_EVERY: u32 = 60;
/// The access unit delimiter that leads each picture: NAL type 9, any slice type (primary_pic_type 7), stop bit.
const DELIMITER: [u8; 6] = [0, 0, 0, 1, 0x09, 0xF0];

/// OpenH264 encoding our pictures: baseline, one slice, one thread, its bit rate changed while it runs.
struct Coder {
    encoder: Encoder,
    bps: u32,
    started: bool,
}

impl Coder {
    fn new(bps: u32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .max_frame_rate(FrameRate::from_hz(FPS as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(false)
            .usage_type(UsageType::CameraVideoRealTime)
            .profile(Profile::Baseline)
            .complexity(Complexity::Medium)
            .num_threads(1)
            .intra_frame_period(IntraFramePeriod::from_num_frames(KEYFRAME_EVERY));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        Ok(Self { encoder, bps, started: false })
    }

    /// One picture encoded at the call's bit rate, a keyframe if the call asks: its access unit and whether it is a
    /// keyframe (None when the encoder gave nothing).
    fn encode(&mut self, call: &Call, picture: &impl YUVSource) -> Option<(Vec<u8>, bool)> {
        self.encode_picture(call.video_bps(), call.take_keyframe_request(), picture)
    }

    fn encode_picture(&mut self, wanted_bps: u32, keyframe: bool, picture: &impl YUVSource) -> Option<(Vec<u8>, bool)> {
        if self.started && wanted_bps.abs_diff(self.bps) > self.bps / 20 {
            self.retarget(wanted_bps);
        }
        if keyframe {
            self.encoder.force_intra_frame();
        }
        let mut unit = DELIMITER.to_vec();
        match self.encoder.encode(picture) {
            Ok(stream) => stream.write_vec(&mut unit),
            Err(error) => {
                log::warn!("o codificador recusou uma imagem: {error}");
                return None;
            }
        }
        if !self.started {
            // The encoder exists only after its first picture. It was made with its ceiling equal to the target,
            // which OpenH264 says keeps the real rate under the target: the ceiling gets its headroom now. And it
            // becomes the phone's kind of encoder (`like_a_phone`), from the keyframe asked for here.
            self.started = true;
            if self.like_a_phone() {
                self.encoder.force_intra_frame();
            }
            self.set_ceiling(self.bps);
        }
        if unit.len() == DELIMITER.len() {
            return None;
        }
        let keyframe = crate::videos::is_keyframe(&unit);
        Some((unit, keyframe))
    }

    /// The stream a phone's own camera sends, which the phone plays smoothly where ours went in jerks (its H.264,
    /// recorded 18/12/2026): Main profile with CABAC, and every other picture one that no other refers to (two
    /// temporal layers, nal_ref_idc 0 on the upper one). OpenH264 takes these only as a whole set of parameters
    /// (the wrapper fixes one layer and CAVLC), read from the running encoder, changed and given back.
    /// false = the encoder refused them (logged) and the stream stays baseline.
    fn like_a_phone(&mut self) -> bool {
        let mut params = openh264_sys2::SEncParamExt::default();
        // SAFETY: the encoder was initialized by its first picture; both calls read or fill an SEncParamExt that
        // lives until they return.
        let read = unsafe { self.encoder.raw_api().get_option(openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast()) };
        if read != 0 {
            log::warn!("o codificador não deu os próprios parâmetros (código {read})");
            return false;
        }
        params.iEntropyCodingModeFlag = 1;
        params.iTemporalLayerNum = 2;
        params.sSpatialLayers[0].uiProfileIdc = openh264_sys2::PRO_MAIN;
        let set = unsafe { self.encoder.raw_api().set_option(openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast()) };
        if set != 0 {
            log::warn!("o codificador não aceitou o perfil Main com duas camadas (código {set})");
        }
        set == 0
    }

    /// A new target with the ceiling 50% above it. The picture's own ceiling caps the target, so going up the
    /// ceiling moves first, and going down the target does.
    fn retarget(&mut self, bps: u32) -> bool {
        let done = if bps > self.bps {
            self.set_ceiling(bps) && self.set_rate(openh264_sys2::ENCODER_OPTION_BITRATE, openh264_sys2::SPATIAL_LAYER_ALL, bps)
        } else {
            self.set_rate(openh264_sys2::ENCODER_OPTION_BITRATE, openh264_sys2::SPATIAL_LAYER_ALL, bps) && self.set_ceiling(bps)
        };
        if done {
            self.bps = bps;
        }
        done
    }

    /// The highest rate the encoder may reach while aiming at `bps`: on the picture's own layer and on the total.
    fn set_ceiling(&mut self, bps: u32) -> bool {
        let peak = bps.saturating_add(bps / 2);
        self.set_rate(openh264_sys2::ENCODER_OPTION_MAX_BITRATE, openh264_sys2::SPATIAL_LAYER_0, peak)
            && self.set_rate(openh264_sys2::ENCODER_OPTION_MAX_BITRATE, openh264_sys2::SPATIAL_LAYER_ALL, peak)
    }

    /// false = the encoder refused the rate (logged).
    fn set_rate(&mut self, option: openh264_sys2::ENCODER_OPTION, layer: openh264_sys2::LAYER_NUM, bps: u32) -> bool {
        let mut info = openh264_sys2::SBitrateInfo { iLayer: layer, iBitrate: bps as std::os::raw::c_int };
        // SAFETY: the encoder was initialized by its first picture, and both bit rate options read an SBitrateInfo
        // that lives until the call returns.
        let result = unsafe { self.encoder.raw_api().set_option(option, (&raw mut info).cast()) };
        if result != 0 {
            log::warn!("o codificador não aceitou a taxa de {} kbit/s (código {result})", bps / 1000);
        }
        result == 0
    }
}

/// The converted file goes as it is (x264, one slice, a keyframe every 2 s), without being encoded again: the stream
/// that played smoothly on a phone on 13/11 was x264's. Set by MRTROTE_ENVIO=direto while it is being compared with
/// OpenH264's.
fn direct() -> bool {
    std::env::var("MRTROTE_ENVIO").is_ok_and(|value| value == "direto")
}

/// Video mode: the file's pictures leave on the call's clock from `started`, encoded again here (or as they are, see
/// [`direct`]). `length` is the whole video (the longer of picture and sound): in a loop the picture starts over with
/// the sound.
pub fn play_file(call: Arc<Call>, units: Vec<(Vec<u8>, bool)>, started: Instant, length: f64, repeat: bool) {
    if direct() {
        log::info!("nosso vídeo vai como foi convertido (x264), sem codificar de novo");
        return play_file_direct(call, units, started, length, repeat);
    }
    log::info!("nosso vídeo vai codificado de novo aqui (OpenH264)");
    let spawned = std::thread::Builder::new().name("nosso-video".into()).spawn(move || {
        let mut decoder = match Decoder::new() {
            Ok(decoder) => decoder,
            Err(error) => return log::warn!("o vídeo não abriu: {error}"),
        };
        // Made by the first picture: its size sets the rate the call starts at
        let mut coder: Option<Coder> = None;
        let base = call.rtp_at(started);
        let loop_frames = ((length * FPS).round() as u64).max(1);
        let mut index: u64 = 0;
        while !call.ended.load(Ordering::Relaxed) {
            let position = (if repeat { index % loop_frames } else { index }) as usize;
            if !repeat && position >= units.len() {
                // The picture is over (the sound may go on): the phone keeps showing the last one
                break;
            }
            let due = started + Duration::from_secs_f64(index as f64 / FPS);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let timestamp = base.wrapping_add((index as u32).wrapping_mul(STRIDE));
            index += 1;
            // Past the file's last picture inside a loop: the last one holds until the sound starts over
            let Some((unit, _)) = units.get(position) else { continue };
            // A picture of the file that does not decode is left out; the next keyframe of the file resumes it
            let Ok(Some(picture)) = decoder.decode(unit) else { continue };
            let coder = match coder.as_mut() {
                Some(coder) => coder,
                None => {
                    let (width, height) = picture.dimensions();
                    call.fit_rate_to_picture(width, height);
                    match Coder::new(call.video_bps()) {
                        Ok(made) => coder.insert(made),
                        Err(error) => return log::warn!("o codificador de vídeo não abriu: {error}"),
                    }
                }
            };
            if let Some((unit, keyframe)) = coder.encode(&call, &picture) {
                call.send_own(&unit, keyframe, timestamp, due);
            }
        }
    });
    if let Err(error) = spawned {
        log::warn!("o envio do vídeo não começou: {error}");
    }
}

/// [`play_file`] with the file's own access units: the same clock and timestamps, no decoder or encoder. A keyframe
/// cannot be made on request here; the file's own, every 2 s, answers it. When the library had no room for a picture,
/// the ones after it wait for the file's next keyframe (they would refer to the one that did not go).
fn play_file_direct(call: Arc<Call>, units: Vec<(Vec<u8>, bool)>, started: Instant, length: f64, repeat: bool) {
    let spawned = std::thread::Builder::new().name("nosso-video".into()).spawn(move || {
        let base = call.rtp_at(started);
        let loop_frames = ((length * FPS).round() as u64).max(1);
        let mut index: u64 = 0;
        let mut wait_key = false;
        while !call.ended.load(Ordering::Relaxed) {
            let position = (if repeat { index % loop_frames } else { index }) as usize;
            if !repeat && position >= units.len() {
                break;
            }
            let due = started + Duration::from_secs_f64(index as f64 / FPS);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let timestamp = base.wrapping_add((index as u32).wrapping_mul(STRIDE));
            index += 1;
            // The phone's requests are answered by the file's next keyframe; nothing to do with them here
            call.take_keyframe_request();
            let Some((unit, keyframe)) = units.get(position) else { continue };
            if wait_key && !keyframe {
                continue;
            }
            wait_key = !call.send_own(unit, *keyframe, timestamp, due);
        }
    });
    if let Err(error) = spawned {
        log::warn!("o envio do vídeo não começou: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::{Coder, START_BPS};
    use openh264::formats::YUVSlices;

    /// Picture slices (NAL types 1 and 5) in one access unit.
    fn slices(unit: &[u8]) -> usize {
        unit.windows(4).filter(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && matches!(w[3] & 0x1f, 1 | 5)).count()
    }

    /// A detailed moving picture (the hard case for size), 960 × 540: a portrait video converted lying down.
    fn frame(i: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (w, h) = (960, 540);
        let y = (0..w * h).map(|p| ((p % w) * 3 + (p / w) * 5 + i * 9) as u8 ^ ((p * 31) % 97) as u8).collect();
        (y, vec![110u8; w * h / 4], vec![140u8; w * h / 4])
    }

    #[test]
    fn one_slice_per_picture_and_a_keyframe_when_asked() {
        let mut coder = Coder::new(START_BPS).expect("encoder");
        let mut units = Vec::new();
        for i in 0..30 {
            let (y, u, v) = frame(i);
            let picture = YUVSlices::new((&y, &u, &v), (960, 540), (960, 480, 480));
            // A request at picture 12, and the bit rate halved at 20 (set while the encoder runs)
            let bps = if i >= 20 { START_BPS / 2 } else { START_BPS };
            units.push(coder.encode_picture(bps, i == 12, &picture).expect("a picture out"));
        }
        for (i, (unit, _)) in units.iter().enumerate() {
            assert_eq!(slices(unit), 1, "picture {i} must be one slice");
            assert!(unit.starts_with(&super::DELIMITER), "picture {i} must open with the access unit delimiter");
            assert_eq!(unit.windows(5).filter(|w| *w == &super::DELIMITER[1..]).count(), 1, "one delimiter in picture {i}");
        }
        // The units split back at their delimiters, as the recorder's ffmpeg and the window's decoder read them
        let stream: Vec<u8> = units.iter().flat_map(|(unit, _)| unit.iter().copied()).collect();
        assert_eq!(crate::videos::split_units(&stream).len(), units.len());
        assert!(units[0].1, "the first picture is a keyframe");
        assert!(units[12].1, "the asked picture is a keyframe");
        assert!(!units[5].1 && !units[13].1, "the others are not");
        // The first carries the headers a phone needs to start: SPS (7) and PPS (8)
        let types: Vec<u8> = units[0].0.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3] & 0x1f).collect();
        assert!(types.contains(&7) && types.contains(&8), "headers in {types:?}");
        // From the second picture, a phone's kind of stream: a keyframe with Main profile headers, and from then every
        // other picture one nothing refers to (nal_ref_idc 0), as the phone's camera sends
        assert!(units[1].1, "the switch to the phone's kind of stream starts with a keyframe");
        let sps = units[1].0.windows(5).find(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7).expect("SPS");
        assert_eq!(sps[4], 77, "Main profile");
        let references: Vec<u8> = units[2..12]
            .iter()
            .map(|(unit, _)| unit.windows(4).find(|w| w[..3] == [0, 0, 1] && matches!(w[3] & 0x1f, 1 | 5)).map(|w| w[3] >> 5).expect("slice"))
            .collect();
        assert!(references.contains(&0) && references.iter().any(|r| *r > 0), "both kinds of picture: {references:?}");
        assert!(references.windows(2).all(|pair| (pair[0] == 0) != (pair[1] == 0)), "every other one: {references:?}");
        assert_eq!(coder.bps, START_BPS / 2);
        // The running encoder follows the whole range the phone's reports move it in, down and up
        assert!(coder.retarget(super::MIN_BPS));
        assert!(coder.retarget(super::MAX_BPS));
        assert!(coder.retarget(START_BPS));
        assert_eq!(coder.bps, START_BPS);
    }

    /// The rate follows the picture's size, inside the range the call's reports move it in.
    #[test]
    fn the_rate_follows_the_picture() {
        assert_eq!(super::rates_for(960, 432), (622_080, 1_200_000));
        assert_eq!(super::rates_for(640, 288), (276_480, 691_200));
        assert_eq!(super::rates_for(480, 216), (155_520, 388_800));
        assert_eq!(super::rates_for(160, 90), (super::MIN_BPS, super::MIN_BPS));
    }

    /// A call's whole picture path over a real converted file: every picture decodes, comes out as one slice, and
    /// fast enough for 15 a second. MRTROTE_VIDEO=…/video.h264 cargo test -- --ignored --nocapture file_reencodes
    #[test]
    #[ignore]
    fn file_reencodes_in_time() {
        let path = std::env::var("MRTROTE_VIDEO").expect("MRTROTE_VIDEO");
        let units = crate::videos::split_units(&std::fs::read(path).expect("file"));
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        let mut coder = Coder::new(START_BPS).expect("encoder");
        let began = std::time::Instant::now();
        let (mut pictures, mut bytes, mut keys) = (0usize, 0usize, 0usize);
        // MRTROTE_OUT: the stream as the phone gets it, to read its headers (ffmpeg -bsf:v trace_headers)
        let mut out = std::env::var("MRTROTE_OUT").ok().map(|path| std::fs::File::create(path).expect("output"));
        for (unit, _) in units.iter().take(450) {
            if let Ok(Some(picture)) = decoder.decode(unit) {
                let (unit, keyframe) = coder.encode_picture(START_BPS, false, &picture).expect("a picture out");
                assert_eq!(slices(&unit), 1);
                if let Some(file) = out.as_mut() {
                    std::io::Write::write_all(file, &unit).expect("write");
                }
                pictures += 1;
                bytes += unit.len();
                keys += usize::from(keyframe);
            }
        }
        let each = began.elapsed().as_secs_f64() * 1000.0 / pictures as f64;
        eprintln!("{pictures} imagens, {each:.1} ms cada, {keys} quadros-chave, {} kbit/s", bytes * 8 * 15 / pictures / 1000);
        assert!(each < 30.0, "{each:.1} ms per picture is too slow for 15 a second with room to spare");
    }
}
