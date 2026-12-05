use super::{Encoder, Foundation, Rate, VideoCodec};
use crate::windows::{CaptureThread, frame::create_device};
use std::{ffi::c_void, thread, time::Instant};
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};

#[test]
#[ignore = "requires a Windows GPU with a hardware HEVC Media Foundation transform"]
fn hevc_1080p240_hardware_throughput() {
    let _apartment = CaptureThread::new().unwrap();
    let _foundation = Foundation::start().unwrap();
    let device = create_device(None, true).unwrap();
    let (width, height) = (1920, 1080);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_VIDEO_ENCODER.0 as u32,
        ..Default::default()
    };
    let size = width * height * 3 / 2;
    // Immutable moving tile patterns keep the GPU's input real without depending on monitor Hz.
    let textures: Vec<_> = (0..16)
        .map(|phase| {
            let mut pixels = vec![128; size as usize];
            for (index, value) in pixels[..(width * height) as usize].iter_mut().enumerate() {
                let (x, y) = (index % width as usize, index / width as usize);
                let tile = (x + phase * (y / 40 + 1)) / 31 + y / 40 * 13;
                *value = 20 + ((tile * 21) % 210) as u8;
            }
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast::<c_void>(),
                SysMemPitch: width,
                SysMemSlicePitch: size,
            };
            let mut texture = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, Some(&data), Some(&mut texture))
                    .unwrap()
            };
            texture.unwrap()
        })
        .collect();

    let mut results = Vec::new();
    for paced in [true, false] {
        let mut encoder = Encoder::hardware(
            &device,
            VideoCodec::Hevc,
            (width, height),
            Rate {
                fps: 240,
                bitrate: 73_000_000,
                gop: 480,
            },
        )
        .unwrap()
        .expect("no HEVC hardware encoder accepted 1920×1080 at 240 fps");
        let start = Instant::now();
        let mut submitted = 0usize;
        let mut received = 0usize;
        let mut counts = [0; 16];
        loop {
            let elapsed = start.elapsed();
            let Some(second) = counts.get_mut(elapsed.as_secs() as usize) else {
                break;
            };
            let mut packets = encoder.poll().unwrap();
            let due = !paced || elapsed.as_nanos() * 240 >= submitted as u128 * 1_000_000_000;
            if due && encoder.can_submit() && submitted.saturating_sub(received) < 8 {
                packets.extend(
                    encoder
                        .encode_texture(
                            &textures[submitted % textures.len()],
                            size,
                            submitted as i64 * 10_000_000 / 240,
                            submitted.is_multiple_of(480),
                        )
                        .unwrap(),
                );
                submitted += 1;
            }
            let frames = packets.iter().filter(|packet| !packet.is_empty()).count();
            received += frames;
            *second += frames;
            if frames == 0 {
                thread::yield_now();
            }
        }
        let stable = &counts[1..15];
        let average = stable.iter().sum::<usize>() as f64 / stable.len() as f64;
        let mode = if paced { "paced at 240" } else { "unpaced" };
        eprintln!(
            "1080p HEVC {mode}: {average:.1} fps; seconds {counts:?}; submitted {submitted}, received {received}"
        );
        if paced {
            assert!(
                stable.iter().all(|&frames| frames >= 237),
                "paced encoder missed its one-second budget"
            );
        }
        results.push(average);
    }
    assert!(
        results[0] >= 237.0,
        "240 fps paced hardware encoding did not keep up"
    );
}
