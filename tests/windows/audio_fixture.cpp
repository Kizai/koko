// Create quiet stereo AAC packets in KoKo's wire format using the build's FDK source.
#include <aacenc_lib.h>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <vector>

static void be32(FILE* out, unsigned n) {
    unsigned char bytes[] = {(unsigned char)(n>>24), (unsigned char)(n>>16), (unsigned char)(n>>8), (unsigned char)n};
    fwrite(bytes, 1, 4, out);
}
static void check(AACENC_ERROR err) { if (err != AACENC_OK) std::exit(2); }
int main(int argc, char** argv) {
    if (argc != 4) return 1;
    const bool eld = atoi(argv[1]) == 39;
    HANDLE_AACENCODER enc = nullptr;
    check(aacEncOpen(&enc, 0, 2));
    check(aacEncoder_SetParam(enc, AACENC_AOT, eld ? 39 : 2));
    check(aacEncoder_SetParam(enc, AACENC_SAMPLERATE, 48000));
    check(aacEncoder_SetParam(enc, AACENC_CHANNELMODE, MODE_2));
    check(aacEncoder_SetParam(enc, AACENC_BITRATE, atoi(argv[3])));
    check(aacEncoder_SetParam(enc, AACENC_TRANSMUX, TT_MP4_RAW));
    if (eld) check(aacEncoder_SetParam(enc, AACENC_GRANULE_LENGTH, 480));
    check(aacEncEncode(enc, nullptr, nullptr, nullptr, nullptr));
    AACENC_InfoStruct info{};
    check(aacEncInfo(enc, &info));
    FILE* out = fopen(argv[2], "wb");
    if (!out) return 3;
    be32(out, 15 + info.confSize); fputc(5,out);
    fwrite(eld ? "aace" : "aac ",1,4,out); be32(out,48000);
    fputc(0,out); fputc(2,out); be32(out,info.frameLength); fwrite(info.confBuf,1,info.confSize,out);
    int count = info.frameLength * 2;
    std::vector<short> pcm(count);
    unsigned char coded[4096];
    void *src = pcm.data(), *dst = coded;
    int inId = IN_AUDIO_DATA, outId = OUT_BITSTREAM_DATA, inSize = count*2, outSize = sizeof(coded), two = 2, one = 1;
    AACENC_BufDesc input{1,&src,&inId,&inSize,&two}, output{1,&dst,&outId,&outSize,&one};
    AACENC_InArgs in{}; in.numInSamples = count;
    unsigned seq = 0;
    for (int block = 0; block < 200; ++block) {
        for (int i = 0; i < count/2; ++i) {
            const double t = (block * info.frameLength + i) / 48000.0;
            pcm[i*2] = (short)(160 * sin(t * 440 * 6.2831853));
            pcm[i*2+1] = (short)(160 * sin(t * 660 * 6.2831853));
        }
        AACENC_OutArgs encoded{};
        check(aacEncEncode(enc,&input,&output,&in,&encoded));
        if (!encoded.numOutBytes) continue;
        be32(out, 5+encoded.numOutBytes); fputc(6,out); be32(out, seq++);
        fwrite(coded,1,encoded.numOutBytes,out);
    }
    fclose(out); aacEncClose(&enc);
    return seq > 50 ? 0 : 4;
}
