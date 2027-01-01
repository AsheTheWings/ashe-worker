//! Sans-I/O WebRTC voice audio peer powered by `rtci` and `rtci-audio`.
//!
//! Uses pure-Rust Opus (`opus-rs`) at 48 kHz mono with 20 ms frames and optional
//! AEC3/NS/AGC2 (`sonora`). On Windows, microphone capture and speaker playback
//! use WASAPI through `cpal`; non-Windows builds and tests run against a
//! pluggable [`AudioBackend`].

use crate::logger;
use anyhow::{Context, Result, anyhow};
use bytes::{Bytes, BytesMut};
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_OPUS, MediaEngine};
use rtci::peer_connection::configuration::{
    RTCConfigurationBuilder, interceptor_registry::register_default_interceptors,
};
use rtci::peer_connection::event::RTCPeerConnectionEvent;
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, CandidateServerReflexiveConfig, RTCIceCandidate,
    RTCIceServer,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtci_audio::engine::AudioSender;
use rtci_audio::opus::{OpusDecoder, OpusEncoder, OpusSendLimits};
use rtci_audio::processing::{AudioProcessor, ProcessingConfig, new_processor};
use rtci_audio::{FRAME_10MS, FRAME_20MS, MediaError, SAMPLE_RATE};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

pub const OPUS_PAYLOAD_TYPE: u8 = 111;
pub const AUDIO_SAMPLE_RATE: u32 = SAMPLE_RATE;
pub const AUDIO_FRAME_SAMPLES: usize = FRAME_20MS;

const DEFAULT_STUN_SERVERS: &[&str] = &["stun:stun.l.google.com:19302"];
const ICE_GATHER_TIMEOUT: Duration = Duration::from_millis(750);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const MEDIA_TICK_INTERVAL: Duration = Duration::from_millis(20);
const MAX_UDP_PACKET: usize = 2048;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Configuration for a local [`VoiceSession`].
#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub stun_servers: Vec<String>,
    pub ice_gather_timeout: Duration,
    pub enable_processing: bool,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            stun_servers: DEFAULT_STUN_SERVERS
                .iter()
                .map(|url| (*url).to_string())
                .collect(),
            ice_gather_timeout: ICE_GATHER_TIMEOUT,
            enable_processing: true,
        }
    }
}

/// Pluggable mono 48 kHz `f32` audio I/O backend.
pub trait AudioBackend: Send {
    /// Fill `out` with the next capture frame. Returns `Ok(false)` when no new
    /// samples are ready yet.
    fn read_capture(&mut self, out: &mut [f32]) -> Result<bool, MediaError>;

    /// Queue decoded playback samples for the speaker.
    fn write_playback(&mut self, samples: &[f32]) -> Result<(), MediaError>;
}

/// No-op audio backend used on non-Windows targets or when OS devices are
/// unavailable.
#[derive(Debug, Default)]
pub struct NullAudioBackend;

impl AudioBackend for NullAudioBackend {
    fn read_capture(&mut self, _out: &mut [f32]) -> Result<bool, MediaError> {
        Ok(false)
    }

    fn write_playback(&mut self, _samples: &[f32]) -> Result<(), MediaError> {
        Ok(())
    }
}

/// In-memory loopback audio backend for unit and component tests.
#[derive(Debug, Clone, Default)]
pub struct LoopbackAudioBackend {
    capture: Arc<Mutex<VecDeque<f32>>>,
    playback: Arc<Mutex<Vec<f32>>>,
}

impl LoopbackAudioBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_capture_samples(&self, samples: &[f32]) {
        let mut queue = self.capture.lock().expect("loopback capture lock poisoned");
        queue.extend(samples.iter().copied());
    }

    pub fn take_playback_samples(&self) -> Vec<f32> {
        let mut out = self
            .playback
            .lock()
            .expect("loopback playback lock poisoned");
        std::mem::take(&mut *out)
    }
}

impl AudioBackend for LoopbackAudioBackend {
    fn read_capture(&mut self, out: &mut [f32]) -> Result<bool, MediaError> {
        let mut queue = self.capture.lock().expect("loopback capture lock poisoned");
        if queue.len() < out.len() {
            return Ok(false);
        }
        for sample in out.iter_mut() {
            *sample = queue.pop_front().unwrap_or(0.0);
        }
        Ok(true)
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        let mut out = self
            .playback
            .lock()
            .expect("loopback playback lock poisoned");
        out.extend_from_slice(samples);
        Ok(())
    }
}

#[cfg(windows)]
struct WasapiAudioBackend {
    mic: rtci_audio::audio_io::Microphone,
    speaker: rtci_audio::audio_io::Speaker,
    pending: VecDeque<f32>,
    scratch: Vec<f32>,
}

#[cfg(windows)]
impl WasapiAudioBackend {
    fn open() -> Result<Self> {
        let mic = rtci_audio::audio_io::Microphone::open(None)
            .context("failed to open default WASAPI microphone")?;
        let speaker = rtci_audio::audio_io::Speaker::open(None)
            .context("failed to open default WASAPI speaker")?;
        Ok(Self {
            mic,
            speaker,
            pending: VecDeque::new(),
            scratch: Vec::new(),
        })
    }
}

#[cfg(windows)]
impl AudioBackend for WasapiAudioBackend {
    fn read_capture(&mut self, out: &mut [f32]) -> Result<bool, MediaError> {
        use rtci_audio::AudioSource;
        self.scratch.clear();
        AudioSource::read(&mut self.mic, &mut self.scratch)?;
        self.pending.extend(self.scratch.drain(..));
        if self.pending.len() < out.len() {
            return Ok(false);
        }
        for sample in out.iter_mut() {
            *sample = self.pending.pop_front().unwrap_or(0.0);
        }
        Ok(true)
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<(), MediaError> {
        use rtci_audio::AudioSink;
        AudioSink::write(&mut self.speaker, samples)
    }
}

fn open_default_audio_backend() -> Box<dyn AudioBackend> {
    #[cfg(windows)]
    {
        match WasapiAudioBackend::open() {
            Ok(backend) => return Box::new(backend),
            Err(_) => {
                logger::info("Agent voice audio backend unavailable; using silent fallback");
            }
        }
    }
    Box::new(NullAudioBackend)
}

enum SessionCommand {
    ApplyAnswer {
        sdp_answer: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

/// Active local WebRTC voice session.
pub struct VoiceSession {
    sdp_offer: String,
    command_tx: Option<tokio_mpsc::UnboundedSender<SessionCommand>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl VoiceSession {
    /// Bind a local UDP socket, gather ICE host/srflx candidates, and create an
    /// Opus `sendrecv` SDP offer using the platform default audio backend.
    pub async fn start() -> Result<Self> {
        Self::start_with_options(VoiceConfig::default(), open_default_audio_backend()).await
    }

    /// Start a voice session with explicit configuration and audio backend.
    pub async fn start_with_options(
        config: VoiceConfig,
        backend: Box<dyn AudioBackend>,
    ) -> Result<Self> {
        let local_ip = select_local_ipv4();
        let socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))
            .await
            .context("failed to bind local WebRTC UDP socket")?;
        let local_addr = socket
            .local_addr()
            .context("failed to read bound WebRTC UDP socket address")?;

        let (mut pc, sender_id, ssrc) = build_peer_connection(&config)?;
        let now = Instant::now();
        let offer = pc
            .create_offer(None)
            .context("failed to create SDP offer")?;
        pc.set_local_description(now, offer)
            .context("failed to set local SDP offer")?;

        add_host_candidate(&mut pc, local_addr)?;
        if let Some((srflx_addr, stun_url)) =
            gather_srflx_candidate(&socket, &config.stun_servers, config.ice_gather_timeout).await
            && let Err(err) = add_srflx_candidate(&mut pc, local_addr, srflx_addr, &stun_url)
        {
            logger::info(format!("Agent voice srflx candidate ignored: {err}"));
        }

        let sdp_offer = pc
            .local_description()
            .map(|desc| desc.sdp)
            .context("missing local SDP description after gathering")?;

        let processor = if config.enable_processing {
            new_processor(ProcessingConfig::CALL)
        } else {
            new_processor(ProcessingConfig::OFF)
        };
        let audio_sender = AudioSender::new(sender_id, ssrc, OPUS_PAYLOAD_TYPE);
        let encoder = OpusEncoder::new().context("failed to initialize Opus encoder")?;
        let decoder = OpusDecoder::new().context("failed to initialize Opus decoder")?;

        let (command_tx, command_rx) = tokio_mpsc::unbounded_channel();
        let task = tokio::spawn(run_media_loop(
            socket,
            local_addr,
            pc,
            audio_sender,
            encoder,
            decoder,
            processor,
            backend,
            command_rx,
        ));

        logger::info("Agent voice session started");
        Ok(Self {
            sdp_offer,
            command_tx: Some(command_tx),
            task: Some(task),
        })
    }

    pub fn sdp_offer(&self) -> &str {
        &self.sdp_offer
    }

    pub async fn apply_answer(&mut self, sdp_answer: &str) -> Result<()> {
        let Some(tx) = &self.command_tx else {
            return Err(anyhow!("voice session is already stopped"));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(SessionCommand::ApplyAnswer {
            sdp_answer: sdp_answer.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("voice media loop exited before applying answer"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("voice media loop dropped answer acknowledgement"))?
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.command_tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(SessionCommand::Stop { reply: reply_tx }).is_ok() {
                let _ = tokio::time::timeout(STOP_TIMEOUT, reply_rx).await;
            }
        }
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(STOP_TIMEOUT, &mut task).await.is_err()
        {
            task.abort();
            let _ = task.await;
        }
        logger::info("Agent voice session stopped");
    }
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        if let Some(tx) = self.command_tx.take() {
            let (reply_tx, _reply_rx) = oneshot::channel();
            let _ = tx.send(SessionCommand::Stop { reply: reply_tx });
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: AUDIO_SAMPLE_RATE,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: Vec::new(),
    }
}

fn build_peer_connection(
    config: &VoiceConfig,
) -> Result<(
    RTCPeerConnection,
    rtci::rtp_transceiver::RTCRtpSenderId,
    u32,
)> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(
            RTCRtpCodecParameters {
                rtp_codec: opus_codec(),
                payload_type: OPUS_PAYLOAD_TYPE,
            },
            RtpCodecKind::Audio,
        )
        .context("failed to register Opus codec")?;

    let registry = register_default_interceptors(Default::default(), &mut media_engine)
        .context("failed to register default WebRTC interceptors")?;

    let ice_servers = config
        .stun_servers
        .iter()
        .map(|url| RTCIceServer {
            urls: vec![url.clone()],
            ..Default::default()
        })
        .collect();
    let rtc_config = RTCConfigurationBuilder::new()
        .with_ice_servers(ice_servers)
        .build();

    let mut pc = RTCPeerConnectionBuilder::new()
        .with_configuration(rtc_config)
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build(Instant::now())
        .context("failed to build WebRTC peer connection")?;

    let ssrc = generate_ssrc();
    let track = MediaStreamTrack::new(
        "ashe-worker-audio".to_string(),
        "microphone".to_string(),
        "microphone".to_string(),
        RtpCodecKind::Audio,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: opus_codec(),
            ..Default::default()
        }],
    );
    let sender_id = pc
        .add_track(track)
        .context("failed to add local audio track")?;
    Ok((pc, sender_id, ssrc))
}

fn generate_ssrc() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    let value = hasher.finish() as u32;
    if value == 0 { 1 } else { value }
}

fn select_local_ipv4() -> IpAddr {
    if let Ok(probe) = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && probe.connect("1.1.1.1:80").is_ok()
        && let Ok(addr) = probe.local_addr()
        && !addr.ip().is_unspecified()
    {
        return addr.ip();
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn add_host_candidate(pc: &mut RTCPeerConnection, local_addr: SocketAddr) -> Result<()> {
    let candidate = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: local_addr.ip().to_string(),
            port: local_addr.port(),
            component: 1,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()
    .context("failed to build host ICE candidate")?;
    let init = RTCIceCandidate::from(&candidate)
        .to_json()
        .context("failed to serialize host ICE candidate")?;
    pc.add_local_candidate(init)
        .context("failed to add host ICE candidate")
}

fn add_srflx_candidate(
    pc: &mut RTCPeerConnection,
    base_addr: SocketAddr,
    srflx_addr: SocketAddr,
    stun_url: &str,
) -> Result<()> {
    let candidate = CandidateServerReflexiveConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: srflx_addr.ip().to_string(),
            port: srflx_addr.port(),
            component: 1,
            ..Default::default()
        },
        rel_addr: base_addr.ip().to_string(),
        rel_port: base_addr.port(),
        url: Some(stun_url.to_string()),
    }
    .new_candidate_server_reflexive()
    .context("failed to build srflx ICE candidate")?;
    let init = RTCIceCandidate::from(&candidate)
        .to_json()
        .context("failed to serialize srflx ICE candidate")?;
    pc.add_local_candidate(init)
        .context("failed to add srflx ICE candidate")
}

async fn gather_srflx_candidate(
    socket: &UdpSocket,
    stun_servers: &[String],
    timeout: Duration,
) -> Option<(SocketAddr, String)> {
    let deadline = tokio::time::Instant::now() + timeout;
    for url in stun_servers {
        let Some(host_port) = url
            .strip_prefix("stun:")
            .or_else(|| url.strip_prefix("stun://"))
        else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let Ok(Ok(mut addrs)) =
            tokio::time::timeout(remaining, tokio::net::lookup_host(host_port)).await
        else {
            continue;
        };
        let Some(server_addr) = addrs.find(SocketAddr::is_ipv4) else {
            continue;
        };
        let tx_id = stun_transaction_id();
        let request = build_stun_binding_request(tx_id);
        if socket.send_to(&request, server_addr).await.is_err() {
            continue;
        }
        let mut buf = [0u8; 512];
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if let Ok(Ok((len, _))) = tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await
            && let Some(mapped) = parse_stun_binding_response(&buf[..len], tx_id)
        {
            return Some((mapped, url.clone()));
        }
    }
    None
}

fn stun_transaction_id() -> [u8; 12] {
    let mut id = [0u8; 12];
    id[..4].copy_from_slice(&generate_ssrc().to_be_bytes());
    id[4..8].copy_from_slice(&generate_ssrc().to_be_bytes());
    id[8..12].copy_from_slice(&generate_ssrc().to_be_bytes());
    id
}

fn build_stun_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    pkt
}

fn parse_stun_binding_response(packet: &[u8], expected_tx_id: [u8; 12]) -> Option<SocketAddr> {
    if packet.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_RESPONSE
        || cookie != STUN_MAGIC_COOKIE
        || packet[8..20] != expected_tx_id
        || packet.len() < 20 + msg_len
    {
        return None;
    }
    let mut offset = 20;
    let end = 20 + msg_len;
    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            return None;
        }
        if attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS && attr_len >= 8 && packet[offset + 1] == 0x01
        {
            let port = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]])
                ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let raw_ip = u32::from_be_bytes([
                packet[offset + 4],
                packet[offset + 5],
                packet[offset + 6],
                packet[offset + 7],
            ]);
            let ip = Ipv4Addr::from(raw_ip ^ STUN_MAGIC_COOKIE);
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        offset += (attr_len + 3) & !3;
    }
    None
}

fn extract_opus_fmtp(sdp: &str) -> Option<&str> {
    for line in sdp.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("a=fmtp:")
            && let Some((pt, params)) = rest.split_once(' ')
            && pt.trim() == OPUS_PAYLOAD_TYPE.to_string()
        {
            return Some(params.trim());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn run_media_loop(
    socket: UdpSocket,
    local_addr: SocketAddr,
    mut pc: RTCPeerConnection,
    mut audio_sender: AudioSender,
    mut encoder: OpusEncoder,
    mut decoder: OpusDecoder,
    mut processor: Box<dyn AudioProcessor>,
    mut backend: Box<dyn AudioBackend>,
    mut command_rx: tokio_mpsc::UnboundedReceiver<SessionCommand>,
) {
    let mut answer_applied = false;
    let mut recv_buf = vec![0u8; MAX_UDP_PACKET];
    let mut capture_buf = vec![0.0f32; AUDIO_FRAME_SAMPLES];
    let mut media_tick = tokio::time::interval(MEDIA_TICK_INTERVAL);
    media_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let now = Instant::now();
        while let Some(msg) = pc.poll_write() {
            let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
        }
        let mut failed = false;
        while let Some(event) = pc.poll_event() {
            if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) = event
                && state == RTCPeerConnectionState::Failed
            {
                logger::info("Agent voice peer connection failed");
                failed = true;
            }
        }
        if failed {
            let _ = pc.close();
            while let Some(msg) = pc.poll_write() {
                let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
            }
            break;
        }
        while let Some(message) = pc.poll_read() {
            if let RTCMessage::RtpPacket(_, packet) = message.message
                && let Ok(decoded) = decoder.decode(&packet.payload)
            {
                for chunk in decoded.as_chunks::<FRAME_10MS>().0 {
                    processor.process_render(chunk);
                }
                let _ = backend.write_playback(decoded);
            }
        }

        let sleep_duration = pc
            .poll_timeout()
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(Duration::from_millis(50))
            .max(Duration::from_millis(1));

        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(SessionCommand::ApplyAnswer { sdp_answer, reply }) => {
                        let result = RTCSessionDescription::answer(sdp_answer.clone())
                            .context("failed to parse remote SDP answer")
                            .and_then(|desc| {
                                pc.set_remote_description(Instant::now(), desc)
                                    .context("failed to apply remote SDP answer")
                            });
                        if result.is_ok() {
                            if let Some(fmtp) = extract_opus_fmtp(&sdp_answer) {
                                encoder.apply_limits(OpusSendLimits::from_fmtp(fmtp));
                            }
                            answer_applied = true;
                        }
                        let _ = reply.send(result);
                    }
                    Some(SessionCommand::Stop { reply }) => {
                        let _ = pc.close();
                        while let Some(msg) = pc.poll_write() {
                            let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
                        }
                        let _ = reply.send(());
                        break;
                    }
                    None => {
                        let _ = pc.close();
                        while let Some(msg) = pc.poll_write() {
                            let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
                        }
                        break;
                    }
                }
            }
            incoming = socket.recv_from(&mut recv_buf) => {
                if let Ok((len, peer_addr)) = incoming {
                    let tagged = TaggedBytesMut {
                        now: Instant::now(),
                        transport: TransportContext {
                            local_addr,
                            peer_addr,
                            ecn: None,
                            transport_protocol: TransportProtocol::UDP,
                        },
                        message: BytesMut::from(&recv_buf[..len]),
                    };
                    let _ = pc.handle_read(tagged);
                }
            }
            _ = media_tick.tick(), if answer_applied => {
                if matches!(backend.read_capture(&mut capture_buf), Ok(true)) {
                    for chunk in capture_buf.as_chunks_mut::<FRAME_10MS>().0 {
                        processor.process_capture(chunk);
                    }
                    if let Ok(encoded) = encoder.encode(&capture_buf) {
                        let _ = audio_sender.send_frame(
                            &mut pc,
                            Instant::now(),
                            Bytes::copy_from_slice(encoded),
                            AUDIO_FRAME_SAMPLES as u32,
                            Some(&capture_buf),
                        );
                    }
                }
            }
            _ = tokio::time::sleep(sleep_duration) => {
                let _ = pc.handle_timeout(Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod unit {
    use super::{
        AUDIO_FRAME_SAMPLES, LoopbackAudioBackend, VoiceConfig, VoiceSession,
        build_stun_binding_request, parse_stun_binding_response,
    };
    use rtci_audio::opus::{OpusDecoder, OpusEncoder};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::Duration;

    #[test]
    fn stun_binding_response_decodes_xor_mapped_address() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let _req = build_stun_binding_request(tx_id);
        let ip = Ipv4Addr::new(203, 0, 113, 42);
        let port: u16 = 54321;
        let cookie: u32 = 0x2112_A442;

        let mut resp = vec![0u8; 32];
        resp[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
        resp[2..4].copy_from_slice(&12u16.to_be_bytes());
        resp[4..8].copy_from_slice(&cookie.to_be_bytes());
        resp[8..20].copy_from_slice(&tx_id);
        resp[20..22].copy_from_slice(&0x0020u16.to_be_bytes());
        resp[22..24].copy_from_slice(&8u16.to_be_bytes());
        resp[25] = 0x01;
        let xport = port ^ ((cookie >> 16) as u16);
        resp[26..28].copy_from_slice(&xport.to_be_bytes());
        let xip = u32::from(ip) ^ cookie;
        resp[28..32].copy_from_slice(&xip.to_be_bytes());

        assert_eq!(
            parse_stun_binding_response(&resp, tx_id),
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        );
    }

    #[test]
    fn opus_round_trip_encodes_and_decodes_20ms_frame() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let input: Vec<f32> = (0..AUDIO_FRAME_SAMPLES)
            .map(|i| (i as f32 * 0.05).sin() * 0.25)
            .collect();
        let packet = encoder.encode(&input).unwrap().to_vec();
        assert!(!packet.is_empty());
        let output = decoder.decode(&packet).unwrap();
        assert_eq!(output.len(), AUDIO_FRAME_SAMPLES);
    }

    #[test]
    fn voice_session_creates_opus_offer_and_stops_cleanly() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let backend = LoopbackAudioBackend::new();
            let config = VoiceConfig {
                stun_servers: Vec::new(),
                ice_gather_timeout: Duration::from_millis(50),
                enable_processing: true,
            };
            let mut session = VoiceSession::start_with_options(config, Box::new(backend))
                .await
                .unwrap();
            let sdp = session.sdp_offer();
            assert!(sdp.contains("m=audio"), "offer missing m=audio:\n{sdp}");
            assert!(
                sdp.to_ascii_lowercase().contains("opus/48000"),
                "offer missing opus/48000:\n{sdp}"
            );
            assert!(
                sdp.contains("a=candidate:"),
                "offer missing host candidate:\n{sdp}"
            );
            session.stop().await;
            session.stop().await;
        });
    }
}
