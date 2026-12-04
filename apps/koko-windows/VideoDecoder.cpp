// Media Foundation decoder used by the Windows viewer. The caller owns one MTA thread
// for its lifetime. Decoded pixels remain valid until the next call to koko_read.
#include <windows.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <strmif.h>
#include <codecapi.h>
#include <d3d11.h>
#include <d3d10.h>
#include <wrl/client.h>
#include <emmintrin.h>
#include <vector>
#include <memory>
#include <algorithm>
#include <new>

using Microsoft::WRL::ComPtr;
#define CHECK(call) do { HRESULT hr_ = (call); if (FAILED(hr_)) return hr_; } while (0)
#define API extern "C" __declspec(dllexport)
#include "SharedVideoSurface.h"

struct Decoder {
    bool com = false, mf = false, full = false, hd = true;
    UINT32 width = 0, height = 0, stride = 0, rows = 0;
    UINT32 left = 0, top = 0;
    LONGLONG clock = 0, duration = 0, outputTime = -1;
    ComPtr<IMFTransform> transform;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<ID3D11Texture2D> staging;
    ComPtr<IMFSample> output;
    bool allowShared = false;
    std::unique_ptr<SharedVideoSurface> shared;
    ComPtr<IMFSample> pending;
    ComPtr<ID3D11Texture2D> pendingTexture;
    UINT pendingSlice = 0;
    std::vector<BYTE> pixels;

    ~Decoder() {
        pending.Reset(); pendingTexture.Reset(); shared.reset();
        staging.Reset(); output.Reset(); transform.Reset();
        manager.Reset(); context.Reset(); device.Reset();
        if (mf) MFShutdown();
        if (com) CoUninitialize();
    }

    HRESULT attach_device() {
        CHECK(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
            &device, nullptr, &context));
        ComPtr<ID3D10Multithread> threading;
        CHECK(device.As(&threading));
        threading->SetMultithreadProtected(TRUE);
        UINT token;
        CHECK(MFCreateDXGIDeviceManager(&token, &manager));
        CHECK(manager->ResetDevice(device.Get(), token));
        return transform->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, (ULONG_PTR)manager.Get());
    }

    HRESULT configure_output() {
        for (DWORD index = 0;; ++index) {
            ComPtr<IMFMediaType> type;
            CHECK(transform->GetOutputAvailableType(0, index, &type));
            GUID format;
            CHECK(type->GetGUID(MF_MT_SUBTYPE, &format));
            if (format != MFVideoFormat_NV12) continue;
            CHECK(transform->SetOutputType(0, type.Get(), 0));
            UINT32 w, h;
            CHECK(MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &w, &h));
            if (!w || !h || w > 8192 || h > 8192) return MF_E_INVALIDMEDIATYPE;
            width = w; height = h; left = top = 0; rows = h;
            stride = MFGetAttributeUINT32(type.Get(), MF_MT_DEFAULT_STRIDE, w);
            MFVideoArea area{};
            if ((SUCCEEDED(type->GetBlob(MF_MT_MINIMUM_DISPLAY_APERTURE, (BYTE*)&area, sizeof(area), nullptr)) ||
                 SUCCEEDED(type->GetBlob(MF_MT_GEOMETRIC_APERTURE, (BYTE*)&area, sizeof(area), nullptr))) &&
                area.Area.cx > 0 && area.Area.cy > 0 && area.OffsetX.value >= 0 && area.OffsetY.value >= 0 &&
                (UINT)area.Area.cx + area.OffsetX.value <= w && (UINT)area.Area.cy + area.OffsetY.value <= h) {
                left = area.OffsetX.value; top = area.OffsetY.value;
                width = area.Area.cx; height = area.Area.cy;
            }
            hd = MFGetAttributeUINT32(type.Get(), MF_MT_YUV_MATRIX, w >= 1280 ? MFVideoTransferMatrix_BT709 :
                MFVideoTransferMatrix_BT601) != MFVideoTransferMatrix_BT601;
            full = MFGetAttributeUINT32(type.Get(), MF_MT_VIDEO_NOMINAL_RANGE, 0) == MFNominalRange_0_255;
            staging.Reset(); output.Reset(); shared.reset();
            MFT_OUTPUT_STREAM_INFO info{};
            CHECK(transform->GetOutputStreamInfo(0, &info));
            if (!(info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
                ComPtr<IMFMediaBuffer> buffer;
                CHECK(MFCreate2DMediaBuffer(w, h, MFVideoFormat_NV12.Data1, FALSE, &buffer));
                CHECK(MFCreateSample(&output));
                CHECK(output->AddBuffer(buffer.Get()));
            }
            return S_OK;
        }
    }

    HRESULT open(bool hevc, bool gpu, UINT w, UINT h, UINT fps) {
        CHECK(CoInitializeEx(nullptr, COINIT_MULTITHREADED)); com = true;
        CHECK(MFStartup(MF_VERSION)); mf = true;
        MFT_REGISTER_TYPE_INFO input = {MFMediaType_Video, hevc ? MFVideoFormat_HEVC : MFVideoFormat_H264};
        MFT_REGISTER_TYPE_INFO out = {MFMediaType_Video, MFVideoFormat_NV12};
        IMFActivate** codecs = nullptr; UINT32 count = 0;
        CHECK(MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            &input, &out, &codecs, &count));
        HRESULT result = MF_E_TOPO_CODEC_NOT_FOUND;
        for (UINT i = 0; i < count; ++i) {
            if (FAILED(result)) result = codecs[i]->ActivateObject(IID_PPV_ARGS(&transform));
            codecs[i]->Release();
        }
        CoTaskMemFree(codecs);
        CHECK(result);
        ComPtr<ICodecAPI> codec;
        if (SUCCEEDED(transform.As(&codec))) {
            VARIANT enabled{}; enabled.vt = VT_BOOL; enabled.boolVal = VARIANT_TRUE;
            codec->SetValue(&CODECAPI_AVLowLatencyMode, &enabled);
        }
        ComPtr<IMFAttributes> attributes;
        if (SUCCEEDED(transform->GetAttributes(&attributes))) {
            attributes->SetUINT32(MF_LOW_LATENCY, TRUE);
            if (gpu && MFGetAttributeUINT32(attributes.Get(), MF_SA_D3D11_AWARE, FALSE)) attach_device();
        }
        ComPtr<IMFMediaType> type;
        CHECK(MFCreateMediaType(&type));
        CHECK(type->SetGUID(MF_MT_MAJOR_TYPE, input.guidMajorType));
        CHECK(type->SetGUID(MF_MT_SUBTYPE, input.guidSubtype));
        CHECK(MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, w, h));
        CHECK(MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, fps, 1));
        CHECK(type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive));
        CHECK(transform->SetInputType(0, type.Get(), 0));
        CHECK(configure_output());
        CHECK(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0));
        duration = 10000000 / fps;
        return transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    // Eight NV12 pixels to BGRX using saturating fixed-point arithmetic. A padded
    // scratch group handles the last partial group without reading past either plane.
    void convert(const BYTE* yPlane, const BYTE* uvPlane, UINT pitch) {
        auto coefficient = [](__m128i v, int k) { return _mm_mullo_epi16(v, _mm_set1_epi16((short)k)); };
        auto channel = [](__m128i y, __m128i c) {
            auto value = _mm_srai_epi16(_mm_adds_epi16(y, c), 6);
            return _mm_packus_epi16(value, value);
        };
        for (UINT row = 0; row < height; ++row) {
            const BYTE* y = yPlane + (size_t)(row + top) * pitch + left;
            const BYTE* uv = uvPlane + (size_t)((row + top) / 2) * pitch + left;
            BYTE* dst = pixels.data() + (size_t)row * width * 4;
            for (UINT col = 0; col < width; col += 8) {
                const UINT n = (std::min)(8u, width - col);
                BYTE ys[8]{}, uvs[8]{};
                const BYTE *yp = y + col, *cp = uv + col;
                if (n < 8) {
                    memcpy(ys, yp, n); memcpy(uvs, cp, (n + 1) & ~1u); yp = ys; cp = uvs;
                }
                auto luma = _mm_unpacklo_epi8(_mm_loadl_epi64((const __m128i*)yp), _mm_setzero_si128());
                luma = coefficient(_mm_sub_epi16(luma, _mm_set1_epi16(full ? 0 : 16)), full ? 64 : 75);
                auto chroma = _mm_loadl_epi64((const __m128i*)cp);
                auto u = _mm_sub_epi16(_mm_and_si128(chroma, _mm_set1_epi16(255)), _mm_set1_epi16(128));
                auto v = _mm_sub_epi16(_mm_srli_epi16(chroma, 8), _mm_set1_epi16(128));
                u = _mm_unpacklo_epi16(u, u); v = _mm_unpacklo_epi16(v, v);
                auto b = channel(luma, coefficient(u, full ? (hd ? 119 : 113) : (hd ? 135 : 129)));
                auto r = channel(luma, coefficient(v, full ? (hd ? 101 : 90) : (hd ? 115 : 102)));
                auto g = channel(luma, _mm_add_epi16(coefficient(u, full ? (hd ? -12 : -22) : (hd ? -14 : -25)),
                                                    coefficient(v, full ? (hd ? -30 : -46) : (hd ? -34 : -52))));
                auto bg = _mm_unpacklo_epi8(b, g), ra = _mm_unpacklo_epi8(r, _mm_set1_epi8(-1));
                BYTE tail[32];
                BYTE* at = n == 8 ? dst + col * 4 : tail;
                _mm_storeu_si128((__m128i*)at, _mm_unpacklo_epi16(bg, ra));
                _mm_storeu_si128((__m128i*)(at + 16), _mm_unpackhi_epi16(bg, ra));
                if (n < 8) memcpy(dst + col * 4, tail, n * 4);
            }
        }
    }

    HRESULT copy(IMFSample* sample, int& gpu) {
        ComPtr<IMFMediaBuffer> buffer;
        CHECK(sample->GetBufferByIndex(0, &buffer));
        ComPtr<IMFDXGIBuffer> dxgi;
        if (SUCCEEDED(buffer.As(&dxgi))) {
            ComPtr<ID3D11Texture2D> source;
            CHECK(dxgi->GetResource(IID_PPV_ARGS(&source)));
            UINT subresource;
            CHECK(dxgi->GetSubresourceIndex(&subresource));
            D3D11_TEXTURE2D_DESC desc{};
            source->GetDesc(&desc);
            if (desc.Format != DXGI_FORMAT_NV12 || desc.Width < left + ((width+1)&~1u) ||
                desc.Height < top + height || !device) return MF_E_INVALIDMEDIATYPE;
            if (allowShared && !shared) {
                std::unique_ptr<SharedVideoSurface> candidate(new SharedVideoSurface);
                if (SUCCEEDED(candidate->open(device.Get(), context.Get(), width, height,
                                               desc.Width, desc.Height, left, top, hd, full)))
                    shared = std::move(candidate);
                else allowShared = false;
            }
            if (shared) {
                pending = sample; pendingTexture = source; pendingSlice = subresource;
                gpu = 2; return S_OK;
            }
            pixels.resize((size_t)width * height * 4);
            if (!staging) {
                desc.ArraySize = desc.MipLevels = 1; desc.BindFlags = desc.MiscFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ; desc.Usage = D3D11_USAGE_STAGING;
                CHECK(device->CreateTexture2D(&desc, nullptr, &staging));
            }
            context->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, source.Get(), subresource, nullptr);
            D3D11_MAPPED_SUBRESOURCE map{};
            CHECK(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map));
            auto y = (const BYTE*)map.pData;
            convert(y, y + (size_t)map.RowPitch * desc.Height, map.RowPitch);
            context->Unmap(staging.Get(), 0);
            gpu = 1;
        } else {
            pixels.resize((size_t)width * height * 4);
            CHECK(sample->ConvertToContiguousBuffer(buffer.ReleaseAndGetAddressOf()));
            BYTE* data; DWORD length;
            CHECK(buffer->Lock(&data, nullptr, &length));
            bool valid = stride >= left + ((width+1)&~1u) && (UINT64)stride * (rows + (rows+1)/2) <= length;
            if (valid) convert(data, data + (size_t)stride * rows, stride);
            buffer->Unlock();
            if (!valid) return MF_E_INVALIDMEDIATYPE;
            gpu = 0;
        }
        return S_OK;
    }
};

API HRESULT koko_open(int hevc, int gpu, int width, int height, int fps, Decoder** out) {
    try {
        std::unique_ptr<Decoder> decoder(new Decoder);
        CHECK(decoder->open(hevc != 0, gpu != 0, width, height, fps));
        *out = decoder.release(); return S_OK;
    } catch (const std::bad_alloc&) { return E_OUTOFMEMORY; }
}
API void koko_close(Decoder* decoder) { delete decoder; }
API LONGLONG koko_output_index(Decoder* decoder) {
    return decoder->outputTime < 0 ? -1 : decoder->outputTime / decoder->duration;
}
API void koko_enable_shared(Decoder* decoder) { decoder->allowShared = true; }
API HRESULT koko_paint(Decoder* d) {
    if (!d->shared || !d->pendingTexture) return E_UNEXPECTED;
    return d->shared->paint(d->pendingTexture.Get(), d->pendingSlice);
}
API HRESULT koko_submit(Decoder* decoder, const BYTE* data, DWORD length) {
    ComPtr<IMFSample> sample; ComPtr<IMFMediaBuffer> buffer;
    CHECK(MFCreateMemoryBuffer(length, &buffer));
    BYTE* dest; CHECK(buffer->Lock(&dest, nullptr, nullptr));
    memcpy(dest, data, length); buffer->Unlock();
    CHECK(buffer->SetCurrentLength(length)); CHECK(MFCreateSample(&sample));
    CHECK(sample->AddBuffer(buffer.Get()));
    CHECK(sample->SetSampleTime(decoder->clock)); CHECK(sample->SetSampleDuration(decoder->duration));
    CHECK(decoder->transform->ProcessInput(0, sample.Get(), 0));
    decoder->clock += decoder->duration;
    return S_OK;
}
API HRESULT koko_read(Decoder* d, BYTE** pixels, int* width, int* height, int* gpu) {
    try {
        d->pending.Reset(); d->pendingTexture.Reset();
        for (;;) {
            MFT_OUTPUT_DATA_BUFFER out{}; DWORD status;
            out.pSample = d->output.Get();
            auto hr = d->transform->ProcessOutput(0, 1, &out, &status);
            if (out.pEvents) out.pEvents->Release();
            ComPtr<IMFSample> supplied;
            if (out.pSample != d->output.Get()) supplied.Attach(out.pSample);
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_FALSE;
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) { CHECK(d->configure_output()); continue; }
            CHECK(hr);
            if (!out.pSample) return E_UNEXPECTED;
            CHECK(d->copy(out.pSample, *gpu));
            if (FAILED(out.pSample->GetSampleTime(&d->outputTime))) d->outputTime = -1;
            *pixels = *gpu == 2 ? reinterpret_cast<BYTE*>(d->shared->surface.Get()) : d->pixels.data();
            *width = d->width; *height = d->height;
            return S_OK;
        }
    } catch (const std::bad_alloc&) { return E_OUTOFMEMORY; }
}
