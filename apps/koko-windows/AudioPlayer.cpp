#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <wrl/client.h>
#include <aacdecoder_lib.h>
#include <algorithm>
#include <memory>
#include <new>

using Microsoft::WRL::ComPtr;
#define API extern "C" __declspec(dllexport)
#define CHECK(call) do { HRESULT status_ = (call); if (FAILED(status_)) return status_; } while (0)

// AudioConverter supplies either an AudioSpecificConfig or MPEG-4 descriptor
// headers around it. Consume descriptor lengths instead of searching payloads for 0x05.
static bool audio_config(BYTE*& p, int& size) {
    if (size >= 12 && !memcmp(p + 4, "esds", 4)) { p += 12; size -= 12; }
    if (size >= 6 && !memcmp(p, "\0\0\0\0", 4) && p[4] == 3) { p += 4; size -= 4; }
    while (size && (*p == 3 || *p == 4 || *p == 5)) {
        int tag = *p++, len = 0;
        --size;
        for (int i = 0;; ++i) {
            if (i == 4 || !size) return false;
            int b = *p++; --size; len = (len << 7) | (b & 127);
            if (!(b & 128)) break;
        }
        if (len > size) return false;
        size = len;
        if (tag == 5) break;
        int skip = 13;
        if (tag == 3) {
            if (size < 3) return false;
            int flags = p[2];
            skip = 3 + ((flags & 128) ? 2 : 0);
            if (flags & 64) {
                if (skip >= size) return false;
                skip += 1 + p[skip];
            }
            if (flags & 32) skip += 2;
        }
        if (skip >= size) return false;
        p += skip; size -= skip;
    }
    return size >= 2;
}

struct AudioPlayer {
    bool com = false, started = false;
    HANDLE_AACDECODER decoder = nullptr;
    ComPtr<IAudioClient> client;
    ComPtr<IAudioRenderClient> render;
    UINT32 capacity = 0;
    int packetFrames = 0;
    short tail[2] = {};
    bool splice = true;
    INT_PCM pcm[4096];

    ~AudioPlayer() {
        if (client && started) client->Stop();
        render.Reset(); client.Reset();
        if (decoder) aacDecoder_Close(decoder);
        if (com) CoUninitialize();
    }

    HRESULT open(BYTE* cookie, int size, int frames) {
        if (!audio_config(cookie, size)) return E_INVALIDARG;
        decoder = aacDecoder_Open(TT_MP4_RAW, 1);
        UINT configSize = (UINT)size;
        if (!decoder || aacDecoder_ConfigRaw(decoder, &cookie, &configSize) != AAC_DEC_OK)
            return HRESULT_FROM_WIN32(ERROR_BAD_FORMAT);
        packetFrames = frames;
        CHECK(CoInitializeEx(nullptr, COINIT_MULTITHREADED)); com = true;
        ComPtr<IMMDeviceEnumerator> devices;
        CHECK(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&devices)));
        ComPtr<IMMDevice> speaker;
        CHECK(devices->GetDefaultAudioEndpoint(eRender, eMultimedia, &speaker));
        CHECK(speaker->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, &client));
        WAVEFORMATEX format = { WAVE_FORMAT_PCM, 2, 48000, 192000, 4, 16, 0 };
        CHECK(client->Initialize(AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2000000, 0, &format, nullptr));
        CHECK(client->GetBufferSize(&capacity));
        if (capacity < (UINT)frames) return AUDCLNT_E_BUFFER_TOO_LARGE;
        return client->GetService(IID_PPV_ARGS(&render));
    }

    HRESULT reset() {
        if (started) { CHECK(client->Stop()); started = false; }
        return client->Reset();
    }

    HRESULT push(BYTE* packet, UINT size, int missing, int targetMs, int primeMs, int& queuedMs, int& delayMs, int& underrun) {
        underrun = 0;
        UINT32 padding;
        CHECK(client->GetCurrentPadding(&padding));
        if (started && !padding) {
            CHECK(reset());
            tail[0] = tail[1] = 0; splice = true; underrun = 1;
        }
        UINT32 ceiling = (std::min)(capacity, (UINT)(std::max)(80, (started ? targetMs : primeMs) + 30) * 48);
        UINT32 target = (std::min)(ceiling - packetFrames, (UINT32)(targetMs * 48));
        // Repair short holes only while the device still has sound to play and
        // the replacement fits its clock budget. Long gaps resume at live audio.
        while (missing > 0 && started && padding + packetFrames <= target) {
            auto concealed = aacDecoder_DecodeFrame(decoder, pcm, ARRAYSIZE(pcm), AACDEC_CONCEAL);
            if (!IS_OUTPUT_VALID(concealed)) break;
            BYTE* replacement;
            CHECK(render->GetBuffer(packetFrames, &replacement));
            memcpy(replacement, pcm, packetFrames * 4);
            CHECK(render->ReleaseBuffer(packetFrames, 0));
            tail[0] = pcm[packetFrames*2-2]; tail[1] = pcm[packetFrames*2-1];
            padding += packetFrames;
            --missing;
        }
        splice |= missing != 0;
        UINT remaining = size;
        if (aacDecoder_Fill(decoder, &packet, &size, &remaining) != AAC_DEC_OK || remaining != 0)
            return HRESULT_FROM_WIN32(ERROR_BAD_FORMAT);
        auto decoded = aacDecoder_DecodeFrame(decoder, pcm, ARRAYSIZE(pcm), missing != 0 ? AACDEC_INTR : 0);
        if (!IS_OUTPUT_VALID(decoded)) return HRESULT_FROM_WIN32(ERROR_BAD_FORMAT);
        auto format = aacDecoder_GetStreamInfo(decoder);
        if (format->sampleRate != 48000 || format->numChannels != 2 || format->frameSize != packetFrames)
            return HRESULT_FROM_WIN32(ERROR_BAD_FORMAT);
        delayMs = (int)(format->outputDelay / 48);
        CHECK(client->GetCurrentPadding(&padding));
        if (padding + packetFrames > ceiling) {
            // Preserve the sound already playing. A burst or a shrinking target should
            // never purge the endpoint and leave the device silent while it primes again.
            queuedMs = padding / 48; splice = true;
            return S_FALSE;
        }
        // Follow the source/device clocks gradually. Never grow delay by retaining late packets.
        int frames = packetFrames;
        if (started) {
            int limit = packetFrames / 50;
            frames += std::clamp(((int)target - (int)padding) / 32, -limit, limit);
        }
        frames = (std::min)(frames, (int)(ceiling - padding));
        BYTE* buffer;
        CHECK(render->GetBuffer(frames, &buffer));
        if (frames == packetFrames) memcpy(buffer, pcm, frames * 4);
        else {
            short* dest = reinterpret_cast<short*>(buffer);
            for (int i = 0; i < frames; ++i) {
                int pos = i * (packetFrames - 1), lo = pos / (frames - 1), rem = pos % (frames - 1);
                int hi = (std::min)(lo + 1, packetFrames - 1);
                for (int ch = 0; ch < 2; ++ch)
                    *dest++ = (short)(pcm[lo*2+ch] + (pcm[hi*2+ch] - pcm[lo*2+ch]) * rem / (frames - 1));
            }
        }
        auto samples = reinterpret_cast<short*>(buffer);
        if (splice) {
            int fade = (std::min)(frames, 96);
            for (int i = 0; i < fade; ++i)
                for (int ch = 0; ch < 2; ++ch)
                    samples[2*i+ch] = (short)((samples[2*i+ch]*i + tail[ch]*(fade-i)) / fade);
            splice = false;
        }
        tail[0] = samples[2*frames-2]; tail[1] = samples[2*frames-1];
        CHECK(render->ReleaseBuffer(frames, 0));
        UINT32 startup = (std::min)(ceiling - packetFrames, (UINT32)(primeMs * 48));
        if (!started && padding + frames >= startup) { CHECK(client->Start()); started = true; }
        queuedMs = (padding + frames) / 48;
        return S_OK;
    }
};

API HRESULT koko_audio_open(BYTE* cookie, int size, int frames, AudioPlayer** result) {
    if (size < 2 || size > 4096 || (frames != 480 && frames != 512 && frames != 960 && frames != 1024)) return E_INVALIDARG;
    std::unique_ptr<AudioPlayer> player(new (std::nothrow) AudioPlayer);
    if (!player) return E_OUTOFMEMORY;
    CHECK(player->open(cookie, size, frames));
    *result = player.release(); return S_OK;
}
API HRESULT koko_audio_push(AudioPlayer* player, BYTE* packet, int size, int missing, int targetMs, int primeMs, int* queuedMs, int* delayMs, int* underrun) {
    if (size <= 0 || size > 16384 || targetMs < 10 || primeMs < targetMs || primeMs > 160 || missing < -1 || missing > 2)
        return E_INVALIDARG;
    return player->push(packet, size, missing, targetMs, primeMs, *queuedMs, *delayMs, *underrun);
}
API void koko_audio_close(AudioPlayer* player) { delete player; }
