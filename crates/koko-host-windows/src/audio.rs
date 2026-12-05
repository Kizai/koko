//! The platform-neutral half of Windows system sound: the `audioFormat` record the macOS and
//! Windows controllers decode, and pacing by the controller's receipt acknowledgements.
use std::time::{Duration, Instant};

/// Sampling frequencies indexed as in ISO/IEC 14496-3 `samplingFrequencyIndex`.
const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// The `audioFormat` (type 5) payload for AAC-LC: format ID `aac `, sample rate, channels and
/// frames per packet, then the magic cookie. The cookie is the MPEG-4 ES descriptor that
/// Apple's encoder produces, which CoreAudio on the macOS controller requires and the Windows
/// controller also reads. Returns `None` for a rate or channel count AAC cannot describe.
pub fn aac_lc_format(
    sample_rate: u32,
    channels: u16,
    frames: u32,
    bitrate: u32,
) -> Option<Vec<u8>> {
    let rate_index = SAMPLE_RATES.iter().position(|&rate| rate == sample_rate)? as u16;
    if !(1..=7).contains(&channels) {
        return None;
    }
    // AudioSpecificConfig: object type 2 (AAC-LC, 5 bits), frequency index (4 bits), channel
    // configuration (4 bits), then three zero GASpecificConfig flags.
    let config = ((2 << 11) | (rate_index << 7) | (channels << 3)).to_be_bytes();
    let mut decoder = vec![
        0x40, // objectTypeIndication: MPEG-4 audio
        0x15, // streamType audio (5) << 2, upStream 0, reserved 1
    ];
    // bufferSizeDB (24 bits): the largest AAC-LC access unit, 6144 bits per channel.
    decoder.extend_from_slice(&(768 * u32::from(channels)).to_be_bytes()[1..]);
    decoder.extend_from_slice(&bitrate.to_be_bytes()); // maxBitrate
    decoder.extend_from_slice(&bitrate.to_be_bytes()); // avgBitrate
    descriptor(&mut decoder, 0x05, &config); // DecoderSpecificInfo
    let mut stream = vec![0, 0, 0]; // ES_ID 0, no dependency, URL or OCR stream
    descriptor(&mut stream, 0x04, &decoder); // DecoderConfigDescriptor
    descriptor(&mut stream, 0x06, &[0x02]); // SLConfigDescriptor, predefined for MP4
    let mut format = Vec::with_capacity(64);
    format.extend_from_slice(b"aac ");
    format.extend_from_slice(&sample_rate.to_be_bytes());
    format.extend_from_slice(&channels.to_be_bytes());
    format.extend_from_slice(&frames.to_be_bytes());
    descriptor(&mut format, 0x03, &stream); // ES_Descriptor
    Some(format)
}

/// Appends an MPEG-4 descriptor with the four-byte length encoding Apple's encoder writes.
fn descriptor(output: &mut Vec<u8>, tag: u8, body: &[u8]) {
    let length = body.len() as u32;
    output.push(tag);
    output.extend_from_slice(&[
        0x80 | (length >> 21) as u8 & 0x7f,
        0x80 | (length >> 14) as u8 & 0x7f,
        0x80 | (length >> 7) as u8 & 0x7f,
        length as u8 & 0x7f,
    ]);
    output.extend_from_slice(body);
}

/// Paces sound for a controller that acknowledges what it receives. Acknowledgements ride a
/// reliable stream that can stall behind one lost packet, so a late one never holds sound back:
/// the daemon's datagram queue already drops sound that goes stale. Only a controller that has
/// acknowledged nothing for [`SILENT_LINK`] is treated as gone and sent an occasional probe,
/// so that a link which comes back can acknowledge again. The macOS host's `AudioFlow` does
/// the same; it also steps its AAC-ELD bitrate, which the Windows encoder cannot change
/// without restarting and audibly glitching.
pub struct AudioPacing {
    started: Instant,
    last_ack: Option<Instant>,
    last_probe: Option<Instant>,
}

pub const SILENT_LINK: Duration = Duration::from_millis(1500);
const PROBE_INTERVAL: Duration = Duration::from_millis(120);

impl AudioPacing {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_ack: None,
            last_probe: None,
        }
    }

    pub fn acknowledged(&mut self, now: Instant) {
        self.last_ack = Some(now);
    }

    /// Whether to send the next access unit.
    pub fn admit(&mut self, now: Instant) -> bool {
        if now.duration_since(self.last_ack.unwrap_or(self.started)) < SILENT_LINK {
            return true;
        }
        if self
            .last_probe
            .is_some_and(|probe| now.duration_since(probe) < PROBE_INTERVAL)
        {
            return false;
        }
        self.last_probe = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_48k_stereo_aac_lc_like_apples_encoder() {
        let format = aac_lc_format(48_000, 2, 1024, 128_000).unwrap();
        assert_eq!(&format[..14], b"aac \0\0\xbb\x80\0\x02\0\0\x04\0");
        let cookie = &format[14..];
        assert_eq!(cookie.len(), 39);
        assert_eq!(&cookie[..8], [0x03, 0x80, 0x80, 0x80, 34, 0, 0, 0]);
        assert_eq!(&cookie[8..15], [0x04, 0x80, 0x80, 0x80, 20, 0x40, 0x15]);
        assert_eq!(&cookie[15..18], [0, 0x06, 0]);
        assert_eq!(&cookie[18..26], [0, 1, 0xf4, 0, 0, 1, 0xf4, 0]);
        // AudioSpecificConfig 0x1190: AAC-LC, 48 kHz, two channels.
        assert_eq!(&cookie[26..33], [0x05, 0x80, 0x80, 0x80, 2, 0x11, 0x90]);
        assert_eq!(&cookie[33..], [0x06, 0x80, 0x80, 0x80, 1, 0x02]);
        assert_eq!(
            aac_lc_format(44_100, 1, 1024, 96_000).unwrap()[45..47],
            [0x12, 0x08]
        );
        assert_eq!(aac_lc_format(45_000, 2, 1024, 128_000), None);
        assert_eq!(aac_lc_format(48_000, 0, 1024, 128_000), None);
    }

    /// Mirrors `audio_config` in apps/koko-windows/AudioPlayer.cpp, which hands the
    /// AudioSpecificConfig it finds to the FDK decoder.
    fn windows_controller_config(mut cookie: &[u8]) -> Option<&[u8]> {
        while let Some(&tag) = cookie.first().filter(|tag| matches!(tag, 3..=5)) {
            cookie = &cookie[1..];
            let mut length = 0;
            loop {
                let (&byte, rest) = cookie.split_first()?;
                cookie = rest;
                length = (length << 7) | usize::from(byte & 0x7f);
                if byte & 0x80 == 0 {
                    break;
                }
            }
            cookie = cookie.get(..length)?;
            if tag == 5 {
                break;
            }
            cookie = cookie.get(if tag == 3 { 3 } else { 13 }..)?;
        }
        Some(cookie).filter(|config| config.len() >= 2)
    }

    #[test]
    fn windows_controller_finds_the_audio_specific_config() {
        let format = aac_lc_format(48_000, 2, 1024, 128_000).unwrap();
        assert_eq!(
            windows_controller_config(&format[14..]),
            Some(&[0x11, 0x90][..])
        );
    }

    #[test]
    fn sends_freely_while_acknowledged_and_probes_a_silent_link() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pacing = AudioPacing::new(start);
        assert!(pacing.admit(at(0)));
        assert!(pacing.admit(at(1_400)));
        pacing.acknowledged(at(1_400));
        assert!(pacing.admit(at(2_800)));
        // Nothing acknowledged for 1.5 s: one access unit every 120 ms.
        assert!(pacing.admit(at(2_900)));
        assert!(!pacing.admit(at(2_921)));
        assert!(!pacing.admit(at(3_019)));
        assert!(pacing.admit(at(3_020)));
        pacing.acknowledged(at(3_100));
        assert!(pacing.admit(at(3_101)));
        assert!(pacing.admit(at(3_122)));
    }
}
