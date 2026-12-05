use std::{
    mem::ManuallyDrop,
    ptr, slice, thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, VARIANT_TRUE},
        Graphics::Direct3D11::{ID3D11Device, ID3D11Multithread, ID3D11Texture2D},
        Media::MediaFoundation::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
            Variant::*,
        },
    },
    core::{GUID, Interface, Result},
};

#[cfg(test)]
mod tests;

pub(super) struct Foundation;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

impl VideoCodec {
    fn subtype(self) -> GUID {
        match self {
            Self::H264 => MFVideoFormat_H264,
            Self::Hevc => MFVideoFormat_HEVC,
        }
    }

    fn profile(self) -> u32 {
        match self {
            Self::H264 => eAVEncH264VProfile_Base.0 as u32,
            Self::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
        }
    }
}

impl Foundation {
    pub fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}

impl Drop for Foundation {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

/// What an encoder aims for.
#[derive(Clone, Copy)]
pub(super) struct Rate {
    pub fps: u32,
    pub bitrate: u32,
    /// The most frames between key frames.
    pub gop: u32,
}

pub(super) struct Encoder {
    transform: IMFTransform,
    codec: ICodecAPI,
    duration: i64,
    hardware: Option<Hardware>,
}

struct Hardware {
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    activation: IMFActivate,
    needs_input: u32,
    in_flight: u32,
}

impl Drop for Hardware {
    fn drop(&mut self) {
        let _ = unsafe { self.activation.ShutdownObject() };
    }
}

fn codec_value(vt: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                Anonymous: value,
                ..Default::default()
            }),
        },
    }
}

fn set_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    unsafe { codec.SetValue(key, &codec_value(VT_UI4, VARIANT_0_0_0 { ulVal: value })) }
}

impl Encoder {
    /// The system's software H.264 encoder.
    pub fn new(width: u32, height: u32, rate: Rate) -> Result<Self> {
        let transform =
            unsafe { CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::configure(transform, None, VideoCodec::H264, (width, height), rate)
    }

    pub fn hardware(
        device: &ID3D11Device,
        format: VideoCodec,
        size: (u32, u32),
        rate: Rate,
    ) -> Result<Option<Self>> {
        let mut entries = ptr::null_mut();
        let mut count = 0;
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: format.subtype(),
        };
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut entries,
                &mut count,
            )?;
            let activations: Vec<_> = (0..count as usize)
                .filter_map(|index| entries.add(index).read())
                .collect();
            CoTaskMemFree(Some(entries.cast()));
            for activation in activations {
                match Self::activate_hardware(device, &activation, format, size, rate) {
                    Ok(Some(encoder)) => return Ok(Some(encoder)),
                    Ok(None) => {}
                    Err(error) => {
                        let _ = activation.ShutdownObject();
                        eprintln!("Hardware {format:?} encoder unavailable: {error}");
                    }
                }
            }
        }
        Ok(None)
    }

    fn activate_hardware(
        device: &ID3D11Device,
        activation: &IMFActivate,
        format: VideoCodec,
        size: (u32, u32),
        rate: Rate,
    ) -> Result<Option<Self>> {
        unsafe {
            let multithread: ID3D11Multithread = device.GetImmediateContext()?.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(E_FAIL)?;
            manager.ResetDevice(device, token)?;
            let transform: IMFTransform = activation.ActivateObject()?;
            transform
                .GetAttributes()?
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let hardware = Hardware {
                events: transform.cast()?,
                _manager: manager,
                activation: activation.clone(),
                needs_input: 0,
                in_flight: 0,
            };
            let mut encoder = Self::configure(transform, Some(hardware), format, size, rate)?;
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                encoder.poll()?;
                if encoder.can_submit() {
                    return Ok(Some(encoder));
                }
                thread::sleep(Duration::from_millis(2));
            }
            Ok(None)
        }
    }

    fn configure(
        transform: IMFTransform,
        hardware: Option<Hardware>,
        format: VideoCodec,
        (width, height): (u32, u32),
        Rate { fps, bitrate, gop }: Rate,
    ) -> Result<Self> {
        unsafe {
            let codec: ICodecAPI = transform.cast()?;
            let low_latency = codec.SetValue(
                &CODECAPI_AVLowLatencyMode,
                &codec_value(
                    VT_BOOL,
                    VARIANT_0_0_0 {
                        boolVal: VARIANT_TRUE,
                    },
                ),
            );
            if hardware.is_none() {
                low_latency?;
            }
            let _ = set_u32(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            );
            let _ = set_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            let _ = set_u32(&codec, &CODECAPI_AVEncMPVGOPSize, gop);

            let output = media_type(&format.subtype(), width, height, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, format.profile())?;
            // This system encoder negotiates the compressed output before accepting NV12.
            transform.SetOutputType(0, &output, 0)?;
            let input = media_type(&MFVideoFormat_NV12, width, height, fps)?;
            transform.SetInputType(0, &input, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                codec,
                duration: 10_000_000 / i64::from(fps),
                hardware,
            })
        }
    }

    pub fn header(&self) -> Result<Vec<u8>> {
        unsafe {
            let format = self.transform.GetOutputCurrentType(0)?;
            let size = match format.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                Ok(size) => size,
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            let mut header = vec![0; size as usize];
            format.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
            Ok(header)
        }
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware.is_some()
    }

    pub fn can_submit(&self) -> bool {
        self.hardware
            .as_ref()
            .is_none_or(|hardware| hardware.needs_input > 0)
    }

    /// Frames submitted to the hardware encoder whose output has not come back yet.
    pub fn in_flight(&self) -> u32 {
        self.hardware
            .as_ref()
            .map_or(0, |hardware| hardware.in_flight)
    }

    /// Changes the bitrate of the running encoder, which applies it from the next frame.
    pub fn set_bitrate(&self, bitrate: u32) -> Result<()> {
        set_u32(&self.codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate)
    }

    pub fn encode(
        &mut self,
        pixels: &[u8],
        timestamp: i64,
        force_key: bool,
    ) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(pixels.len() as u32)?;
            let mut data = ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            ptr::copy_nonoverlapping(pixels.as_ptr(), data, pixels.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(pixels.len() as u32)?;
            self.submit(buffer, timestamp, force_key)
        }
    }

    pub fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        size: u32,
        timestamp: i64,
        force_key: bool,
    ) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            buffer.SetCurrentLength(size)?;
            self.submit(buffer, timestamp, force_key)
        }
    }

    fn submit(
        &mut self,
        buffer: IMFMediaBuffer,
        timestamp: i64,
        force_key: bool,
    ) -> Result<Vec<Vec<u8>>> {
        unsafe {
            if force_key {
                let _ = set_u32(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            let input = MFCreateSample()?;
            input.AddBuffer(&buffer)?;
            input.SetSampleTime(timestamp)?;
            input.SetSampleDuration(self.duration)?;
            self.transform.ProcessInput(0, &input, 0)?;
        }
        if let Some(hardware) = self.hardware.as_mut() {
            hardware.needs_input -= 1;
            hardware.in_flight += 1;
            return self.poll();
        }
        let mut frames = Vec::new();
        while let Some(sample) = self.output()? {
            frames.push(sample);
        }
        Ok(frames)
    }

    pub fn poll(&mut self) -> Result<Vec<Vec<u8>>> {
        let mut frames = Vec::new();
        let Some(events) = self
            .hardware
            .as_ref()
            .map(|hardware| hardware.events.clone())
        else {
            return Ok(frames);
        };
        unsafe {
            loop {
                let event = match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(error) => return Err(error),
                };
                event.GetStatus()?.ok()?;
                match event.GetType()? as i32 {
                    kind if kind == METransformNeedInput.0 => {
                        self.hardware.as_mut().unwrap().needs_input += 1
                    }
                    kind if kind == METransformHaveOutput.0 => {
                        if let Some(frame) = self.output()? {
                            let hardware = self.hardware.as_mut().unwrap();
                            hardware.in_flight = hardware.in_flight.saturating_sub(1);
                            frames.push(frame);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(frames)
    }

    fn output(&self) -> Result<Option<Vec<u8>>> {
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let sample = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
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
            let buffer = sample.ok_or(E_FAIL)?.ConvertToContiguousBuffer()?;
            let mut address = ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut address, None, Some(&mut length))?;
            let bytes = if length == 0 {
                Vec::new()
            } else {
                slice::from_raw_parts(address, length as usize).to_vec()
            };
            buffer.Unlock()?;
            Ok(Some(bytes))
        }
    }
}

fn media_type(subtype: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let format = MFCreateMediaType()?;
        format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        format.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        format.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(format)
    }
}
