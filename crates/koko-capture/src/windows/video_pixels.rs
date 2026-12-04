use std::{mem::ManuallyDrop, slice};
use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::{Direct3D11::*, Dxgi::Common::*},
    },
    core::{Interface, Result},
};

/// Scale and convert the desktop texture on the GPU. Only the scaled NV12 image is
/// read back for the system encoder, which keeps the unscaled BGRA copy off the CPU.
pub(super) struct VideoPixels {
    d3d: ID3D11Device,
    device: ID3D11VideoDevice,
    context: ID3D11DeviceContext,
    video: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output: ID3D11VideoProcessorOutputView,
    texture: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    source_size: (u32, u32),
    size: (u32, u32),
}

impl VideoPixels {
    pub(super) fn new(
        device: &ID3D11Device,
        source_size: (u32, u32),
        size: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        let context = unsafe { device.GetImmediateContext()? };
        let video: ID3D11VideoContext = context.cast()?;
        let video_device: ID3D11VideoDevice = device.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let enumerator = unsafe {
            video_device.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: source_size.0,
                InputHeight: source_size.1,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            })?
        };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };
        let description = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        let mut staging = None;
        let mut output = None;
        unsafe {
            device.CreateTexture2D(&description, None, Some(&mut texture))?;
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..description
                },
                None,
                Some(&mut staging),
            )?;
            let texture = texture.ok_or(E_FAIL)?;
            video_device.CreateVideoProcessorOutputView(
                &texture,
                &enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut output),
            )?;
            let source = RECT {
                right: source_size.0 as i32,
                bottom: source_size.1 as i32,
                ..Default::default()
            };
            let target = RECT {
                right: size.0 as i32,
                bottom: size.1 as i32,
                ..Default::default()
            };
            video.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            video.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
            video.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            Ok(Self {
                d3d: device.clone(),
                device: video_device,
                context,
                video,
                enumerator,
                processor,
                output: output.ok_or(E_FAIL)?,
                texture,
                staging: staging.ok_or(E_FAIL)?,
                source_size,
                size,
            })
        }
    }

    pub(super) fn convert(&self, source: &ID3D11Texture2D, size: (u32, u32)) -> Result<()> {
        if size != self.source_size {
            return Err(E_FAIL.into());
        }
        unsafe {
            let mut input = None;
            self.device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut input),
            )?;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.video.VideoProcessorBlt(
                &self.processor,
                &self.output,
                0,
                slice::from_ref(&stream),
            );
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            result
        }
    }

    pub(super) fn encoder_texture(&self) -> Result<ID3D11Texture2D> {
        unsafe {
            let mut description = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut description);
            description.BindFlags = D3D11_BIND_VIDEO_ENCODER.0 as u32;
            let mut texture = None;
            self.d3d
                .CreateTexture2D(&description, None, Some(&mut texture))?;
            let texture = texture.ok_or(E_FAIL)?;
            // The MFT can retain an input surface after ProcessInput returns.
            self.context.CopyResource(&texture, &self.texture);
            Ok(texture)
        }
    }

    pub(super) fn read(&self, bytes: &mut Vec<u8>) -> Result<()> {
        unsafe {
            self.context.CopyResource(&self.staging, &self.texture);
            let width = self.size.0 as usize;
            let rows = self.size.1 as usize * 3 / 2;
            bytes.clear();
            bytes.reserve(width * rows);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            // NV12 has a full-height Y plane, then half as many rows of interleaved UV.
            for row in 0..rows {
                let start = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                bytes.extend_from_slice(slice::from_raw_parts(start, width));
            }
            self.context.Unmap(&self.staging, 0);
        }
        Ok(())
    }
}
