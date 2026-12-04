use koko_capture::windows::{CaptureThread, VideoCapture, VideoCodec, VideoOptions};
use koko_proto::{
    FEEDBACK_ACK, FEEDBACK_KEY_FRAME, MAX_VIDEO_PACKET, VIDEO_ERROR, VIDEO_FRAME_KEY,
    VIDEO_SEQUENCED_FRAME, VIDEO_STREAM_INFO, feedback_length,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::ClientOptions,
    sync::mpsc,
};

struct Feedback {
    closed: AtomicBool,
    key: AtomicBool,
    received: AtomicU32,
}

pub(super) fn start(pipe: &str, options: VideoOptions, acknowledged: bool) -> io::Result<()> {
    let channel = ClientOptions::new().open(pipe)?;
    let (mut input, mut output) = tokio::io::split(channel);
    let (send, mut receive) = mpsc::channel::<Vec<u8>>(2);
    let state = Arc::new(Feedback {
        closed: AtomicBool::new(false),
        key: AtomicBool::new(false),
        received: AtomicU32::new(0),
    });
    let worker_state = state.clone();
    thread::Builder::new()
        .name("koko-video".into())
        .spawn(move || {
            if let Err(error) = encode(options, acknowledged, &worker_state, &send)
                && !worker_state.closed.load(Ordering::Relaxed)
            {
                eprintln!("Windows video failed: {error}");
                let _ = record(&send, VIDEO_ERROR, b"video_capture_failed");
            }
        })?;
    tokio::spawn(async move {
        let write = async {
            while let Some(packet) = receive.recv().await {
                if output.write_all(&packet).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! { () = write => {}, () = read_feedback(&mut input, &state) => {} }
        state.closed.store(true, Ordering::Relaxed);
    });
    Ok(())
}

async fn read_feedback(input: &mut (impl AsyncRead + Unpin), state: &Feedback) {
    let mut header = [0; 5];
    while input.read_exact(&mut header).await.is_ok() {
        let length = u32::from_be_bytes(header[..4].try_into().unwrap());
        if feedback_length(header[4]) != Some(length) {
            break;
        }
        match header[4] {
            FEEDBACK_ACK => match input.read_u32().await {
                Ok(sequence) => state
                    .received
                    .store(sequence.wrapping_add(1), Ordering::Relaxed),
                Err(_) => break,
            },
            FEEDBACK_KEY_FRAME => state.key.store(true, Ordering::Relaxed),
            _ => break,
        }
    }
}

fn encode(
    options: VideoOptions,
    acknowledged: bool,
    state: &Feedback,
    send: &mpsc::Sender<Vec<u8>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let capture = CaptureThread::new()?;
    let mut video = capture
        .video(options)
        .map_err(|error| format!("capture setup: {error:?}"))?;
    if acknowledged && !record(send, VIDEO_STREAM_INFO, &stream_info(&video)?) {
        return Ok(());
    }
    let mut hardware = video.is_hardware();
    let mut format = Format::new(video.codec());
    let header = video.header()?;
    if let Some(payload) = format.update(&annex_b(&header))
        && !record(send, format.record_kind(), &payload)
    {
        return Ok(());
    }
    let mut sequence = 0u32;
    while !state.closed.load(Ordering::Relaxed) {
        // A stalled receiver must not accumulate encoded frames over the network.
        if acknowledged && sequence.wrapping_sub(state.received.load(Ordering::Relaxed)) >= 8 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        let force = state.key.swap(false, Ordering::Relaxed);
        let access_units = video.next(force)?;
        if hardware != video.is_hardware() {
            hardware = video.is_hardware();
            if acknowledged && !record(send, VIDEO_STREAM_INFO, &stream_info(&video)?) {
                return Ok(());
            }
            format = Format::new(video.codec());
            if let Some(header) = format.update(&annex_b(&video.header()?))
                && !record(send, format.record_kind(), &header)
            {
                return Ok(());
            }
        }
        for access_unit in access_units {
            let units = annex_b(&access_unit);
            if let Some(payload) = format.update(&units)
                && !record(send, format.record_kind(), &payload)
            {
                return Ok(());
            }
            if !format.ready() {
                continue;
            }
            let mut payload = Vec::with_capacity(access_unit.len() + 5);
            if acknowledged {
                payload.extend_from_slice(&sequence.to_be_bytes());
                payload.push(if units.iter().any(|unit| format.keyframe(unit)) {
                    VIDEO_FRAME_KEY
                } else {
                    0
                });
            }
            let start = payload.len();
            for unit in units
                .into_iter()
                .filter(|unit| format.parameter_slot(unit).is_none())
            {
                push_nal(&mut payload, unit);
            }
            if payload.len() == start {
                continue;
            }
            if !record(
                send,
                if acknowledged {
                    VIDEO_SEQUENCED_FRAME
                } else {
                    2
                },
                &payload,
            ) {
                return Ok(());
            }
            sequence = sequence.wrapping_add(1);
        }
    }
    Ok(())
}

fn stream_info(video: &VideoCapture) -> serde_json::Result<Vec<u8>> {
    let encoder = if video.is_hardware() {
        "hardware"
    } else {
        "software"
    };
    serde_json::to_vec(
        &serde_json::json!({"encoder": encoder, "capture": video.capture_method(), "bitrate": video.bitrate, "fps": video.fps, "cursorIncluded": video.cursor}),
    )
}

fn record(send: &mpsc::Sender<Vec<u8>>, kind: u8, payload: &[u8]) -> bool {
    let size = payload.len() + 1;
    if size > MAX_VIDEO_PACKET {
        return false;
    }
    let mut packet = Vec::with_capacity(4 + size);
    packet.extend_from_slice(&(size as u32).to_be_bytes());
    packet.push(kind);
    packet.extend_from_slice(payload);
    send.blocking_send(packet).is_ok()
}

fn annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut previous = None;
    for (index, start) in data.windows(3).enumerate() {
        if start != [0, 0, 1] {
            continue;
        }
        if let Some(offset) = previous {
            let end = if index > offset && data[index - 1] == 0 {
                index - 1
            } else {
                index
            };
            if offset < end {
                nals.push(&data[offset..end]);
            }
        }
        previous = Some(index + 3);
    }
    if let Some(offset) = previous
        && offset < data.len()
    {
        nals.push(&data[offset..]);
    }
    nals
}

fn push_nal(payload: &mut Vec<u8>, unit: &[u8]) {
    payload.extend_from_slice(&(unit.len() as u32).to_be_bytes());
    payload.extend_from_slice(unit);
}

struct Format {
    codec: VideoCodec,
    parameters: [Vec<u8>; 3],
}

impl Format {
    fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            parameters: Default::default(),
        }
    }

    fn record_kind(&self) -> u8 {
        match self.codec {
            VideoCodec::H264 => 1,
            VideoCodec::Hevc => 8,
        }
    }

    fn count(&self) -> usize {
        match self.codec {
            VideoCodec::H264 => 2,
            VideoCodec::Hevc => 3,
        }
    }

    fn parameter_slot(&self, unit: &[u8]) -> Option<usize> {
        match self.codec {
            VideoCodec::H264 => match unit[0] & 31 {
                kind @ 7..=8 => Some(usize::from(kind - 7)),
                _ => None,
            },
            VideoCodec::Hevc => match (unit[0] >> 1) & 63 {
                kind @ 32..=34 => Some(usize::from(kind - 32)),
                _ => None,
            },
        }
    }

    fn keyframe(&self, unit: &[u8]) -> bool {
        match self.codec {
            VideoCodec::H264 => unit[0] & 31 == 5,
            VideoCodec::Hevc => matches!((unit[0] >> 1) & 63, 16..=21),
        }
    }

    fn ready(&self) -> bool {
        self.parameters[..self.count()]
            .iter()
            .all(|parameter| !parameter.is_empty())
    }

    fn update(&mut self, units: &[&[u8]]) -> Option<Vec<u8>> {
        let mut changed = false;
        for unit in units {
            let Some(index) = self.parameter_slot(unit) else {
                continue;
            };
            let stored = &mut self.parameters[index];
            if stored.as_slice() != *unit {
                stored.clear();
                stored.extend_from_slice(unit);
                changed = true;
            }
        }
        if !changed || !self.ready() {
            return None;
        }
        let mut header = Vec::new();
        if self.codec == VideoCodec::Hevc {
            header.extend_from_slice(&(self.count() as u32).to_be_bytes());
        }
        for parameter in &self.parameters[..self.count()] {
            push_nal(&mut header, parameter);
        }
        Some(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_parameter_sets_from_picture_nals() {
        let bytes = [
            0, 0, 0, 1, 0x67, 0xc1, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 0x88,
        ];
        let nals = annex_b(&bytes);
        assert_eq!(nals, [&[0x67, 0xc1], &[0x68, 0xee], &[0x65, 0x88]]);
        let mut format = Format::new(VideoCodec::H264);
        assert_eq!(
            format.update(&nals),
            Some(vec![0, 0, 0, 2, 0x67, 0xc1, 0, 0, 0, 2, 0x68, 0xee])
        );
        assert_eq!(format.update(&nals), None);
    }

    #[test]
    fn formats_hevc_parameter_sets_for_the_mac_and_labels_irap() {
        let mut format = Format::new(VideoCodec::Hevc);
        assert_eq!(format.record_kind(), 8);
        assert_eq!(format.update(&[&[0x40, 1], &[0x42, 1]]), None);
        assert_eq!(
            format.update(&[&[0x44, 1]]),
            Some(vec![
                0, 0, 0, 3, 0, 0, 0, 2, 0x40, 1, 0, 0, 0, 2, 0x42, 1, 0, 0, 0, 2, 0x44, 1,
            ])
        );
        assert!(format.keyframe(&[0x2a, 1]));
        assert!(!format.keyframe(&[0x02, 1]));
    }
}
