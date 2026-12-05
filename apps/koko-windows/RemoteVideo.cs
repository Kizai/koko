using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace KoKo.WindowsApp
{
    sealed class RemoteVideo
    {
        [DllImport("KoKo.Video.dll")] static extern long koko_output_index(IntPtr decoder);
        long nextPts = -1;
        public sealed class ClockAnchor {
            public readonly long PtsUs, Presented;
            public ClockAnchor(long pts) { PtsUs = pts; Presented = Stopwatch.GetTimestamp(); }
        }
        public volatile ClockAnchor Clock;
        [DllImport("KoKo.Video.dll")] static extern int koko_open(int hevc, int gpu, int width, int height, int fps, out IntPtr decoder);
        [DllImport("KoKo.Video.dll")] static extern int koko_submit(IntPtr decoder, byte[] sample, int length);
        [DllImport("KoKo.Video.dll")] static extern int koko_read(IntPtr decoder, out IntPtr pixels, out int width, out int height, out int gpu);
        [DllImport("KoKo.Video.dll")] static extern void koko_close(IntPtr decoder);
        [DllImport("KoKo.Video.dll")] static extern void koko_enable_shared(IntPtr decoder);
        [DllImport("KoKo.Video.dll")] static extern int koko_paint(IntPtr decoder);

        public volatile string Codec, Encoder, Capture, Decoder, Local, Peer, Loss;
        public bool Feedback = true;
        public volatile int Bitrate, FirstFrameMs = -1, Rtt = -1, Direct = -1;
        public long Frames, Bytes, DecodedFrames, DecodeTicks;
        readonly int width, height, fps;
        readonly Action<IntPtr, int, int, IntPtr> present;

        public RemoteVideo(int width, int height, int fps, Action<IntPtr, int, int, IntPtr> present)
        {
            this.width = width; this.height = height; this.fps = fps; this.present = present;
        }

        internal static int U32(byte[] b, int at)
        {
            return (b[at] << 24) | (b[at + 1] << 16) | (b[at + 2] << 8) | b[at + 3];
        }

        internal static void Read(Stream stream, byte[] buffer, int length)
        {
            for (int pos = 0; pos < length;)
            {
                int n = stream.Read(buffer, pos, length - pos);
                if (n == 0) throw new EndOfStreamException("媒体通道已关闭");
                pos += n;
            }
        }

        // The wire format uses four-byte NAL lengths. MF accepts Annex B access units.
        static int AppendNals(byte[] source, int start, int end, byte[] dest, int offset)
        {
            int count = 0;
            while (start < end)
            {
                if (end - start < 4) throw new InvalidDataException("视频 NAL 头不完整");
                int n = U32(source, start);
                if (n <= 0 || n > end - start - 4) throw new InvalidDataException("视频 NAL 长度无效");
                dest[offset] = dest[offset + 1] = dest[offset + 2] = 0; dest[offset + 3] = 1;
                Buffer.BlockCopy(source, start + 4, dest, offset + 4, n);
                start += n + 4; offset += n + 4; count++;
            }
            return count;
        }

        static void Check(int result)
        {
            if (result < 0) throw new IOException("Media Foundation 0x" + result.ToString("X8"));
        }

        public static void PaintShared(IntPtr decoder) { Check(koko_paint(decoder)); }

        static void EndSubscription(Helper helper)
        {
            try { helper.CloseInput().GetAwaiter().GetResult(); }
            catch (IOException) { } // The helper may already have closed its end of stdin.
        }

        void Metadata(byte kind, byte[] bytes, int end)
        {
            var data = Wire.Read<Dictionary<string, object>>(Encoding.UTF8.GetString(bytes, 1, end - 1));
            object value;
            if (kind == 11)
            {
                Local = data.Text("local"); Peer = data.Text("peer");
                long sent = Convert.ToInt64(data["sent"]), lost = Convert.ToInt64(data["lost"]);
                Loss = sent > 0 ? (100.0 * lost / sent).ToString("0.00") + "%" : "—";
                return;
            }
            if (data.ContainsKey("capture")) Capture = data.Text("capture");
            if (data.TryGetValue("videoPTSUs", out value)) nextPts = Convert.ToInt64(value);
            if (data.ContainsKey("encoder")) Encoder = data.Text("encoder");
            if (data.TryGetValue("bitrate", out value)) Bitrate = Convert.ToInt32(value);
        }

        public void Receive(string key, string host, string address, uint display, int edge, int quality,
            bool hevc, bool gpu, bool shared, bool cursor, CancellationToken token)
        {
            var clock = Stopwatch.StartNew();
            if (hevc)
            {
                IntPtr probe;
                hevc = koko_open(1, gpu ? 1 : 0, width, height, fps, out probe) >= 0;
                if (hevc) koko_close(probe);
            }
            token.ThrowIfCancellationRequested();
            var settings = new { action = "video", display, edge, quality, fps, feedback = Feedback, audio = false, hevc, chroma444 = false, cursor };
            using (var helper = new Helper("koko-agent", "remote-video-stats", key, host, address, Wire.Write(settings)))
            using (var stopTimeout = new Timer(_ => helper.Interrupt(), null, Timeout.Infinite, Timeout.Infinite))
            using (token.Register(() => {
                stopTimeout.Change(1500, Timeout.Infinite);
                EndSubscription(helper);
            }))
            using (var timeout = new Timer(_ => helper.Interrupt(), null, 12000, Timeout.Infinite))
            {
                IntPtr decoder = IntPtr.Zero;
                long submitted = 0, anchorIndex = -1, anchorPts = -1;
                byte[] header = new byte[4], packet = new byte[0], prefix = null, sample = new byte[0];
                var stream = helper.Output.BaseStream;
                try
                {
                    while (!token.IsCancellationRequested)
                    {
                        Read(stream, header, 4);
                        int end = U32(header, 0);
                        if (end < 1 || end > 8 * 1024 * 1024) throw new InvalidDataException("视频记录长度无效");
                        if (packet.Length < end) packet = new byte[end];
                        Read(stream, packet, end);
                        byte kind = packet[0];
                        if (kind == 4 && end == 10)
                        {
                            Rtt = U32(packet, 5); Direct = packet[9]; continue;
                        }
                        if (kind == 10 || kind == 11) { Metadata(kind, packet, end); continue; }
                        if (kind == 3) throw new IOException(Encoding.UTF8.GetString(packet, 1, end - 1));
                        if (kind == 1 || kind == 8)
                        {
                            bool isHEVC = kind == 8;
                            int start = isHEVC ? 5 : 1;
                            if (end <= start) throw new InvalidDataException("缺少视频参数集");
                            prefix = new byte[end - start];
                            int count = AppendNals(packet, start, end, prefix, 0);
                            if (isHEVC ? count < 3 || count != U32(packet, 1) : count != 2)
                                throw new InvalidDataException("视频参数集无效");
                            if (decoder != IntPtr.Zero) { koko_close(decoder); decoder = IntPtr.Zero; }
                            Check(koko_open(isHEVC ? 1 : 0, gpu ? 1 : 0, width, height, fps, out decoder));
                            submitted = 0; anchorIndex = nextPts = -1; Clock = null;
                            if (shared) koko_enable_shared(decoder);
                            Codec = isHEVC ? "H.265" : "H.264";
                            continue;
                        }
                        int payload = kind == 9 ? 6 : kind == 7 ? 9 : kind == 2 ? 1 : -1;
                        if (payload < 0) continue;
                        if (end <= payload || decoder == IntPtr.Zero) throw new InvalidDataException("视频帧缺少格式信息");
                        Interlocked.Increment(ref Frames);
                        Interlocked.Add(ref Bytes, end - payload);
                        int offset = prefix == null ? 0 : prefix.Length;
                        int length = offset + end - payload;
                        if (sample.Length < length) sample = new byte[length];
                        if (prefix != null) { Buffer.BlockCopy(prefix, 0, sample, 0, offset); prefix = null; }
                        AppendNals(packet, payload, end, sample, offset);
                        var started = Stopwatch.GetTimestamp();
                        Check(koko_submit(decoder, sample, length));
                        if (nextPts >= 0) { anchorIndex = submitted; anchorPts = nextPts; nextPts = -1; }
                        submitted++;
                        while (!token.IsCancellationRequested)
                        {
                            IntPtr pixels; int w, h, hardware;
                            int result = koko_read(decoder, out pixels, out w, out h, out hardware);
                            Check(result);
                            if (result == 1) {
                                Interlocked.Add(ref DecodeTicks, Stopwatch.GetTimestamp() - started);
                                break;
                            }
                            Decoder = hardware == 2 ? "D3D11 硬解直出" : hardware == 1 ? "D3D11 硬解" : "Media Foundation 软件";
                            present(pixels, w, h, hardware == 2 ? decoder : IntPtr.Zero);
                            if (anchorIndex >= 0 && koko_output_index(decoder) == anchorIndex) {
                                Clock = new ClockAnchor(anchorPts); anchorIndex = -1;
                            }
                            Interlocked.Add(ref DecodeTicks, Stopwatch.GetTimestamp() - started);
                            Interlocked.Increment(ref DecodedFrames);
                            started = Stopwatch.GetTimestamp();
                            if (FirstFrameMs < 0)
                            {
                                timeout.Change(Timeout.Infinite, Timeout.Infinite);
                                FirstFrameMs = (int)clock.ElapsedMilliseconds;
                            }
                        }
                    }
                }
                finally
                {
                    if (decoder != IntPtr.Zero) koko_close(decoder);
                    // EOF lets the agent close QUIC and releases the host's video slot
                    // immediately when the viewer selects another display or frame rate.
                    EndSubscription(helper);
                    if (!helper.Process.WaitForExit(1500)) helper.Interrupt();
                }
            }
        }
    }
}
