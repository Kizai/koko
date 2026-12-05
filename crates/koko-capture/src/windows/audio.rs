//! System sound for remote sessions. WASAPI loopback records what the default output device
//! plays, and the AAC encoder that ships with Windows (Media Foundation) compresses it to AAC-LC.
use super::{CaptureThread, video_encoder::Foundation};
use std::{mem::ManuallyDrop, ptr, slice};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        Media::{
            Audio::{Endpoints::IAudioEndpointVolume, *},
            MediaFoundation::*,
        },
        System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
    },
    core::{GUID, Result},
};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// Every AAC-LC access unit from the Windows encoder covers 1024 samples per channel.
pub const FRAMES_PER_PACKET: u32 = 1024;
/// 100 ms, in the 100 ns units WASAPI uses.
const BUFFER_DURATION: i64 = 1_000_000;
const BYTES_PER_FRAME: u32 = 2 * CHANNELS as u32;

fn pcm_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * BYTES_PER_FRAME,
        nBlockAlign: BYTES_PER_FRAME as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn default_output() -> Result<IMMDevice> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.GetDefaultAudioEndpoint(eRender, eConsole)
    }
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(text?)
    }
}

impl CaptureThread {
    pub fn system_audio(&self) -> Result<SystemAudio> {
        SystemAudio::open()
    }

    /// Reads the default output device's volume, after setting it to `level` percent if given.
    /// Like the macOS host, setting a level leaves the mute state alone.
    pub fn audio_volume(&self, level: Option<u8>) -> Result<(u8, bool)> {
        unsafe {
            let volume: IAudioEndpointVolume = default_output()?.Activate(CLSCTX_ALL, None)?;
            if let Some(level) = level {
                volume.SetMasterVolumeLevelScalar(f32::from(level) / 100.0, ptr::null())?;
            }
            let level = (volume.GetMasterVolumeLevelScalar()? * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
            Ok((level, volume.GetMute()?.as_bool()))
        }
    }
}

/// Loopback capture of the default output device as 48 kHz stereo 16-bit PCM. Opened on a
/// [`CaptureThread`], which keeps COM initialized for as long as the capture exists.
pub struct SystemAudio {
    device: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    renderer: IAudioClient,
    silence: IAudioRenderClient,
    silence_frames: u32,
}

impl SystemAudio {
    fn open() -> Result<Self> {
        unsafe {
            let device = default_output()?;
            let id = device_id(&device)?;
            let format = pcm_format();
            // The audio engine converts its mix format (normally 32-bit float, at whatever rate
            // and channel layout the device uses) to the PCM the AAC encoder accepts.
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags | AUDCLNT_STREAMFLAGS_LOOPBACK,
                BUFFER_DURATION,
                0,
                &format,
                None,
            )?;
            let capture = client.GetService()?;
            // Loopback delivers no packets while nothing plays, so the controller would hear
            // gaps and treat the link as gone. Playing silence on the same device keeps the
            // engine running and the captured stream continuous.
            let renderer: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            renderer.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_DURATION,
                0,
                &format,
                None,
            )?;
            let silence = renderer.GetService()?;
            let silence_frames = renderer.GetBufferSize()?;
            let audio = Self {
                device: id,
                client,
                capture,
                renderer,
                silence,
                silence_frames,
            };
            audio.play_silence()?;
            audio.renderer.Start()?;
            audio.client.Start()?;
            Ok(audio)
        }
    }

    /// Loopback stays on the device it opened; when the user picks another default output
    /// device, capture has to be reopened to follow the sound.
    pub fn is_default_device(&self) -> Result<bool> {
        Ok(device_id(&default_output()?)? == self.device)
    }

    fn play_silence(&self) -> Result<()> {
        unsafe {
            let free = self.silence_frames - self.renderer.GetCurrentPadding()?;
            if free > 0 {
                self.silence.GetBuffer(free)?;
                self.silence
                    .ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
        }
        Ok(())
    }

    /// Appends every frame captured so far to `samples` (interleaved stereo) and returns the
    /// performance-counter time, in 100 ns units, of the first frame appended. Call at least
    /// every few tens of milliseconds: the silent stream and the loopback buffer hold 100 ms.
    pub fn read(&mut self, samples: &mut Vec<i16>) -> Result<Option<i64>> {
        self.play_silence()?;
        let mut first = None;
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                let mut time = 0;
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut time),
                )?;
                first.get_or_insert(time as i64);
                let count = frames as usize * usize::from(CHANNELS);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    samples.resize(samples.len() + count, 0);
                } else {
                    samples.extend_from_slice(slice::from_raw_parts(data.cast::<i16>(), count));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(first)
    }
}

impl Drop for SystemAudio {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = self.renderer.Stop();
        }
    }
}

/// The Media Foundation AAC-LC encoder. Its output is raw AAC, one access unit per sample.
pub struct AacEncoder {
    transform: IMFTransform,
    _foundation: Foundation,
}

impl AacEncoder {
    /// `bitrate` must be 96, 128, 160 or 192 kbps, the only rates the Windows encoder offers.
    pub fn new(bitrate: u32) -> Result<Self> {
        let foundation = Foundation::start()?;
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
            let input = audio_type(&MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, BYTES_PER_FRAME)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                SAMPLE_RATE * BYTES_PER_FRAME,
            )?;
            transform.SetInputType(0, &input, 0)?;
            let output = audio_type(&MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            // Raw AAC without ADTS headers, AAC-LC profile at level 2.
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            transform.SetOutputType(0, &output, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                _foundation: foundation,
            })
        }
    }

    /// Encodes interleaved stereo samples whose first frame was captured at `time` (100 ns).
    /// Returns the access units completed so far with their presentation times, if known.
    pub fn encode(&mut self, samples: &[i16], time: i64) -> Result<Vec<(Option<i64>, Vec<u8>)>> {
        let frames = samples.len() / usize::from(CHANNELS);
        if frames == 0 {
            return Ok(Vec::new());
        }
        let mut units = Vec::new();
        unsafe {
            let bytes = (frames * BYTES_PER_FRAME as usize) as u32;
            let buffer = MFCreateMemoryBuffer(bytes)?;
            let mut data = ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), data, bytes as usize);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes)?;
            let input = MFCreateSample()?;
            input.AddBuffer(&buffer)?;
            // The encoder rejects input without a time and duration.
            input.SetSampleTime(time)?;
            input.SetSampleDuration(frames as i64 * 10_000_000 / i64::from(SAMPLE_RATE))?;
            if let Err(error) = self.transform.ProcessInput(0, &input, 0) {
                if error.code() != MF_E_NOTACCEPTING {
                    return Err(error);
                }
                while let Some(unit) = self.output()? {
                    units.push(unit);
                }
                self.transform.ProcessInput(0, &input, 0)?;
            }
        }
        while let Some(unit) = self.output()? {
            units.push(unit);
        }
        Ok(units)
    }

    fn output(&self) -> Result<Option<(Option<i64>, Vec<u8>)>> {
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let sample = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(8192))?)?;
                Some(sample)
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            };
            let mut status = 0;
            let result = self
                .transform
                .ProcessOutput(0, slice::from_mut(&mut output), &mut status);
            let sample = ManuallyDrop::into_inner(output.pSample);
            drop(ManuallyDrop::into_inner(output.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                other => other?,
            }
            let sample = sample.ok_or(E_FAIL)?;
            let time = sample.GetSampleTime().ok();
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut address = ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut address, None, Some(&mut length))?;
            let bytes = if length == 0 {
                Vec::new()
            } else {
                slice::from_raw_parts(address, length as usize).to_vec()
            };
            buffer.Unlock()?;
            Ok(Some((time, bytes)))
        }
    }
}

fn audio_type(subtype: &GUID) -> Result<IMFMediaType> {
    unsafe {
        let format = MFCreateMediaType()?;
        format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        format.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        format.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        format.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(CHANNELS))?;
        Ok(format)
    }
}
