use super::{
    duplication, frame,
    video_encoder::{Encoder, Foundation, Rate, VideoCodec},
    video_pixels::VideoPixels,
};
use crate::{frame_clock::FrameClock, image_geometry::scaled_size};
use std::{
    thread,
    time::{Duration, Instant},
};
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
    /// The controller acknowledges frames and asks for a key frame when it loses one, so
    /// periodic key frames, which are large and arrive in a burst, can be rare.
    pub feedback: bool,
}

/// How often to collect output while the hardware encoder works on a frame.
const OUTPUT_POLL: Duration = Duration::from_millis(1);
/// How long to wait at a time for a still screen to change.
const STILL_WAIT: Duration = Duration::from_millis(120);

pub struct VideoCapture {
    source: Source,
    pixels: VideoPixels,
    encoder: Encoder,
    codec: VideoCodec,
    _foundation: Foundation,
    nv12: Vec<u8>,
    size: (u32, u32),
    started: Instant,
    clock: FrameClock,
    key_seconds: u32,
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
        let key_seconds = if options.feedback { 10 } else { 2 };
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
        for fps in rates {
            for codec in codecs
                .into_iter()
                .filter(|&codec| options.hevc || codec == VideoCodec::H264)
            {
                let rate = Rate {
                    fps,
                    bitrate: target_bitrate(size, fps, options.quality, codec),
                    gop: key_seconds * fps,
                };
                match Encoder::hardware(source.device(), codec, size, rate) {
                    Ok(Some(encoder)) => {
                        hardware = Some((encoder, codec, rate));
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
        let (encoder, codec, rate) = if let Some(hardware) = hardware {
            hardware
        } else {
            let fps = requested.min(60);
            let codec = VideoCodec::H264;
            let rate = Rate {
                fps,
                bitrate: target_bitrate(size, fps, options.quality, codec),
                gop: key_seconds * fps,
            };
            (Encoder::new(width, height, rate)?, codec, rate)
        };
        let pixels = VideoPixels::new(source.device(), source_size, (width, height), rate.fps)?;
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
            clock: FrameClock::new(rate.fps, Duration::from_secs(key_seconds.into()), started),
            key_seconds,
            bitrate: rate.bitrate,
            fps: rate.fps,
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

    /// Changes the encoder's bitrate while it runs, as flow control does on a congested link.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        self.encoder.set_bitrate(bitrate)?;
        self.bitrate = bitrate;
        Ok(())
    }

    /// Waits a moment for the screen and the encoder, then returns the access units the encoder
    /// produced. While the screen changes a frame is due every `1 / fps`: the newest picture, or
    /// the last one again, so the controller's picture advances evenly whatever the screen's own
    /// rate. `admit(fresh, encoding)` decides whether a due frame is sent, given whether the
    /// picture changed since the last frame and how many frames the encoder still holds; a fresh
    /// picture refused waits for the next frame. `key_request` asks for a key frame.
    pub fn next(
        &mut self,
        key_request: bool,
        admit: impl FnOnce(bool, u32) -> bool,
    ) -> Result<Vec<Vec<u8>>> {
        if key_request {
            self.clock.request_key(Instant::now());
        }
        match self.capture_frame(admit) {
            Err(error) if self.encoder.is_hardware() => {
                eprintln!(
                    "Hardware {:?} failed; continuing with the system H.264 encoder: {error}",
                    self.codec
                );
                self.codec = VideoCodec::H264;
                self.fps = self.fps.min(60);
                self.bitrate = target_bitrate(self.size, self.fps, self.quality, self.codec);
                self.encoder = Encoder::new(
                    self.size.0,
                    self.size.1,
                    Rate {
                        fps: self.fps,
                        bitrate: self.bitrate,
                        gop: self.key_seconds * self.fps,
                    },
                )?;
                self.clock.set_rate(self.fps);
                // The new encoder starts over with a key frame of the current picture.
                self.clock.resend(Instant::now());
                Ok(Vec::new())
            }
            result => result,
        }
    }

    fn capture_frame(&mut self, admit: impl FnOnce(bool, u32) -> bool) -> Result<Vec<Vec<u8>>> {
        let mut output = self.encoder.poll()?;
        if !output.is_empty() {
            return Ok(output);
        }
        let deadline = self.clock.deadline();
        let pending = self.encoder.in_flight() > 0;
        let wait = if deadline.is_some() || pending {
            let mut sleep = deadline.map_or(OUTPUT_POLL, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if pending {
                sleep = sleep.min(OUTPUT_POLL);
            }
            // A sleep uses a high-resolution timer. A wait with a timeout, such as for the next
            // screen update, is rounded up to the system timer tick, by default 15.6 ms.
            if !sleep.is_zero() {
                thread::sleep(sleep);
            }
            Duration::ZERO
        } else {
            STILL_WAIT
        };
        if let Some(frame) = self.source.next(wait)? {
            let (texture, size) = frame.texture(self.source.size())?;
            self.pixels.convert(&texture, size)?;
            drop(texture);
            drop(frame);
            self.clock.changed(Instant::now());
        }
        let now = Instant::now();
        let Some(slot) = self.clock.due(now) else {
            return Ok(output);
        };
        // Hardware input credits can arrive while the worker sleeps.
        if !self.encoder.can_submit() {
            output.extend(self.encoder.poll()?);
        }
        if !self.encoder.can_submit() || !admit(slot.fresh, self.encoder.in_flight()) {
            self.clock.skip(now);
            return Ok(output);
        }
        let force_key = self.clock.send(now);
        // Stamped when due rather than when captured, so the frames are evenly spaced.
        let timestamp = (slot.time.duration_since(self.started).as_nanos() / 100) as i64;
        let encoded = if self.encoder.is_hardware() {
            let texture = self.pixels.encoder_texture()?;
            self.encoder.encode_texture(
                &texture,
                self.size.0 * self.size.1 * 3 / 2,
                timestamp,
                force_key,
            )?
        } else {
            // A repeated frame encodes the picture already read back.
            if slot.fresh || self.nv12.is_empty() {
                self.pixels.read(&mut self.nv12)?;
            }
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
