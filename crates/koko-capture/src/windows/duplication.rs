use super::frame::create_device;
use std::{mem::size_of, time::Duration};
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_NOTIMPL, POINT},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::HMONITOR,
        },
        System::Performance::QueryPerformanceFrequency,
        UI::WindowsAndMessaging::{
            CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo,
        },
    },
    core::{Interface, Result},
};

pub(super) struct Capture {
    output: IDXGIOutputDuplication,
    pub device: ID3D11Device,
    pub size: (u32, u32),
    frequency: i64,
    pointer: Option<POINT>,
    pointer_surface: Option<(ID3D11Texture2D, IDXGISurface1)>,
}

pub(super) struct Frame {
    // The desktop surface is valid only while we own the acquired frame.
    _lease: FrameLease,
    pub texture: ID3D11Texture2D,
    pub timestamp: i64,
}

struct FrameLease(IDXGIOutputDuplication);

impl Drop for FrameLease {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ReleaseFrame() };
    }
}

impl Capture {
    pub(super) fn open(monitor: HMONITOR) -> Result<Self> {
        let (adapter, output) = display_output(monitor)?;
        let desc = unsafe { output.GetDesc()? };
        // WGC already rotates portrait and inverted monitors into desktop coordinates.
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
            return Err(E_NOTIMPL.into());
        }
        let device = create_device(Some(&adapter), true)?;
        let output = unsafe { output.DuplicateOutput(&device)? };
        let mode = unsafe { output.GetDesc() }.ModeDesc;
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency)? };
        Ok(Self {
            output,
            device,
            size: (mode.Width, mode.Height),
            frequency,
            pointer: None,
            pointer_surface: None,
        })
    }

    pub(super) fn next(&mut self, wait: Duration) -> Result<Option<Frame>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut surface = None;
        let timeout = if wait.is_zero() {
            0
        } else {
            wait.as_millis().max(1) as u32
        };
        match unsafe {
            self.output
                .AcquireNextFrame(timeout, &mut info, &mut surface)
        } {
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            result => result?,
        }
        let lease = FrameLease(self.output.clone());
        let mut texture: ID3D11Texture2D = surface.ok_or(E_FAIL)?.cast()?;
        if info.LastMouseUpdateTime != 0 {
            self.pointer = info
                .PointerPosition
                .Visible
                .as_bool()
                .then_some(info.PointerPosition.Position);
        }
        if let Some(point) = self.pointer {
            texture = self.with_pointer(&texture, point)?;
        }
        let tick = info.LastPresentTime.max(info.LastMouseUpdateTime);
        let timestamp = (i128::from(tick) * 10_000_000 / i128::from(self.frequency)) as i64;
        Ok(Some(Frame {
            _lease: lease,
            texture,
            timestamp,
        }))
    }

    fn with_pointer(&mut self, input: &ID3D11Texture2D, point: POINT) -> Result<ID3D11Texture2D> {
        unsafe {
            let mut cursor = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            GetCursorInfo(&mut cursor)?;
            if cursor.flags != CURSOR_SHOWING {
                return Ok(input.clone());
            }
            if self.pointer_surface.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                input.GetDesc(&mut desc);
                desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                desc.MiscFlags = D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32;
                let mut texture = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture = texture.ok_or(E_FAIL)?;
                let surface = texture.cast()?;
                self.pointer_surface = Some((texture, surface));
            }
            let (texture, surface) = self.pointer_surface.as_ref().unwrap();
            let context = self.device.GetImmediateContext()?;
            context.CopyResource(texture, input);
            let dc = surface.GetDC(false)?;
            let draw = DrawIconEx(
                dc,
                point.x,
                point.y,
                cursor.hCursor.into(),
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
            let release = surface.ReleaseDC(None);
            draw.and(release)?;
            Ok(texture.clone())
        }
    }
}

fn display_output(monitor: HMONITOR) -> Result<(IDXGIAdapter, IDXGIOutput1)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for index in 0.. {
            let adapter = factory.EnumAdapters1(index)?;
            for index in 0.. {
                let output = match adapter.EnumOutputs(index) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error),
                };
                if output.GetDesc()?.Monitor == monitor {
                    return Ok((adapter.cast()?, output.cast()?));
                }
            }
        }
        unreachable!("adapter enumeration ends with DXGI_ERROR_NOT_FOUND")
    }
}
