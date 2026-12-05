//! System sound for one controller: WASAPI loopback, AAC-LC, and the same records as the macOS
//! host (see "音视频记录" in docs/architecture.md). The daemon turns them into QUIC datagrams.
use super::media::{self, Feedback, Records, record};
use koko_capture::windows::{AacEncoder, CHANNELS, CaptureThread, FRAMES_PER_PACKET, SAMPLE_RATE};
use koko_host_windows::audio::{AudioPacing, aac_lc_format};
use koko_proto::{RemoteReply, VIDEO_STREAM_INFO};
use std::{
    error::Error,
    io,
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

const AUDIO_FORMAT: u8 = 5;
const AUDIO_FRAME: u8 = 6;
/// The Windows encoder offers 96 to 192 kbps; 128 kbps is also the macOS host's AAC-LC ceiling.
const BITRATE: u32 = 128_000;
/// The loopback endpoint delivers about every 10 ms.
const POLL: Duration = Duration::from_millis(5);
/// How often to check whether the user switched the default output device.
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// How often an `audioPTSUs` record re-anchors the daemon's datagram timestamps.
const CLOCK_INTERVAL_US: i64 = 500_000;

pub(super) fn start(pipe: &str, timestamps: bool, feedback: bool) -> io::Result<()> {
    // Room for a moment of pipe congestion; the loopback buffer itself holds 100 ms.
    media::serve(
        pipe,
        "koko-audio",
        16,
        "audio_capture_failed",
        move |state, send| stream(timestamps, feedback, state, send),
    )
}

/// Reads, or sets and reads, the system output volume. It runs on a short-lived thread of its
/// own: the desktop worker would turn a concurrent display request into `capture_busy`, and a
/// stuck audio service must not hold the console loop for more than a moment.
pub(super) fn volume(level: Option<u8>) -> RemoteReply {
    let (done, result) = mpsc::channel();
    let started = thread::Builder::new()
        .name("koko-volume".into())
        .spawn(move || {
            let _ = done.send(CaptureThread::new().and_then(|thread| thread.audio_volume(level)));
        });
    match started.map(|_| result.recv_timeout(Duration::from_millis(500))) {
        Ok(Ok(Ok((level, muted)))) => RemoteReply::AudioVolume { level, muted },
        Ok(Ok(Err(error))) => {
            eprintln!("System volume unavailable: {error}");
            RemoteReply::error("audio_unavailable")
        }
        _ => RemoteReply::error("audio_unavailable"),
    }
}

fn stream(
    timestamps: bool,
    feedback: bool,
    state: &Feedback,
    send: &Records,
) -> Result<(), Box<dyn Error>> {
    let capture = CaptureThread::new()?;
    let mut source = capture.system_audio()?;
    let mut encoder = AacEncoder::new(BITRATE)?;
    let format = aac_lc_format(SAMPLE_RATE, CHANNELS, FRAMES_PER_PACKET, BITRATE)
        .ok_or("unsupported audio format")?;
    if feedback && !record(send, VIDEO_STREAM_INFO, br#"{"audioFeedback":true}"#) {
        return Ok(());
    }
    if !record(send, AUDIO_FORMAT, &format) {
        return Ok(());
    }
    let mut pacing = AudioPacing::new(Instant::now());
    let mut acknowledged = 0;
    let mut sequence = 0u32;
    let mut next_clock = i64::MIN;
    let mut samples = Vec::new();
    let mut device_checked = Instant::now();
    while !state.closed.load(Ordering::Relaxed) {
        if device_checked.elapsed() >= DEVICE_CHECK {
            device_checked = Instant::now();
            if !source.is_default_device()? {
                // The encoder keeps running, so the controller hears the new device seamlessly.
                drop(source);
                source = capture.system_audio()?;
            }
        }
        let Some(time) = source.read(&mut samples)? else {
            thread::sleep(POLL);
            continue;
        };
        let units = encoder.encode(&samples, time)?;
        samples.clear();
        let now = Instant::now();
        let received = state.received.load(Ordering::Relaxed);
        if received != acknowledged {
            acknowledged = received;
            pacing.acknowledged(now);
        }
        for (time, unit) in units {
            if unit.is_empty() {
                continue;
            }
            // A unit held back still uses its sequence number, so the controller sees the gap.
            let number = sequence;
            sequence = sequence.wrapping_add(1);
            if feedback && !pacing.admit(now) {
                next_clock = i64::MIN;
                continue;
            }
            if let Some(pts) = time.map(|time| time / 10)
                && timestamps
                && pts >= next_clock
            {
                let info = serde_json::to_vec(&serde_json::json!({ "audioPTSUs": pts }))?;
                if !record(send, VIDEO_STREAM_INFO, &info) {
                    return Ok(());
                }
                next_clock = pts + CLOCK_INTERVAL_US;
            }
            let mut payload = Vec::with_capacity(4 + unit.len());
            payload.extend_from_slice(&number.to_be_bytes());
            payload.extend_from_slice(&unit);
            if !record(send, AUDIO_FRAME, &payload) {
                return Ok(());
            }
        }
    }
    Ok(())
}
