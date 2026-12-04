use super::{
    duplication, frame,
    video_encoder::{Encoder, Foundation, VideoCodec},
    video_pixels::VideoPixels,
};
use crate::image_geometry::scaled_size;
use std::time::{Duration, Instant};
use windows::{
    Graphics::Capture::Direct3D11CaptureFrame,
    Win32::{
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Gdi::HMONITOR,
        },
        System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess,
    },
    core::{Interface, Result},
};

#[derive(Clone, Copy)]
pub struct VideoOptions {
    pub display: u32,
    pub edge: u16,
    pub quality: u8,
    pub fps: u16,
    pub hevc: bool,
    pub cursor: bool,
}

pub struct VideoCapture {
    source: Source,
    pixels: VideoPixels,
    encoder: Encoder,
    codec: VideoCodec,
    _foundation: Foundation,
    nv12: Vec<u8>,
    size: (u32, u32),
    started: Instant,
    pacer: FramePacer,
    key_needed: bool,
    last_key_request: Instant,
    have_frame: bool,
    pub bitrate: u32,
    pub fps: u32,
    pub cursor: bool,
    quality: u8,
}

enum Source {
    Wgc(frame::Capture),
    Dxgi(duplication::Capture),
}

impl Source {
    fn open(monitor: HMONITOR, cursor: bool) -> Result<Self> {
        // Keep the measured default and allow reproducing the DXGI comparison.
        // DXGI can include a pointer already drawn into the acquired desktop.
        if cursor
            && std::env::var_os("KOKO_WINDOWS_VIDEO_CAPTURE").as_deref()
                == Some(std::ffi::OsStr::new("dxgi"))
        {
            return duplication::Capture::open(monitor).map(Self::Dxgi);
        }
        frame::Capture::new(monitor, cursor, true).map(Self::Wgc)
    }

    fn device(&self) -> &ID3D11Device {
        match self {
            Self::Wgc(source) => &source.device,
            Self::Dxgi(source) => &source.device,
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Wgc(source) => (source.width, source.height),
            Self::Dxgi(source) => source.size,
        }
    }

    fn next(&mut self, wait: Duration) -> Result<Option<DesktopFrame>> {
        match self {
            Self::Wgc(source) => Ok(source.next(wait)?.map(DesktopFrame::Wgc)),
            Self::Dxgi(source) => Ok(source.next(wait)?.map(DesktopFrame::Dxgi)),
        }
    }
}

enum DesktopFrame {
    Wgc(Direct3D11CaptureFrame),
    Dxgi(duplication::Frame),
}

impl DesktopFrame {
    fn timestamp(&self) -> Result<i64> {
        match self {
            Self::Wgc(frame) => Ok(frame.SystemRelativeTime()?.Duration),
            Self::Dxgi(frame) => Ok(frame.timestamp),
        }
    }

    fn texture(&self, desktop_size: (u32, u32)) -> Result<(ID3D11Texture2D, (u32, u32))> {
        match self {
            Self::Wgc(frame) => {
                let size = frame.ContentSize()?;
                let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                Ok((
                    unsafe { surface.GetInterface()? },
                    (size.Width as u32, size.Height as u32),
                ))
            }
            Self::Dxgi(frame) => Ok((frame.texture.clone(), desktop_size)),
        }
    }
}

impl Drop for DesktopFrame {
    fn drop(&mut self) {
        if let Self::Wgc(frame) = self {
            let _ = frame.Close();
        }
    }
}

struct FramePacer {
    period: i64,
    next: Option<i64>,
}

impl FramePacer {
    fn new(fps: u32) -> Self {
        Self {
            period: 10_000_000 / i64::from(fps),
            next: None,
        }
    }

    fn ready(&self, captured_at: i64) -> bool {
        // A display update can land early on a nearby vblank. Keep the target
        // schedule, giving it room to absorb that jitter without dropping a frame.
        self.next
            .is_none_or(|next| captured_at >= next - self.period / 4)
    }

    fn submitted(&mut self, captured_at: i64) {
        let slot = self
            .next
            .filter(|&next| captured_at < next + self.period)
            .unwrap_or(captured_at);
        self.next = Some(slot + self.period);
    }
}

impl VideoCapture {
    pub(super) fn open(
        monitor: HMONITOR,
        refresh_hz: Option<u32>,
        options: VideoOptions,
    ) -> Result<Self> {
        let source = Source::open(monitor, options.cursor)?;
        let source_size = source.size();
        let (width, height) = scaled_size(source_size.0, source_size.1, options.edge.min(2560));
        // The system encoder operates on NV12. Both planes require even dimensions.
        let (width, height) = ((width & !1).max(2), (height & !1).max(2));
        let size = (width, height);
        let foundation = Foundation::start()?;
        let requested = u32::from(options.fps);
        // Windows can report 59 or 119 for fractional rates in the 60/120 Hz modes.
        let requested = refresh_hz
            .filter(|&hz| hz + 1 < requested)
            .unwrap_or(requested);
        let mut hardware = None;
        let codecs = [VideoCodec::Hevc, VideoCodec::H264];
        let rates = std::iter::once(requested).chain(
            [165, 144, 120, 100, 60]
                .into_iter()
                .filter(|&rate| rate < requested),
        );
        for rate in rates {
            for codec in codecs
                .into_iter()
                .filter(|&codec| options.hevc || codec == VideoCodec::H264)
            {
                let bitrate = target_bitrate(size, rate, options.quality, codec);
                match Encoder::hardware(source.device(), codec, size, rate, bitrate) {
                    Ok(Some(encoder)) => {
                        hardware = Some((encoder, codec, rate, bitrate));
                        break;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("Could not enumerate {codec:?} encoders: {error}"),
                }
            }
            if hardware.is_some() {
                break;
            }
        }
        let (encoder, codec, fps, bitrate) = if let Some(hardware) = hardware {
            hardware
        } else {
            let fps = requested.min(60);
            let codec = VideoCodec::H264;
            let bitrate = target_bitrate(size, fps, options.quality, codec);
            (
                Encoder::new(width, height, fps, bitrate)?,
                codec,
                fps,
                bitrate,
            )
        };
        let pixels = VideoPixels::new(source.device(), source_size, (width, height), fps)?;
        let started = Instant::now();
        Ok(Self {
            source,
            pixels,
            encoder,
            codec,
            _foundation: foundation,
            nv12: Vec::new(),
            size,
            started,
            pacer: FramePacer::new(fps),
            key_needed: false,
            last_key_request: started,
            have_frame: false,
            bitrate,
            fps,
            cursor: options.cursor,
            quality: options.quality,
        })
    }

    pub fn header(&self) -> Result<Vec<u8>> {
        self.encoder.header()
    }

    pub fn is_hardware(&self) -> bool {
        self.encoder.is_hardware()
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn capture_method(&self) -> &'static str {
        match self.source {
            Source::Wgc(_) => "Windows.Graphics.Capture",
            Source::Dxgi(_) => "DXGI Desktop Duplication",
        }
    }

    pub fn next(&mut self, force_key: bool) -> Result<Vec<Vec<u8>>> {
        self.key_needed |= force_key;
        match self.capture_frame() {
            Err(error) if self.encoder.is_hardware() => {
                eprintln!(
                    "Hardware {:?} failed; continuing with the system H.264 encoder: {error}",
                    self.codec
                );
                self.codec = VideoCodec::H264;
                self.fps = self.fps.min(60);
                self.bitrate = target_bitrate(self.size, self.fps, self.quality, self.codec);
                self.encoder = Encoder::new(self.size.0, self.size.1, self.fps, self.bitrate)?;
                self.pacer = FramePacer::new(self.fps);
                self.key_needed = true;
                Ok(Vec::new())
            }
            result => result,
        }
    }

    fn capture_frame(&mut self) -> Result<Vec<Vec<u8>>> {
        let mut output = self.encoder.poll()?;
        if !output.is_empty() {
            return Ok(output);
        }
        let wait = if self.encoder.has_pending_output() {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(120)
        };
        if let Some(frame) = self.source.next(wait)? {
            // Hardware input credits can arrive while WGC waits for the next frame.
            if !self.encoder.can_submit() {
                output.extend(self.encoder.poll()?);
            }
            // WGC timestamps reflect when the frame was captured, independent of
            // encoder wakeups and scheduling delays on this worker.
            let captured_at = frame.timestamp()?;
            if !self.encoder.can_submit() || !self.pacer.ready(captured_at) {
                return Ok(output);
            }
            let (texture, size) = frame.texture(self.source.size())?;
            self.pixels.convert(&texture, size)?;
            drop(texture);
            drop(frame);
            self.have_frame = true;
            self.pacer.submitted(captured_at);
        } else if !self.key_needed || !self.have_frame || !self.encoder.can_submit() {
            return Ok(output);
        }
        let now = Instant::now();
        let timestamp = (now.duration_since(self.started).as_nanos() / 100) as i64;
        // Drivers count GOP length in samples even when the desktop updates below the target FPS.
        let force_key = std::mem::take(&mut self.key_needed)
            || now.duration_since(self.last_key_request) >= Duration::from_secs(2);
        if force_key {
            self.last_key_request = now;
        }
        let encoded = if self.encoder.is_hardware() {
            let texture = self.pixels.encoder_texture()?;
            self.encoder.encode_texture(
                &texture,
                self.size.0 * self.size.1 * 3 / 2,
                timestamp,
                force_key,
            )?
        } else {
            self.pixels.read(&mut self.nv12)?;
            self.encoder.encode(&self.nv12, timestamp, force_key)?
        };
        output.extend(encoded);
        Ok(output)
    }
}

fn target_bitrate((width, height): (u32, u32), fps: u32, quality: u8, codec: VideoCodec) -> u32 {
    let factor = match codec {
        VideoCodec::H264 => 400,
        VideoCodec::Hevc => 560,
    };
    (u64::from(width) * u64::from(height) * u64::from(fps) * u64::from(quality) / factor)
        .clamp(1_500_000, 80_000_000) as u32
}

#[cfg(test)]
mod tests {
    use super::FramePacer;

    #[test]
    fn keeps_near_sixty_hertz_updates_with_vblank_jitter() {
        let mut pacer = FramePacer::new(60);
        for index in 0..600 {
            // Alternate slightly early and late arrivals at 59.94 Hz.
            let jitter = if index % 2 == 0 { 0 } else { -35_000 };
            let time = index * 166_834 + jitter;
            assert!(pacer.ready(time), "frame {index} was dropped");
            pacer.submitted(time);
        }
    }

    #[test]
    fn caps_high_refresh_capture_and_resumes_after_idle() {
        let mut pacer = FramePacer::new(60);
        let accepted = (0..1_650)
            .map(|index| index * 10_000_000 / 165)
            .filter(|&time| {
                let ready = pacer.ready(time);
                if ready {
                    pacer.submitted(time);
                }
                ready
            })
            .count();
        assert!((600..=601).contains(&accepted), "{accepted} frames");
        assert!(pacer.ready(200_000_000));
        pacer.submitted(200_000_000);
        assert!(!pacer.ready(200_060_000));
    }
}
