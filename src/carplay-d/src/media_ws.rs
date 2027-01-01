//! Zero-copy Annex-B WebCodecs MediaSink & WebSocket broadcaster.
//!
//! `cars-airplay` `ScreenStream` delivers Annex-B (`00 00 00 01`) frames to `MediaSink::on_video_frame`,
//! while `on_video_config` provides the raw `avcC`/`hvcC` configuration box (or Annex-B SPS/PPS).
//! We extract Annex-B SPS/PPS from `avcC`/`hvcC` and ensure every IDR keyframe begins with SPS+PPS
//! so Chromium WebCodecs `VideoDecoder` (configured in Annex-B mode without `description`) decodes
//! cleanly on the very first keyframe and recovers instantly on reconnect or D-gear fallback.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::{BufMut, Bytes, BytesMut};
use cars_airplay::microphone::{MicrophoneCounters, MicrophonePacketizer};
use cars_airplay::{
    AudioCodecKind, AudioFormat, AudioStreamId, MediaSink, MicrophoneConfig, MicrophoneUplink, VideoCodec,
};
use cars_plist::{Dict, Value};
use parking_lot::{Mutex, RwLock};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};
use symphonia::default::codecs::AacDecoder;
use tokio::sync::broadcast;

pub const WS_TAG_CODEC_CONFIG: u8 = 0x01;
pub const WS_TAG_VIDEO_FRAME: u8 = 0x02;
pub const WS_TAG_AUDIO_FRAME: u8 = 0x03;
pub const WS_TAG_AUDIO_CTRL: u8 = 0x04;
pub const AUDIO_CTRL_FLUSH_STOP: u8 = 1;
pub const AUDIO_CTRL_DUCK: u8 = 2;

#[derive(Clone, Debug)]
pub struct CachedCodec {
    pub codec: VideoCodec,
    pub codec_string: String,
    pub annex_b_param_sets: Vec<u8>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct VideoStatsSnapshot {
    pub stream_active: bool,
    pub codec: String,
    pub frames_total: u64,
    pub keyframes_total: u64,
    pub last_frame_bytes: usize,
    pub has_cached_idr: bool,
    pub audio_packets_total: u64,
    pub audio_desc: String,
    pub mic_active: bool,
    pub mic_packets_total: u64,
    pub mic_source: String,
    pub decoder_generation: u64,
}

struct AacStreamDecoder {
    sample_rate: u32,
    channels: u16,
    decoder: AacDecoder,
    floats: Vec<f32>,
}

impl AacStreamDecoder {
    fn new(sample_rate: u32, channels: u16) -> Result<Self, String> {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(sample_rate)
            .with_extra_data(audio_specific_config(sample_rate, channels).into());
        let decoder = AacDecoder::try_new(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("open AAC decoder: {e}"))?;
        Ok(Self {
            sample_rate,
            channels,
            decoder,
            floats: Vec::new(),
        })
    }

    fn decode_to_be_pcm(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let packet = PacketRef::new(0, Timestamp::from(0i64), Duration::from(0u64), payload);
        let decoded = self
            .decoder
            .decode_ref(&packet)
            .map_err(|e| format!("AAC decode: {e}"))?;
        decoded.copy_to_vec_interleaved(&mut self.floats);
        let mut out = Vec::with_capacity(self.floats.len() * 2);
        for &v in &self.floats {
            let s = ((v * 32767.0).round() as i32).clamp(-32768, 32767) as i16;
            out.extend_from_slice(&s.to_be_bytes());
        }
        Ok(out)
    }
}

fn aac_frequency_index(sample_rate: u32) -> u8 {
    match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3,
    }
}

fn audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let object_type: u16 = 2; // AAC-LC
    let freq_idx = u16::from(aac_frequency_index(sample_rate));
    let ch_cfg = channels.clamp(1, 7);
    ((object_type << 11) | (freq_idx << 7) | (ch_cfg << 3)).to_be_bytes()
}

struct ActiveMicWorker {
    stop: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<u32>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ActiveMicWorker {
    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let pid_guard = self.active_pid.lock();
            if let Some(pid) = *pid_guard {
                if pid > 0 && pid <= i32::MAX as u32 {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_exact_frame_fd(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
    stop: &AtomicBool,
    first_frame_deadline: Option<std::time::Instant>,
) -> bool {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    let fd = stdout.as_raw_fd();
    let mut off = 0usize;
    while off < buf.len() {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        if let Some(dl) = first_frame_deadline
            && std::time::Instant::now() >= dl
        {
            return false;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 150) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return false;
        }
        match stdout.read(&mut buf[off..]) {
            Ok(0) => return false,
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    !stop.load(Ordering::Acquire)
}

fn build_gst_opus_args(dev: &str, bitrate: u32, local_port: u16) -> Vec<String> {
    vec![
        "-q".to_owned(),
        "alsasrc".to_owned(),
        format!("device={dev}"),
        "buffer-time=120000".to_owned(),
        "latency-time=20000".to_owned(),
        "!".to_owned(),
        "audioconvert".to_owned(),
        "!".to_owned(),
        "audioresample".to_owned(),
        "!".to_owned(),
        "audio/x-raw,format=S16LE,rate=48000,channels=1".to_owned(),
        "!".to_owned(),
        "opusenc".to_owned(),
        "audio-type=voice".to_owned(),
        format!("bitrate={bitrate}"),
        "frame-size=20".to_owned(),
        "complexity=5".to_owned(),
        "!".to_owned(),
        "udpsink".to_owned(),
        "host=127.0.0.1".to_owned(),
        format!("port={local_port}"),
        "sync=false".to_owned(),
        "async=false".to_owned(),
    ]
}

fn spawn_mic_uplink_worker(
    config: MicrophoneConfig,
    uplink: MicrophoneUplink,
    mic_packets_total: Arc<AtomicU64>,
    mic_source: Arc<RwLock<String>>,
    mic_active_streams: Arc<AtomicU64>,
) -> Option<ActiveMicWorker> {
    spawn_mic_uplink_worker_inner(
        config,
        uplink,
        mic_packets_total,
        mic_source,
        mic_active_streams,
        None,
    )
}

fn spawn_mic_uplink_worker_inner(
    config: MicrophoneConfig,
    uplink: MicrophoneUplink,
    mic_packets_total: Arc<AtomicU64>,
    mic_source: Arc<RwLock<String>>,
    mic_active_streams: Arc<AtomicU64>,
    opus_test_injector: Option<Box<dyn FnOnce(u16) + Send>>,
) -> Option<ActiveMicWorker> {
    let is_opus = match config.codec {
        AudioCodecKind::Lpcm => {
            if !matches!(config.sample_rate, 8_000 | 16_000 | 24_000 | 32_000 | 48_000)
                || !(1..=2).contains(&config.channels)
            {
                tracing::warn!(
                    "[carplay-mic] unsupported LPCM capture params rate={} ch={}",
                    config.sample_rate,
                    config.channels
                );
                return None;
            }
            let frame_bytes = config.frame_bytes();
            if frame_bytes == 0 || frame_bytes > 8192 {
                return None;
            }
            false
        }
        AudioCodecKind::Opus => {
            if config.sample_rate != 48_000 || config.channels != 1 {
                tracing::warn!(
                    "[carplay-mic] unsupported Opus capture params rate={} ch={}",
                    config.sample_rate,
                    config.channels
                );
                return None;
            }
            true
        }
        other => {
            tracing::warn!("[carplay-mic] unsupported microphone codec {other:?}; skipping uplink");
            return None;
        }
    };

    let bind_addr = if uplink.destination().is_ipv4() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    };
    let udp_sock = match uplink.net().udp_bind(bind_addr) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("[carplay-mic] udp_bind({bind_addr}) failed: {e}");
            return None;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let active_pid: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    let stop_bg = stop.clone();
    let pid_bg = active_pid.clone();

    let handle = std::thread::Builder::new()
        .name("carplay-mic-uplink".to_owned())
        .spawn(move || {
            let custom_dev = std::env::var("CARPLAY_ALSA_MIC_DEV")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let candidates: Vec<String> = match custom_dev {
                Some(d) => vec![d],
                None => vec![
                    "plug:speechrec".to_owned(),
                    "speechrec".to_owned(),
                    "default".to_owned(),
                ],
            };

            let dest = uplink.destination();
            let rtp_samples = config.rtp_samples_per_packet();
            let mut counters = MicrophoneCounters::default();
            let mut marked_active = false;

            if is_opus {
                let Ok(local_rx) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else {
                    tracing::warn!("[carplay-mic] bind local loopback UDP socket for Opus capture failed");
                    udp_sock.close();
                    drop(udp_sock);
                    return;
                };
                let _ = local_rx.set_read_timeout(Some(std::time::Duration::from_millis(150)));
                let Ok(local_port) = local_rx.local_addr().map(|a| a.port()) else {
                    udp_sock.close();
                    drop(udp_sock);
                    return;
                };
                let bitrate = config.bitrate.unwrap_or(32_000).clamp(12_000, 128_000);
                let mut opus_buf = [0u8; 1536];

                if let Some(injector) = opus_test_injector {
                    injector(local_port);
                    let mut opened_any = false;
                    while !stop_bg.load(Ordering::Acquire) {
                        match local_rx.recv_from(&mut opus_buf) {
                            Ok((n, peer))
                                if peer.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
                                    && (1..=1500).contains(&n) =>
                            {
                                if !opened_any {
                                    opened_any = true;
                                    if !marked_active {
                                        marked_active = true;
                                        mic_active_streams.fetch_add(1, Ordering::AcqRel);
                                    }
                                    *mic_source.write() = "test 48000Hz Opus".to_owned();
                                }
                                if let Ok(pkt) = MicrophonePacketizer::seal_packet(
                                    &config.key,
                                    config.payload_type,
                                    &mut counters,
                                    &opus_buf[..n],
                                    rtp_samples,
                                ) {
                                    if udp_sock.send_to(&pkt, dest).is_ok() {
                                        mic_packets_total.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::TimedOut
                                        | std::io::ErrorKind::Interrupted
                                ) => {}
                            Err(_) => break,
                        }
                    }
                } else {
                    let gst_bin = std::env::var("CARPLAY_GST_LAUNCH_BIN")
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "/usr/bin/gst-launch-1.0".to_owned());

                    for dev in candidates {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let args = build_gst_opus_args(&dev, bitrate, local_port);
                        let Ok(mut child) = Command::new(&gst_bin)
                            .args(&args)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                        else {
                            continue;
                        };
                        {
                            *pid_bg.lock() = Some(child.id());
                        }
                        let mut opened_any = false;
                        let cand_started = std::time::Instant::now();
                        while !stop_bg.load(Ordering::Acquire) {
                            match local_rx.recv_from(&mut opus_buf) {
                                Ok((n, peer))
                                    if peer.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
                                        && (1..=1500).contains(&n) =>
                                {
                                    if !opened_any {
                                        opened_any = true;
                                        if !marked_active {
                                            marked_active = true;
                                            mic_active_streams.fetch_add(1, Ordering::AcqRel);
                                        }
                                        *mic_source.write() = format!("{dev} 48000Hz Opus");
                                        tracing::info!(
                                            "[carplay-mic] Opus uplink active source={dev} bitrate={bitrate} dest={dest}"
                                        );
                                    }
                                    if let Ok(pkt) = MicrophonePacketizer::seal_packet(
                                        &config.key,
                                        config.payload_type,
                                        &mut counters,
                                        &opus_buf[..n],
                                        rtp_samples,
                                    ) {
                                        if udp_sock.send_to(&pkt, dest).is_ok() {
                                            mic_packets_total.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                            | std::io::ErrorKind::Interrupted
                                    ) =>
                                {
                                    if let Ok(Some(_)) = child.try_wait() {
                                        break;
                                    }
                                    if !opened_any && cand_started.elapsed() >= std::time::Duration::from_secs(2) {
                                        tracing::warn!("[carplay-mic] Opus capture stalled on {dev}; trying next ALSA candidate");
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }

                        {
                            *pid_bg.lock() = None;
                        }
                        let _ = child.kill();
                        let _ = child.wait();

                        if opened_any || stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            } else {
                let frame_bytes = config.frame_bytes();
                let arecord_bin = std::env::var("CARPLAY_ARECORD_BIN")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/usr/bin/arecord".to_owned());

                let ch_s = config.channels.to_string();
                let rate_s = config.sample_rate.to_string();
                let mut pcm_le = vec![0u8; frame_bytes];

                for dev in candidates {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut child) = Command::new(&arecord_bin)
                        .args([
                            "-q",
                            "-D",
                            &dev,
                            "-t",
                            "raw",
                            "-f",
                            "S16_LE",
                            "-c",
                            &ch_s,
                            "-r",
                            &rate_s,
                            "--period-time=20000",
                            "--buffer-time=120000",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                    else {
                        continue;
                    };

                    {
                        *pid_bg.lock() = Some(child.id());
                    }
                    let mut opened_any = false;
                    let first_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    if let Some(mut stdout) = child.stdout.take() {
                        while !stop_bg.load(Ordering::Acquire) {
                            let dl = if opened_any { None } else { Some(first_deadline) };
                            if !read_exact_frame_fd(&mut stdout, &mut pcm_le, &stop_bg, dl) {
                                if !opened_any && std::time::Instant::now() >= first_deadline {
                                    tracing::warn!("[carplay-mic] LPCM capture stalled on {dev}; trying next ALSA candidate");
                                }
                                break;
                            }
                            if !opened_any {
                                opened_any = true;
                                if !marked_active {
                                    marked_active = true;
                                    mic_active_streams.fetch_add(1, Ordering::AcqRel);
                                }
                                *mic_source.write() = format!("{dev} {}Hz", config.sample_rate);
                                tracing::info!(
                                    "[carplay-mic] LPCM uplink active source={dev} rate={}Hz ch={} frame={}B dest={dest}",
                                    config.sample_rate,
                                    config.channels,
                                    frame_bytes
                                );
                            }
                            let wire_pcm = MicrophonePacketizer::to_wire_pcm(&pcm_le);
                            if let Ok(pkt) = MicrophonePacketizer::seal_packet(
                                &config.key,
                                config.payload_type,
                                &mut counters,
                                &wire_pcm,
                                rtp_samples,
                            ) {
                                if udp_sock.send_to(&pkt, dest).is_ok() {
                                    mic_packets_total.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }

                    // Clear active_pid BEFORE reaping child so stop_and_join can never signal a recycled PID
                    {
                        *pid_bg.lock() = None;
                    }
                    let _ = child.kill();
                    let _ = child.wait();

                    if opened_any || stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                }
            }

            if marked_active {
                mic_active_streams.fetch_sub(1, Ordering::AcqRel);
            }
            udp_sock.close();
            drop(udp_sock);
        })
        .ok()?;

    Some(ActiveMicWorker {
        stop,
        active_pid,
        handle: Some(handle),
    })
}

pub struct WebCodecsMediaSink {
    codec_state: RwLock<CachedCodec>,
    cached_idr: Mutex<Option<Bytes>>,
    recovery_cb: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    aac_decoders: Mutex<HashMap<AudioStreamId, AacStreamDecoder>>,
    microphones: Mutex<HashMap<AudioStreamId, ActiveMicWorker>>,
    mic_generation: AtomicU64,
    duck_state: Mutex<(bool, u16, u16)>,
    stream_active: AtomicBool,
    has_idr_in_generation: AtomicBool,
    decoder_generation: AtomicU64,
    frames_total: AtomicU64,
    keyframes_total: AtomicU64,
    last_frame_bytes: AtomicU64,
    audio_packets_total: AtomicU64,
    audio_desc: RwLock<String>,
    mic_active_streams: Arc<AtomicU64>,
    mic_packets_total: Arc<AtomicU64>,
    mic_source: Arc<RwLock<String>>,
    video_tx: broadcast::Sender<Bytes>,
    audio_tx: broadcast::Sender<Bytes>,
}

impl Drop for WebCodecsMediaSink {
    fn drop(&mut self) {
        let workers: Vec<ActiveMicWorker> = self.microphones.lock().drain().map(|(_, w)| w).collect();
        for w in workers {
            w.stop_and_join();
        }
    }
}

impl WebCodecsMediaSink {
    pub fn new() -> Arc<Self> {
        let (video_tx, _) = broadcast::channel(256);
        let (audio_tx, _) = broadcast::channel(2048);
        Arc::new(Self {
            codec_state: RwLock::new(CachedCodec {
                codec: VideoCodec::H264,
                codec_string: "avc1.64002a".to_owned(),
                annex_b_param_sets: Vec::new(),
            }),
            cached_idr: Mutex::new(None),
            recovery_cb: Mutex::new(None),
            aac_decoders: Mutex::new(HashMap::new()),
            microphones: Mutex::new(HashMap::new()),
            mic_generation: AtomicU64::new(1),
            duck_state: Mutex::new((false, 32768, 120)),
            stream_active: AtomicBool::new(false),
            has_idr_in_generation: AtomicBool::new(false),
            decoder_generation: AtomicU64::new(1),
            frames_total: AtomicU64::new(0),
            keyframes_total: AtomicU64::new(0),
            last_frame_bytes: AtomicU64::new(0),
            audio_packets_total: AtomicU64::new(0),
            audio_desc: RwLock::new(String::new()),
            mic_active_streams: Arc::new(AtomicU64::new(0)),
            mic_packets_total: Arc::new(AtomicU64::new(0)),
            mic_source: Arc::new(RwLock::new(String::new())),
            video_tx,
            audio_tx,
        })
    }

    pub fn is_stream_active(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    pub fn decoder_generation(&self) -> u64 {
        self.decoder_generation.load(Ordering::Acquire)
    }

    pub fn has_param_sets(&self) -> bool {
        !self.codec_state.read().annex_b_param_sets.is_empty()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Bytes> {
        self.video_tx.subscribe()
    }

    pub fn subscribe_audio(&self) -> broadcast::Receiver<Bytes> {
        self.audio_tx.subscribe()
    }

    pub fn codec_packet(&self) -> Bytes {
        let cs = self.codec_state.read();
        build_codec_packet(cs.codec, &cs.codec_string)
    }

    pub fn current_duck_packet(&self) -> Bytes {
        let (ducked, gain_q15, ramp_ms) = *self.duck_state.lock();
        build_audio_duck_packet(ducked, gain_q15, ramp_ms)
    }

    pub fn cached_idr_packet(&self) -> Option<Bytes> {
        self.cached_idr.lock().clone()
    }

    pub fn request_keyframe(&self) {
        if let Some(cb) = self.recovery_cb.lock().clone() {
            cb();
        }
    }

    /// Push a raw frame packet directly (used by LAN upstream relay bridge).
    pub fn push_relay_packet(&self, packet: Bytes) {
        let tag = packet.first().copied().unwrap_or(0);
        if tag == WS_TAG_CODEC_CONFIG {
            *self.cached_idr.lock() = None;
            self.has_idr_in_generation.store(false, Ordering::Release);
            self.decoder_generation.fetch_add(1, Ordering::AcqRel);
        } else if tag == WS_TAG_VIDEO_FRAME {
            let is_idr = packet.get(1).copied().unwrap_or(0) & 0x01 != 0;
            if is_idr {
                self.has_idr_in_generation.store(true, Ordering::Release);
                self.keyframes_total.fetch_add(1, Ordering::Relaxed);
                *self.cached_idr.lock() = Some(packet.clone());
            } else if !self.has_idr_in_generation.load(Ordering::Acquire) {
                return;
            }
            self.stream_active.store(true, Ordering::Release);
            self.frames_total.fetch_add(1, Ordering::Relaxed);
            self.last_frame_bytes.store(packet.len() as u64, Ordering::Relaxed);
        }
        if tag == WS_TAG_AUDIO_FRAME || tag == WS_TAG_AUDIO_CTRL {
            let _ = self.audio_tx.send(packet);
        } else {
            let _ = self.video_tx.send(packet);
        }
    }

    pub fn stop_all_microphones(&self) {
        let workers: Vec<ActiveMicWorker> = {
            let mut map = self.microphones.lock();
            self.mic_generation.fetch_add(1, Ordering::AcqRel);
            map.drain().map(|(_, w)| w).collect()
        };
        for w in workers {
            w.stop_and_join();
        }
    }

    pub fn clear_stream(&self) {
        self.stop_all_microphones();
        self.stream_active.store(false, Ordering::Release);
        self.has_idr_in_generation.store(false, Ordering::Release);
        self.decoder_generation.fetch_add(1, Ordering::AcqRel);
        *self.cached_idr.lock() = None;
        let codec_pkt = {
            let mut cs = self.codec_state.write();
            cs.annex_b_param_sets.clear();
            build_codec_packet(cs.codec, &cs.codec_string)
        };
        self.aac_decoders.lock().clear();
        *self.audio_desc.write() = String::new();
        *self.mic_source.write() = String::new();
        *self.duck_state.lock() = (false, 32768, 80);
        let _ = self.video_tx.send(codec_pkt);
        let _ = self.audio_tx.send(build_audio_flush_packet(255));
        let _ = self.audio_tx.send(build_audio_duck_packet(false, 32768, 80));
    }

    pub fn stats(&self) -> VideoStatsSnapshot {
        let cs = self.codec_state.read();
        VideoStatsSnapshot {
            stream_active: self.stream_active.load(Ordering::Acquire),
            codec: cs.codec_string.clone(),
            frames_total: self.frames_total.load(Ordering::Relaxed),
            keyframes_total: self.keyframes_total.load(Ordering::Relaxed),
            last_frame_bytes: self.last_frame_bytes.load(Ordering::Relaxed) as usize,
            has_cached_idr: self.cached_idr.lock().is_some(),
            audio_packets_total: self.audio_packets_total.load(Ordering::Relaxed),
            audio_desc: self.audio_desc.read().clone(),
            mic_active: self.mic_active_streams.load(Ordering::Acquire) > 0,
            mic_packets_total: self.mic_packets_total.load(Ordering::Relaxed),
            mic_source: self.mic_source.read().clone(),
            decoder_generation: self.decoder_generation.load(Ordering::Acquire),
        }
    }
}

impl MediaSink for WebCodecsMediaSink {
    fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
        if stream_type != 110 {
            return;
        }
        self.has_idr_in_generation.store(false, Ordering::Release);
        self.decoder_generation.fetch_add(1, Ordering::AcqRel);
        *self.cached_idr.lock() = None;
        let mut cs = self.codec_state.write();
        cs.codec = codec;
        cs.codec_string = match codec {
            VideoCodec::H264 => "avc1.64002a".to_owned(),
            VideoCodec::H265 => "hvc1.1.6.L120.B0".to_owned(),
        };
        cs.annex_b_param_sets.clear();
        let pkt = build_codec_packet(cs.codec, &cs.codec_string);
        drop(cs);
        let _ = self.video_tx.send(pkt);
    }

    fn on_video_config(&self, stream_type: i32, codec_data: &[u8]) {
        if stream_type != 110 || codec_data.is_empty() {
            return;
        }
        let mut cs = self.codec_state.write();
        let prev_str = cs.codec_string.clone();
        let prev_params = cs.annex_b_param_sets.clone();
        match cs.codec {
            VideoCodec::H264 => {
                if let Some((codec_str, param_sets)) = parse_avcc_to_annex_b(codec_data) {
                    cs.codec_string = codec_str;
                    cs.annex_b_param_sets = param_sets;
                } else if starts_with_annex_b(codec_data) {
                    cs.annex_b_param_sets = codec_data.to_vec();
                }
            }
            VideoCodec::H265 => {
                if let Some((codec_str, param_sets)) = parse_hvcc_to_annex_b(codec_data) {
                    cs.codec_string = codec_str;
                    cs.annex_b_param_sets = param_sets;
                } else if starts_with_annex_b(codec_data) {
                    cs.annex_b_param_sets = codec_data.to_vec();
                }
            }
        }
        let changed = cs.codec_string != prev_str || cs.annex_b_param_sets != prev_params;
        let pkt = build_codec_packet(cs.codec, &cs.codec_string);
        drop(cs);
        if changed {
            self.has_idr_in_generation.store(false, Ordering::Release);
            self.decoder_generation.fetch_add(1, Ordering::AcqRel);
            *self.cached_idr.lock() = None;
        }
        let _ = self.video_tx.send(pkt);
    }

    fn on_video_frame(&self, stream_type: i32, annex_b: Vec<u8>, sender_nanos: u64, _arrival_nanos: u64) {
        if stream_type != 110 || annex_b.is_empty() {
            return;
        }
        let (codec, param_sets) = {
            let cs = self.codec_state.read();
            (cs.codec, cs.annex_b_param_sets.clone())
        };
        let is_hevc = codec == VideoCodec::H265;
        let (is_idr, has_sps) = inspect_annex_b(&annex_b, is_hevc);

        if !is_idr && !self.has_idr_in_generation.load(Ordering::Acquire) {
            return;
        }

        let pts_us = sender_nanos / 1_000;
        let flags: u8 = (if is_idr { 0x01 } else { 0 }) | (if is_hevc { 0x02 } else { 0 });

        let extra = if is_idr && !has_sps && !param_sets.is_empty() {
            param_sets.len()
        } else {
            0
        };
        let mut buf = BytesMut::with_capacity(10 + extra + annex_b.len());
        buf.put_u8(WS_TAG_VIDEO_FRAME);
        buf.put_u8(flags);
        buf.put_u64(pts_us);
        if extra > 0 {
            buf.extend_from_slice(&param_sets);
        }
        buf.extend_from_slice(&annex_b);
        let packet = buf.freeze();

        if is_idr {
            self.has_idr_in_generation.store(true, Ordering::Release);
            self.keyframes_total.fetch_add(1, Ordering::Relaxed);
            *self.cached_idr.lock() = Some(packet.clone());
        }
        self.stream_active.store(true, Ordering::Release);
        self.frames_total.fetch_add(1, Ordering::Relaxed);
        self.last_frame_bytes.store(packet.len() as u64, Ordering::Relaxed);
        let _ = self.video_tx.send(packet);
    }

    fn set_video_recovery_handler(&self, stream_type: i32, handler: Option<Arc<dyn Fn() + Send + Sync>>) {
        if stream_type != 110 {
            return;
        }
        *self.recovery_cb.lock() = handler;
    }

    fn on_screen_stream_active(&self, stream_type: i32, active: bool) {
        if stream_type != 110 {
            return;
        }
        self.stream_active.store(active, Ordering::Release);
        if !active {
            self.has_idr_in_generation.store(false, Ordering::Release);
            *self.cached_idr.lock() = None;
        }
    }

    fn on_audio_started(&self, id: &AudioStreamId, format: &AudioFormat, _first_sample: u32) {
        self.aac_decoders.lock().remove(id);
        let decoded_tag = if format.codec == AudioCodecKind::AacLc {
            "->PCM"
        } else {
            ""
        };
        *self.audio_desc.write() = format!(
            "{:?}{decoded_tag} {}Hz {}ch ({})",
            format.codec, format.sample_rate, format.channels, format.audio_type
        );
    }

    fn on_audio_rtp(&self, id: &AudioStreamId, format: &AudioFormat, rtp: &[u8], _sample: u32) {
        let Some(payload) = extract_rtp_payload(rtp) else {
            return;
        };
        if format.codec == AudioCodecKind::Opus && payload.len() < 4 {
            // Skip Opus DTX filler packets.
            return;
        }

        let channels: u8 = format.channels.clamp(1, 2) as u8;
        let stream_kind: u8 = if format.audio_type == "media" { 0 } else { 1 };

        if format.codec == AudioCodecKind::AacLc {
            enum AacOutcome {
                Decoded(Vec<u8>),
                BadPacket,
                InitUnavailable,
            }
            let outcome = {
                let mut map = self.aac_decoders.lock();
                let need_init = match map.get(id) {
                    Some(d) => d.sample_rate != format.sample_rate || d.channels != format.channels,
                    None => true,
                };
                if need_init {
                    match AacStreamDecoder::new(format.sample_rate, format.channels) {
                        Ok(dec) => {
                            map.insert(id.clone(), dec);
                        }
                        Err(_) => {
                            map.remove(id);
                        }
                    }
                }
                match map.get_mut(id) {
                    Some(dec) => match dec.decode_to_be_pcm(payload) {
                        Ok(pcm) => AacOutcome::Decoded(pcm),
                        Err(_) => {
                            map.remove(id);
                            AacOutcome::BadPacket
                        }
                    },
                    None => AacOutcome::InitUnavailable,
                }
            };
            match outcome {
                AacOutcome::Decoded(pcm) => {
                    if pcm.is_empty() {
                        return;
                    }
                    let mut buf = BytesMut::with_capacity(8 + pcm.len());
                    buf.put_u8(WS_TAG_AUDIO_FRAME);
                    buf.put_u8(0); // LPCM 16-bit big-endian (decoded in Rust from AAC-LC)
                    buf.put_u8(channels);
                    buf.put_u8(stream_kind);
                    buf.put_u32(format.sample_rate);
                    buf.extend_from_slice(&pcm);
                    self.audio_packets_total.fetch_add(1, Ordering::Relaxed);
                    let _ = self.audio_tx.send(buf.freeze());
                    return;
                }
                AacOutcome::BadPacket => {
                    // Drop single corrupt AAC packet instead of falling through to WebCodecs AudioDecoder
                    return;
                }
                AacOutcome::InitUnavailable => {}
            }
        }

        let codec_id: u8 = match format.codec {
            AudioCodecKind::Lpcm => 0,
            AudioCodecKind::AacLc => 1,
            AudioCodecKind::Opus => 2,
        };
        let mut buf = BytesMut::with_capacity(8 + payload.len());
        buf.put_u8(WS_TAG_AUDIO_FRAME);
        buf.put_u8(codec_id);
        buf.put_u8(channels);
        buf.put_u8(stream_kind);
        buf.put_u32(format.sample_rate);
        buf.extend_from_slice(payload);
        self.audio_packets_total.fetch_add(1, Ordering::Relaxed);
        let _ = self.audio_tx.send(buf.freeze());
    }

    fn on_audio_stopped(&self, id: &AudioStreamId) {
        self.aac_decoders.lock().remove(id);
        let stream_kind: u8 = if id.audio_type == "media" { 0 } else { 1 };
        let _ = self.audio_tx.send(build_audio_flush_packet(stream_kind));
    }

    fn on_audio_duck(&self, ducked: bool, params: &Dict) {
        let gain: f32 = if ducked {
            plist_number(params, "volume")
                .filter(|db| db.is_finite() && *db <= 0.0)
                .map(|db| (10.0_f64.powf(db / 20.0) as f32).clamp(0.05, 1.0))
                .unwrap_or(0.22)
        } else {
            1.0
        };
        let ramp_ms: u16 = plist_number(params, "durationMs")
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map(|ms| (ms.round() as i64).clamp(30, 1500) as u16)
            .unwrap_or(220);
        let gain_q15 = (f64::from(gain) * 32768.0).round().clamp(0.0, 32768.0) as u16;
        *self.duck_state.lock() = (ducked, gain_q15, ramp_ms);
        let _ = self.audio_tx.send(build_audio_duck_packet(ducked, gain_q15, ramp_ms));
    }

    fn on_microphone_started(&self, id: &AudioStreamId, config: &MicrophoneConfig, uplink: &MicrophoneUplink) {
        let (prev, generation) = {
            let mut map = self.microphones.lock();
            let generation = self.mic_generation.load(Ordering::Acquire);
            (map.remove(id), generation)
        };
        if let Some(prev) = prev {
            prev.stop_and_join();
        }
        if self.mic_generation.load(Ordering::Acquire) != generation {
            return;
        }
        if let Some(worker) = spawn_mic_uplink_worker(
            config.clone(),
            uplink.clone(),
            self.mic_packets_total.clone(),
            self.mic_source.clone(),
            self.mic_active_streams.clone(),
        ) {
            let displaced = {
                let mut map = self.microphones.lock();
                if self.mic_generation.load(Ordering::Acquire) != generation {
                    drop(map);
                    worker.stop_and_join();
                    return;
                }
                map.insert(id.clone(), worker)
            };
            if let Some(old) = displaced {
                old.stop_and_join();
            }
        }
    }

    fn on_microphone_stopped(&self, id: &AudioStreamId) {
        if let Some(worker) = self.microphones.lock().remove(id) {
            worker.stop_and_join();
        }
    }
}

fn plist_number(params: &Dict, key: &str) -> Option<f64> {
    match params.get(key)? {
        Value::Int(v) => Some(*v as f64),
        Value::UInt(v) => Some(*v as f64),
        Value::Real(v) => Some(*v),
        _ => None,
    }
}

/// Extracts the RFC 3550 RTP payload, properly stripping CSRC list, header extension, and trailing padding.
pub fn extract_rtp_payload(rtp: &[u8]) -> Option<&[u8]> {
    if rtp.len() <= 12 || (rtp[0] >> 6) != 2 {
        return None;
    }
    let has_pad = (rtp[0] & 0x20) != 0;
    let has_ext = (rtp[0] & 0x10) != 0;
    let csrc_count = usize::from(rtp[0] & 0x0f);
    let mut pos = 12 + 4 * csrc_count;
    if pos >= rtp.len() {
        return None;
    }
    if has_ext {
        if pos + 4 > rtp.len() {
            return None;
        }
        let ext_words = usize::from(u16::from_be_bytes([rtp[pos + 2], rtp[pos + 3]]));
        pos = pos.checked_add(4 + 4 * ext_words)?;
        if pos >= rtp.len() {
            return None;
        }
    }
    let mut end = rtp.len();
    if has_pad {
        let pad_len = usize::from(rtp[end - 1]);
        if pad_len == 0 || pos + pad_len >= end {
            return None;
        }
        end -= pad_len;
    }
    (pos < end).then(|| &rtp[pos..end])
}

pub fn build_audio_flush_packet(stream_kind: u8) -> Bytes {
    let mut b = BytesMut::with_capacity(8);
    b.put_u8(WS_TAG_AUDIO_CTRL);
    b.put_u8(AUDIO_CTRL_FLUSH_STOP);
    b.put_u8(stream_kind);
    b.put_u8(0);
    b.put_u16(0);
    b.put_u16(0);
    b.freeze()
}

pub fn build_audio_duck_packet(ducked: bool, gain_q15: u16, ramp_ms: u16) -> Bytes {
    let mut b = BytesMut::with_capacity(8);
    b.put_u8(WS_TAG_AUDIO_CTRL);
    b.put_u8(AUDIO_CTRL_DUCK);
    b.put_u8(if ducked { 1 } else { 0 });
    b.put_u8(0);
    b.put_u16(gain_q15);
    b.put_u16(ramp_ms);
    b.freeze()
}

fn build_codec_packet(codec: VideoCodec, codec_str: &str) -> Bytes {
    let raw = codec_str.as_bytes();
    let mut b = BytesMut::with_capacity(3 + raw.len());
    b.put_u8(WS_TAG_CODEC_CONFIG);
    b.put_u8(if codec == VideoCodec::H265 { 1 } else { 0 });
    b.put_u8(raw.len().min(255) as u8);
    b.extend_from_slice(&raw[..raw.len().min(255)]);
    b.freeze()
}

fn starts_with_annex_b(data: &[u8]) -> bool {
    (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
        || (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1)
}

/// Parses an ISO BMFF `avcC` decoder configuration record into `(codec_string, annex_b_sps_pps)`.
pub fn parse_avcc_to_annex_b(data: &[u8]) -> Option<(String, Vec<u8>)> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let codec_str = format!("avc1.{:02x}{:02x}{:02x}", data[1], data[2], data[3]);
    let mut out = Vec::new();
    let num_sps = (data[5] & 0x1f) as usize;
    let mut pos = 6;
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + len > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    if pos < data.len() {
        let num_pps = data[pos] as usize;
        pos += 1;
        for _ in 0..num_pps {
            if pos + 2 > data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                break;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[pos..pos + len]);
            pos += len;
        }
    }
    Some((codec_str, out))
}

/// Parses an ISO BMFF `hvcC` configuration record into `(codec_string, annex_b_vps_sps_pps)`.
pub fn parse_hvcc_to_annex_b(data: &[u8]) -> Option<(String, Vec<u8>)> {
    if data.len() < 23 || data[0] != 1 {
        return None;
    }
    let profile_idc = data[1] & 0x1f;
    let level_idc = data[12];
    let codec_str = format!("hvc1.{profile_idc}.6.L{level_idc}.B0");
    let num_arrays = data[22] as usize;
    let mut pos = 23;
    let mut out = Vec::new();
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            break;
        }
        let _nalu_type = data[pos] & 0x3f;
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                break;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[pos..pos + len]);
            pos += len;
        }
    }
    Some((codec_str, out))
}

/// Inspects an Annex-B buffer for IDR slice and SPS presence.
pub fn inspect_annex_b(data: &[u8], is_hevc: bool) -> (bool, bool) {
    let mut is_idr = false;
    let mut has_sps = false;
    let mut i = 0;
    while i + 3 < data.len() {
        let header_pos = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(i + 3)
        } else if i + 4 < data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            Some(i + 4)
        } else {
            None
        };
        if let Some(hp) = header_pos {
            if hp < data.len() {
                let b = data[hp];
                if is_hevc {
                    let ntype = (b >> 1) & 0x3f;
                    if (16..=21).contains(&ntype) {
                        is_idr = true;
                    } else if ntype == 33 {
                        has_sps = true;
                    }
                } else {
                    let ntype = b & 0x1f;
                    if ntype == 5 {
                        is_idr = true;
                    } else if ntype == 7 {
                        has_sps = true;
                    }
                }
            }
            i = hp;
        } else {
            i += 1;
        }
    }
    (is_idr, has_sps)
}

/// Offline self-test verifying pure-Rust `symphonia` AAC-LC access-unit decoding to 16-bit big-endian LPCM.
pub fn selftest_aac_decode() -> Result<(), String> {
    // Two authentic 44.1 kHz stereo ADTS frames (440 Hz sine wave; frame 0 is encoder priming, frame 1 carries tone).
    const ADTS_FRAMES: [&str; 2] = [
        "fff1508014bffcde02004c61766336332e32342e3130300042589fffffffe000055b311c2f0419af555c71f522ee4924968dcb492222033b3b3d3aafe1fb504848495cd2532348cec0c6c18181818181818d83030303220606366c181912206366c181819122446cd9b06448914b29b372cb2c008402b084215ad4054405484056a8420ad6b084215ad484056b08420ad4056a8420ad4056b084215ad4400007c1f2000007",
        "fff150800d1ffc2149eefffff456608e03658921afa9c69c6bfbbae1ae3561bfc49cbd618ccd2c5d5f9e0cd2aa07ce263fce7ea7f39fa9fcdea202230088f388bc07eecd9e11fd0df7789d04eb8ff094bfac678b9e89e2fa5084c413041ac107c00130000741d0e0",
    ];
    let mut dec = AacStreamDecoder::new(44_100, 2)?;
    let mut last_pcm = Vec::new();
    for (idx, frame_hex) in ADTS_FRAMES.iter().enumerate() {
        let adts = hex::decode(frame_hex).map_err(|e| format!("hex decode frame {idx}: {e}"))?;
        if adts.len() <= 7 {
            return Err(format!("ADTS frame {idx} too short"));
        }
        let pcm = dec.decode_to_be_pcm(&adts[7..])?;
        if pcm.len() != 1024 * 2 * 2 {
            return Err(format!(
                "frame {idx}: expected 4096 PCM bytes, got {}",
                pcm.len()
            ));
        }
        last_pcm = pcm;
    }
    let peak = last_pcm
        .chunks_exact(2)
        .map(|b| i16::from_be_bytes([b[0], b[1]]).unsigned_abs())
        .max()
        .unwrap_or(0);
    if peak < 100 {
        return Err(format!("decoded AAC frame 1 had near-zero peak amplitude ({peak})"));
    }
    Ok(())
}

/// Offline self-test verifying RTP payload stripping (CSRC/Ext/Padding), audio control packets (FLUSH/DUCK), and AAC decode.
pub fn selftest_audio_pipeline() -> Result<(), String> {
    selftest_aac_decode()?;

    // 1. Verify RFC 3550 RTP payload extraction with CSRC(1) + Extension(1 word) + Padding(2 bytes)
    let mut rtp = vec![0u8; 12 + 4 + 8 + 3 + 2];
    rtp[0] = 0x80 | 0x20 | 0x10 | 0x01; // V=2, P=1, X=1, CC=1
    // Extension header at offset 16: profile=0xbede, length=1 word (4 bytes)
    rtp[16] = 0xbe;
    rtp[17] = 0xde;
    rtp[18] = 0x00;
    rtp[19] = 0x01;
    // Payload at offset 24..27
    rtp[24] = 0x11;
    rtp[25] = 0x22;
    rtp[26] = 0x33;
    // Padding at offset 27..29
    rtp[28] = 2;
    let payload = extract_rtp_payload(&rtp).ok_or_else(|| "extract_rtp_payload returned None".to_owned())?;
    if payload != [0x11, 0x22, 0x33] {
        return Err(format!("unexpected RTP payload: {payload:?}"));
    }

    // 2. Verify dedicated audio channel delivers FLUSH_STOP and DUCK (-13.98 dB -> ~0.20)
    let sink = WebCodecsMediaSink::new();
    let mut arx = sink.subscribe_audio();
    let media_id = AudioStreamId {
        stream_type: 103,
        audio_type: "media".to_owned(),
    };
    sink.on_audio_stopped(&media_id);
    let flush_pkt = arx.try_recv().map_err(|e| format!("missing flush pkt: {e}"))?;
    if flush_pkt.len() != 8 || flush_pkt[0] != WS_TAG_AUDIO_CTRL || flush_pkt[1] != AUDIO_CTRL_FLUSH_STOP || flush_pkt[2] != 0 {
        return Err(format!("unexpected flush packet: {flush_pkt:?}"));
    }

    let mut duck_params = Dict::new();
    duck_params.insert("volume".to_owned(), Value::Real(-13.98));
    duck_params.insert("durationMs".to_owned(), Value::Int(180));
    sink.on_audio_duck(true, &duck_params);
    let duck_pkt = arx.try_recv().map_err(|e| format!("missing duck pkt: {e}"))?;
    let gain_q15 = u16::from_be_bytes([duck_pkt[4], duck_pkt[5]]);
    let ramp_ms = u16::from_be_bytes([duck_pkt[6], duck_pkt[7]]);
    if duck_pkt[0] != WS_TAG_AUDIO_CTRL || duck_pkt[1] != AUDIO_CTRL_DUCK || duck_pkt[2] != 1 || !(6000..=7200).contains(&gain_q15) || ramp_ms != 180 {
        return Err(format!("unexpected duck packet: {duck_pkt:?} gain_q15={gain_q15} ramp={ramp_ms}"));
    }

    // 3. Verify real microphone uplink capture -> S16_LE-to-BE -> ChaCha20-Poly1305 RTP UDP delivery
    selftest_microphone_uplink()?;
    Ok(())
}

fn selftest_microphone_uplink() -> Result<(), String> {
    use std::net::UdpSocket;
    use std::os::unix::fs::PermissionsExt;
    use cars_core::net::{OsNetStack, ScopedAddress};

    let receiver = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("bind mic test udp: {e}"))?;
    receiver
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let port = receiver.local_addr().map_err(|e| e.to_string())?.port();

    // Synthetic S16_LE producer script emitting known non-zero 0x1234 samples (LE: 0x34, 0x12)
    let tmp_script = std::env::temp_dir().join(format!("carplay_fake_arecord_{}.sh", std::process::id()));
    let script = "#!/bin/sh\nwhile true; do printf '\\064\\022\\064\\022\\064\\022\\064\\022\\064\\022\\064\\022\\064\\022\\064\\022'; done\n";
    std::fs::write(&tmp_script, script).map_err(|e| format!("write fake arecord: {e}"))?;
    std::fs::set_permissions(&tmp_script, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;

    let prev_bin = std::env::var("CARPLAY_ARECORD_BIN").ok();
    let prev_dev = std::env::var("CARPLAY_ALSA_MIC_DEV").ok();
    unsafe {
        std::env::set_var("CARPLAY_ARECORD_BIN", &tmp_script);
        std::env::set_var("CARPLAY_ALSA_MIC_DEV", "plug:speechrec");
    }

    let key: Vec<u8> = (1u8..=32u8).collect();
    let cfg = MicrophoneConfig::new("speechRecognition", 16_000, 1, 100, 20, key.clone());
    let uplink = MicrophoneUplink::new(
        OsNetStack::shared(),
        ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        port,
    );
    let stream_id = AudioStreamId {
        stream_type: 100,
        audio_type: "speechRecognition".to_owned(),
    };

    let sink = WebCodecsMediaSink::new();
    sink.on_microphone_started(&stream_id, &cfg, &uplink);

    let mut pkt = [0u8; 2048];
    let recv_res = receiver.recv(&mut pkt);

    sink.on_microphone_stopped(&stream_id);
    let _ = std::fs::remove_file(&tmp_script);
    unsafe {
        match prev_bin {
            Some(v) => std::env::set_var("CARPLAY_ARECORD_BIN", v),
            None => std::env::remove_var("CARPLAY_ARECORD_BIN"),
        }
        match prev_dev {
            Some(v) => std::env::set_var("CARPLAY_ALSA_MIC_DEV", v),
            None => std::env::remove_var("CARPLAY_ALSA_MIC_DEV"),
        }
    }

    let n = recv_res.map_err(|e| format!("no mic uplink RTP packet received: {e}"))?;
    let expected_plain_len = cfg.frame_bytes(); // 16000 * 20ms * 2B = 640B
    let expected_wire_len = MicrophonePacketizer::SEAL_OVERHEAD + expected_plain_len;
    if n != expected_wire_len {
        return Err(format!("mic uplink wire len {n} != expected {expected_wire_len}"));
    }
    let sealed_end = n - MicrophonePacketizer::NONCE_LEN;
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&pkt[sealed_end..n]);
    let plain = cars_crypto::chacha_open(
        &key,
        &nonce,
        &pkt[MicrophonePacketizer::RTP_HEADER_LEN..sealed_end],
        &pkt[4..MicrophonePacketizer::RTP_HEADER_LEN],
    )
    .map_err(|e| format!("mic uplink chacha decrypt failed: {e}"))?;
    if plain.len() != expected_plain_len || plain[0] != 0x12 || plain[1] != 0x34 {
        return Err(format!(
            "mic uplink BE PCM payload mismatch: len={} head={:02x}{:02x}",
            plain.len(),
            plain.first().copied().unwrap_or(0),
            plain.get(1).copied().unwrap_or(0)
        ));
    }
    if sink.stats().mic_active {
        return Err("mic_active remained true after on_microphone_stopped".to_owned());
    }

    // 4. Verify Wireless Opus microphone uplink framing (GStreamer pipeline args + UDP -> ChaCha20-Poly1305 RTP)
    let gst_args = build_gst_opus_args("plug:speechrec", 32_000, 41234);
    if !gst_args.iter().any(|a| a == "device=plug:speechrec")
        || !gst_args.iter().any(|a| a == "audio-type=voice")
        || !gst_args.iter().any(|a| a == "bitrate=32000")
        || !gst_args.iter().any(|a| a == "frame-size=20")
        || !gst_args.iter().any(|a| a == "port=41234")
    {
        return Err(format!("unexpected gst opus args: {gst_args:?}"));
    }
    let opus_rx = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("bind opus test udp: {e}"))?;
    opus_rx
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let opus_dest_port = opus_rx.local_addr().map_err(|e| e.to_string())?.port();
    let opus_key: Vec<u8> = (33u8..=64u8).collect();
    let mut opus_cfg = MicrophoneConfig::new("speechRecognition", 48_000, 1, 96, 20, opus_key.clone());
    opus_cfg.codec = AudioCodecKind::Opus;
    opus_cfg.bitrate = Some(32_000);
    opus_cfg.opus_clock_rate = 24_000;
    let opus_uplink = MicrophoneUplink::new(
        OsNetStack::shared(),
        ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        opus_dest_port,
    );
    let sample_opus_frame: [u8; 10] = [0x78, 0x0b, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let mic_pkts = Arc::new(AtomicU64::new(0));
    let mic_src = Arc::new(RwLock::new(String::new()));
    let mic_streams = Arc::new(AtomicU64::new(0));
    let worker = spawn_mic_uplink_worker_inner(
        opus_cfg,
        opus_uplink,
        mic_pkts.clone(),
        mic_src.clone(),
        mic_streams.clone(),
        Some(Box::new(move |local_port| {
            std::thread::spawn(move || {
                if let Ok(tx) = UdpSocket::bind("127.0.0.1:0") {
                    for _ in 0..3 {
                        let _ = tx.send_to(&sample_opus_frame, (Ipv4Addr::LOCALHOST, local_port));
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                }
            });
        })),
    )
    .ok_or_else(|| "spawn_mic_uplink_worker_inner returned None for Opus".to_owned())?;

    let mut opus_pkt = [0u8; 512];
    let on_res = opus_rx.recv(&mut opus_pkt);
    worker.stop_and_join();

    let on_len = on_res.map_err(|e| format!("no Opus mic uplink RTP packet received: {e}"))?;
    let expected_opus_wire = MicrophonePacketizer::SEAL_OVERHEAD + sample_opus_frame.len();
    if on_len != expected_opus_wire {
        return Err(format!(
            "Opus mic wire len {on_len} != expected {expected_opus_wire}"
        ));
    }
    let o_sealed_end = on_len - MicrophonePacketizer::NONCE_LEN;
    let mut o_nonce = [0u8; 12];
    o_nonce[4..].copy_from_slice(&opus_pkt[o_sealed_end..on_len]);
    let o_plain = cars_crypto::chacha_open(
        &opus_key,
        &o_nonce,
        &opus_pkt[MicrophonePacketizer::RTP_HEADER_LEN..o_sealed_end],
        &opus_pkt[4..MicrophonePacketizer::RTP_HEADER_LEN],
    )
    .map_err(|e| format!("Opus mic uplink chacha decrypt failed: {e}"))?;
    if o_plain != sample_opus_frame {
        return Err(format!("Opus mic payload mismatch: {o_plain:?}"));
    }
    if mic_streams.load(Ordering::Acquire) != 0 {
        return Err("Opus mic_active_streams remained non-zero after stop_and_join".to_owned());
    }
    Ok(())
}
