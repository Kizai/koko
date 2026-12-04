#pragma once
#include <d3d9.h>
#include <dxgi1_2.h>

// WPF consumes an IDirect3DSurface9. Open a shareable D3D9Ex render target on
// the decoder's adapter so the D3D11 video processor can write into it directly.
struct SharedVideoSurface {
    ComPtr<IDirect3DSurface9> surface;
    ComPtr<ID3D11VideoDevice> video;
    ComPtr<ID3D11VideoContext> context;
    ComPtr<ID3D11VideoProcessorEnumerator> formats;
    ComPtr<ID3D11VideoProcessor> processor;
    ComPtr<ID3D11VideoProcessorOutputView> output;
    ComPtr<IDXGIDevice2> queue;
    HANDLE completed = nullptr;
    ~SharedVideoSurface() { if (completed) CloseHandle(completed); }

    HRESULT open(ID3D11Device* device, ID3D11DeviceContext* immediate, UINT w, UINT h,
                 UINT inputWidth, UINT inputHeight, UINT left, UINT top, bool hd, bool full) {
        CHECK(device->QueryInterface(IID_PPV_ARGS(&queue)));
        ComPtr<IDXGIAdapter> adapter;
        CHECK(queue->GetAdapter(&adapter));
        DXGI_ADAPTER_DESC desc{};
        CHECK(adapter->GetDesc(&desc));
        ComPtr<IDirect3D9Ex> nine;
        CHECK(Direct3DCreate9Ex(D3D_SDK_VERSION, &nine));
        UINT index = 0;
        for (; index < nine->GetAdapterCount(); ++index) {
            LUID id{};
            if (SUCCEEDED(nine->GetAdapterLUID(index, &id)) &&
                id.HighPart == desc.AdapterLuid.HighPart && id.LowPart == desc.AdapterLuid.LowPart) break;
        }
        if (index == nine->GetAdapterCount()) return DXGI_ERROR_NOT_FOUND;
        D3DPRESENT_PARAMETERS window{};
        window.Windowed = TRUE; window.SwapEffect = D3DSWAPEFFECT_DISCARD;
        window.hDeviceWindow = GetDesktopWindow();
        window.BackBufferWidth = window.BackBufferHeight = 1;
        ComPtr<IDirect3DDevice9Ex> presenter;
        CHECK(nine->CreateDeviceEx(index, D3DDEVTYPE_HAL, window.hDeviceWindow,
            D3DCREATE_MULTITHREADED | D3DCREATE_FPU_PRESERVE | D3DCREATE_HARDWARE_VERTEXPROCESSING,
            &window, nullptr, &presenter));
        HANDLE shared = nullptr;
        ComPtr<IDirect3DTexture9> target;
        CHECK(presenter->CreateTexture(w, h, 1, D3DUSAGE_RENDERTARGET, D3DFMT_A8R8G8B8,
            D3DPOOL_DEFAULT, &target, &shared));
        CHECK(target->GetSurfaceLevel(0, &surface));
        ComPtr<ID3D11Texture2D> texture;
        CHECK(device->OpenSharedResource(shared, IID_PPV_ARGS(&texture)));
        CHECK(device->QueryInterface(IID_PPV_ARGS(&video)));
        CHECK(immediate->QueryInterface(IID_PPV_ARGS(&context)));
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC content{};
        content.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        content.InputWidth = inputWidth; content.InputHeight = inputHeight;
        content.OutputWidth = w; content.OutputHeight = h;
        content.InputFrameRate = content.OutputFrameRate = {60, 1};
        content.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        CHECK(video->CreateVideoProcessorEnumerator(&content, &formats));
        CHECK(video->CreateVideoProcessor(formats.Get(), 0, &processor));
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC view{};
        view.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        CHECK(video->CreateVideoProcessorOutputView(texture.Get(), formats.Get(), &view, &output));
        RECT src = {(LONG)left,(LONG)top,(LONG)(left+w),(LONG)(top+h)};
        RECT dst = {0,0,(LONG)w,(LONG)h};
        context->VideoProcessorSetStreamSourceRect(processor.Get(), 0, TRUE, &src);
        context->VideoProcessorSetStreamDestRect(processor.Get(), 0, TRUE, &dst);
        context->VideoProcessorSetStreamAutoProcessingMode(processor.Get(), 0, FALSE);
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE color{};
        color.YCbCr_Matrix = hd ? 1 : 0;
        color.Nominal_Range = full ? D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255 : D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
        context->VideoProcessorSetStreamColorSpace(processor.Get(), 0, &color);
        color.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
        context->VideoProcessorSetOutputColorSpace(processor.Get(), &color);
        completed = CreateEvent(nullptr, FALSE, FALSE, nullptr);
        return completed ? S_OK : HRESULT_FROM_WIN32(GetLastError());
    }

    HRESULT paint(ID3D11Texture2D* source, UINT slice) {
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC desc{};
        desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        desc.Texture2D.ArraySlice = slice;
        ComPtr<ID3D11VideoProcessorInputView> input;
        CHECK(video->CreateVideoProcessorInputView(source, formats.Get(), &desc, &input));
        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE; stream.pInputSurface = input.Get();
        CHECK(context->VideoProcessorBlt(processor.Get(), output.Get(), 0, 1, &stream));
        // The WPF compositor is a different D3D device. Finish the write before
        // unlocking its D3DImage; otherwise it can sample a partially updated frame.
        CHECK(queue->EnqueueSetEvent(completed));
        return WaitForSingleObject(completed, 2000) == WAIT_OBJECT_0 ? S_OK : DXGI_ERROR_DEVICE_HUNG;
    }
};
