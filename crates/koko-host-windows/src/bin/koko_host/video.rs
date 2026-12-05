use super::media::{self, Feedback, Records, record};
use koko_capture::windows::{CaptureThread, VideoCapture, VideoCodec, VideoOptions};
use koko_host_windows::video_flow::VideoFlow;
use koko_proto::{VIDEO_FRAME_KEY, VIDEO_SEQUENCED_FRAME, VIDEO_STREAM_INFO};
use std::{error::Error, io, sync::atomic::Ordering, time::Instant};

/// A frame record without a sequence number, for controllers without feedback.
const VIDEO_FRAME: u8 = 2;

pub(super) fn start(pipe: &str, options: VideoOptions) -> io::Result<()> {
    media::serve(
        pipe,
        "koko-video",
        2,
        "video_capture_failed",
        move |state, send| encode(options, state, send),
    )
}

fn encode(options: VideoOptions, state: &Feedback, send: &Records) -> Result<(), Box<dyn Error>> {
    let capture = CaptureThread::new()?;
    let mut video = capture
        .video(options)
        .map_err(|error| format!("capture setup: {error:?}"))?;
    // A controller with feedback acknowledges every frame, which paces the stream and sets its
    // bitrate (see "视频反馈与流控" in docs/architecture.md).
    let mut flow = options
        .feedback
        .then(|| VideoFlow::new(video.fps, video.bitrate, Instant::now()));
    if flow.is_some() && !record(send, VIDEO_STREAM_INFO, &stream_info(&video)?) {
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
    let mut bitrate_fixed = false;
    while !state.closed.load(Ordering::Relaxed) {
        if let Some(bitrate) = flow.as_mut().and_then(VideoFlow::take_bitrate_change) {
            if let Err(error) = video.set_bitrate(bitrate)
                && !std::mem::replace(&mut bitrate_fixed, true)
            {
                eprintln!("The video encoder keeps its bitrate: {error}");
            }
            // The controller's network panel shows the bitrate the host aims for.
            let info = serde_json::to_vec(&serde_json::json!({ "bitrate": bitrate }))?;
            if !record(send, VIDEO_STREAM_INFO, &info) {
                return Ok(());
            }
        }
        let key_request = state.key.swap(false, Ordering::Relaxed);
        let access_units = video.next(key_request, |fresh, encoding| {
            let Some(flow) = flow.as_mut() else {
                return true;
            };
            if let Some((sequence, arrived)) = state.take_ack() {
                flow.acknowledge(sequence, arrived);
            }
            flow.admits(Instant::now(), encoding as usize, fresh)
        })?;
        if hardware != video.is_hardware() {
            hardware = video.is_hardware();
            if let Some(flow) = flow.as_mut() {
                flow.restart(video.fps, video.bitrate);
                if !record(send, VIDEO_STREAM_INFO, &stream_info(&video)?) {
                    return Ok(());
                }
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
            // Room for the sequence number and key flag, filled in once the frame is complete.
            let header = if flow.is_some() { 5 } else { 0 };
            let mut payload = vec![0; header];
            payload.reserve(access_unit.len());
            for unit in units
                .iter()
                .filter(|unit| format.parameter_slot(unit).is_none())
            {
                push_nal(&mut payload, unit);
            }
            if payload.len() == header {
                continue;
            }
            let kind = if let Some(flow) = flow.as_mut() {
                payload[..4].copy_from_slice(&flow.send(Instant::now()).to_be_bytes());
                if units.iter().any(|unit| format.keyframe(unit)) {
                    payload[4] = VIDEO_FRAME_KEY;
                }
                VIDEO_SEQUENCED_FRAME
            } else {
                VIDEO_FRAME
            };
            if !record(send, kind, &payload) {
                return Ok(());
            }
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
