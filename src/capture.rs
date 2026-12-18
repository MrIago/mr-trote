// Packet capture for a call, a diagnostic for development (MRTROTE_CAPTURA=1, never on the pendrive): the header of
// every RTP packet that crosses to and from WhatsApp's relay, ours and theirs. The payload stays encrypted (SRTP);
// the header does not: sequence, timestamp, marker, payload type and WhatsApp's extensions. It sets the phone's own
// stream, which it plays smoothly, beside ours, which it shows in jerks (18/12/2026). The same run also keeps both
// pictures' H.264 as it went each way ([`Streams`]), to compare what is inside the packets.
// Flow: the library's packet tap (TappedFactory over the native relay transport) → a channel → a thread that writes
//       dados/capturas/<time>.txt, one line per packet: µs since the relay connected, > ours or < theirs, the
//       packet's size, and its first 64 bytes in hex.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use whatsapp_rust::voip::transport::{RelayMediaChannelFactory, RelayPacketKind, classify_relay_packet};
use whatsapp_rust::wacore::voip::{PacketDir, PacketTap, TappedFactory};
use whatsapp_rust::wacore::voip_control::transport::{RelayEndpointParams, RelayResult, RelayTransportFactory, RelayTransportProvider};

/// Bytes of each packet kept: the RTP header with WhatsApp's extensions fits well inside.
const HEAD: usize = 64;

/// Whether this run captures its calls.
pub fn enabled() -> bool {
    std::env::var_os("MRTROTE_CAPTURA").is_some_and(|value| value == "1")
}

/// Dials the relay as the library does by default, with the tap in between.
pub struct CapturingProvider {
    pub dir: PathBuf,
}

#[async_trait::async_trait]
impl RelayTransportProvider for CapturingProvider {
    async fn factory(&self, relay: &RelayEndpointParams) -> RelayResult<Arc<dyn RelayTransportFactory>> {
        let runtime: Arc<dyn whatsapp_rust::Runtime> = Arc::new(whatsapp_rust::TokioRuntime);
        let inner: Arc<dyn RelayTransportFactory> = Arc::new(RelayMediaChannelFactory::new(relay.addr, runtime.clone()));
        match Capture::start(&self.dir) {
            Ok((tap, path)) => {
                log::info!("capturando os pacotes da ligação em {}", path.display());
                Ok(Arc::new(TappedFactory::new(inner, Arc::new(tap), runtime)))
            }
            Err(error) => {
                log::warn!("a captura não começou: {error}");
                Ok(inner)
            }
        }
    }
}

/// One call's capture: the tap hands packets over to the writer thread, which ends when the tap is dropped.
struct Capture {
    tx: mpsc::Sender<(u64, bool, usize, Vec<u8>)>,
    began: Instant,
}

impl Capture {
    fn start(dir: &Path) -> std::io::Result<(Self, PathBuf)> {
        std::fs::create_dir_all(dir)?;
        let stamp = stamp();
        let mut path = dir.join(format!("{stamp}.txt"));
        let mut n = 1;
        while path.exists() {
            n += 1;
            path = dir.join(format!("{stamp}-{n}.txt"));
        }
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        let (tx, rx) = mpsc::channel::<(u64, bool, usize, Vec<u8>)>();
        std::thread::Builder::new().name("captura".into()).spawn(move || {
            let _ = writeln!(file, "# µs direção tamanho cabeçalho(hex)");
            for (at, ours, size, head) in rx {
                let hex: String = head.iter().map(|b| format!("{b:02x}")).collect();
                if writeln!(file, "{at} {} {size} {hex}", if ours { '>' } else { '<' }).is_err() {
                    return;
                }
            }
            let _ = file.flush();
        })?;
        Ok((Self { tx, began: Instant::now() }, path))
    }
}

impl PacketTap for Capture {
    fn on_packet(&self, dir: PacketDir, data: &[u8]) {
        if classify_relay_packet(data) != RelayPacketKind::Rtp {
            return;
        }
        let at = self.began.elapsed().as_micros() as u64;
        let _ = self.tx.send((at, dir == PacketDir::Outbound, data.len(), data[..data.len().min(HEAD)].to_vec()));
    }
}

/// The file's name: the local date and time the relay connected, as the recordings are named.
fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %Hh%Mm%S").to_string()
}

/// Both pictures of a call as the raw H.264 that went each way, theirs and ours, to set their headers side by side
/// (`ffmpeg -i <file> -c copy -bsf:v trace_headers -f null -`): the phone's own stream plays smoothly on it, ours
/// does not (18/12/2026). Written as the call goes; the files close with it.
pub struct Streams {
    theirs: std::io::BufWriter<std::fs::File>,
    ours: std::io::BufWriter<std::fs::File>,
}

impl Streams {
    pub fn open(dir: &Path) -> Option<Self> {
        std::fs::create_dir_all(dir).ok()?;
        let stamp = stamp();
        let file = |who: &str| std::fs::File::create(dir.join(format!("{stamp} {who}.h264"))).ok().map(std::io::BufWriter::new);
        let streams = Self { theirs: file("deles")?, ours: file("nossos")? };
        log::info!("gravando o H.264 dos dois lados em {} ({stamp} …)", dir.display());
        Some(streams)
    }

    pub fn theirs(&mut self, unit: &[u8]) {
        let _ = self.theirs.write_all(unit);
    }

    pub fn ours(&mut self, unit: &[u8]) {
        let _ = self.ours.write_all(unit);
    }
}
