using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace KoKo.WindowsApp
{
    sealed class RemoteAudio
    {
        [DllImport("KoKo.Audio.dll")] static extern int koko_audio_open(byte[] cookie, int size, int frames, out IntPtr player);
        [DllImport("KoKo.Audio.dll")] static extern int koko_audio_push(IntPtr player, byte[] data, int size, int missing, int targetMs, int primeMs, out int queuedMs, out int decoderMs, out int underrun);
        [DllImport("KoKo.Audio.dll")] static extern void koko_audio_close(IntPtr player);
        readonly Func<RemoteVideo.ClockAnchor> videoClock;
        public volatile string Format;
        public volatile bool Datagrams;
        public volatile int QueuedMs, Kbps, Underruns, Dropped;
        public volatile int SkewMs = int.MinValue;

        public RemoteAudio(Func<RemoteVideo.ClockAnchor> clock) { videoClock = clock; }

        static void Check(int result) {
            if (result < 0) throw new IOException("Windows 音频输出 0x" + result.ToString("X8"));
        }

        static void CloseInput(Helper helper) {
            try { helper.CloseInput().GetAwaiter().GetResult(); } catch (IOException) { }
        }

        public void Receive(string key, string host, string address, CancellationToken token)
        {
            using (var helper = new Helper("koko-agent", "remote-audio", key, host, address))
            using (var deadline = new Timer(_ => helper.Interrupt(), null, Timeout.Infinite, Timeout.Infinite))
            using (token.Register(() => { deadline.Change(1500, Timeout.Infinite); CloseInput(helper); }))
            {
                IntPtr player = IntPtr.Zero;
                var input = helper.Output.BaseStream;
                byte[] header = new byte[5], sequence = new byte[4], packet = new byte[16384];
                int frames = 0;
                uint anchorSequence = 0, previous = 0;
                bool first = true, marker = false, skipped = false;
                long audioPts = -1, previousArrival = 0, lastAlignment = 0;
                int alignedTarget = 30, decoderMs = 0;
                long rateStart = 0, rateBytes = 0;
                double transit = 0, jitterReserve = 0, minimumTransit = 0, repairReserve = 0;
                long transitWindow = 0;
                string formatName = null;
                try {
                    while (!token.IsCancellationRequested) {
                        RemoteVideo.Read(input, header, 5);
                        int length = RemoteVideo.U32(header, 0) - 1;
                        if (length < 0 || length > packet.Length) throw new InvalidDataException("音频记录长度无效");
                        int kind = header[4];
                        if (kind == 6) {
                            if (length <= 4 || player == IntPtr.Zero) throw new InvalidDataException("缺少音频格式");
                            RemoteVideo.Read(input, sequence, 4);
                            uint number = unchecked((uint)RemoteVideo.U32(sequence, 0));
                            RemoteVideo.Read(input, packet, length - 4);
                            uint advance = unchecked(number - previous);
                            bool gap = !first && advance != 1;
                            double duration = frames / 48.0;
                            if (marker) { anchorSequence = number; marker = false; }
                            int target = 30;
                            double? videoLead = null;
                            long arrival = Stopwatch.GetTimestamp();
                            double spacingMs = (arrival - previousArrival) * 1000.0 / Stopwatch.Frequency;
                            // The minimum transit time is our local reference even on hosts
                            // without timestamps. A QUIC retransmission creates a pause followed
                            // by a burst. Track excess delay independently of the video clock.
                            if (!first && advance > 0 && advance < 10000 && spacingMs < 1200) {
                                repairReserve *= Math.Exp(-spacingMs / 8000);
                                transit = Math.Max(0, transit + spacingMs - advance * duration);
                                minimumTransit = Math.Min(minimumTransit, transit);
                                if (arrival - transitWindow >= 2 * Stopwatch.Frequency) {
                                    // The source can pause while the Mac is silent, or change
                                    // routes. Relearn the baseline after a sustained change.
                                    transit -= minimumTransit;
                                    minimumTransit = transit; transitWindow = arrival;
                                }
                                jitterReserve = Math.Max(Math.Min(95, transit),
                                    jitterReserve * Math.Exp(-spacingMs / 4000));
                            } else {
                                transit = jitterReserve = minimumTransit = repairReserve = 0; transitWindow = arrival;
                            }
                            first = false; previous = number; previousArrival = arrival;
                            rateBytes += length - 4;
                            if (rateStart == 0) rateStart = arrival;
                            if (arrival - rateStart >= Stopwatch.Frequency) {
                                Kbps = (int)Math.Round(rateBytes * 0.008 * Stopwatch.Frequency / (arrival - rateStart));
                                rateStart = arrival; rateBytes = 0;
                            }
                            if (lastAlignment != 0) {
                                // A display handover temporarily removes the video clock. Let the
                                // audio already queued keep playing. On a static desktop return
                                // to the low-delay target gradually, without clearing the endpoint.
                                double seconds = (arrival - lastAlignment) / (double)Stopwatch.Frequency;
                                target = (int)(alignedTarget + Math.Sign(30 - alignedTarget) *
                                    Math.Min(Math.Abs(30 - alignedTarget), Math.Max(0, seconds - 4) * 8));
                            }
                            var clock = videoClock();
                            if (audioPts >= 0 && clock != null) {
                                double age = (Stopwatch.GetTimestamp() - clock.Presented) * 1000.0 / Stopwatch.Frequency;
                                uint distance = unchecked(number - anchorSequence);
                                if (age < 1500 && distance < 150) {
                                    double lead = (audioPts - (double)clock.PtsUs) / 1000 +
                                        distance * (frames / 48.0) - age;
                                    videoLead = lead;
                                    target = (int)Math.Max(20, Math.Min(160, lead - decoderMs));
                                    alignedTarget = target; lastAlignment = arrival;
                                }
                            }
                            if ((transit > 120 || (videoLead.HasValue && videoLead.Value < -90)) &&
                                spacingMs < duration * 0.5) {
                                skipped = true; Dropped++; continue;
                            }
                            // Reserve just enough for the recent delivery variation. Late
                            // packets have already consumed part of that reserve in flight.
                            int missing = gap || skipped ? -1 : 0;
                            if (gap && !skipped && advance >= 2 && advance <= 3 && videoLead.GetValueOrDefault() >= -40)
                                missing = (int)advance - 1;
                            if (missing > 0) repairReserve = duration;
                            double reserve = 22 + jitterReserve + repairReserve;
                            target = Math.Max(target, (int)Math.Max(20, reserve - transit));
                            // On restart an empty device needs the entire reserve again.
                            int prime = Math.Max(target, (int)reserve);
                            int queued, underrun;
                            int result = koko_audio_push(player, packet, length - 4, missing,
                                target, prime, out queued, out decoderMs, out underrun);
                            Check(result);
                            skipped = false;
                            QueuedMs = queued; Format = formatName;
                            Underruns += underrun;
                            if (underrun != 0) repairReserve = duration;
                            if (result == 1) { Dropped++; continue; }
                            // Decoder lookahead delays audible content beyond the start of
                            // this WASAPI packet. Hardware display/speaker latency is unknown.
                            double delta = queued - duration + decoderMs - videoLead.GetValueOrDefault();
                            SkewMs = videoLead.HasValue && Math.Abs(delta) < 2000 ? (int)Math.Round(delta) : int.MinValue;
                            continue;
                        }
                        RemoteVideo.Read(input, packet, length);
                        if (kind == 3) throw new IOException(Encoding.UTF8.GetString(packet, 0, length));
                        if (kind == 10) {
                            var info = Wire.Read<Dictionary<string, object>>(Encoding.UTF8.GetString(packet, 0, length));
                            object value;
                            if (info.TryGetValue("audioDatagrams", out value)) Datagrams = Object.Equals(value, true);
                            if (info.TryGetValue("audioPTSUs", out value)) { audioPts = Convert.ToInt64(value); marker = true; }
                        }
                        if (kind != 5) continue;
                        if (length <= 14 || length > 4110) throw new InvalidDataException("音频格式头无效");
                        string codec = Encoding.ASCII.GetString(packet, 0, 4);
                        frames = RemoteVideo.U32(packet, 10);
                        if (RemoteVideo.U32(packet, 4) != 48000 || packet[8] != 0 || packet[9] != 2 ||
                            !((codec == "aace" && (frames == 480 || frames == 512 || frames == 960 || frames == 1024)) || (codec == "aac " && frames == 1024)))
                            throw new InvalidDataException("不支持的远端音频格式");
                        byte[] cookie = new byte[length - 14];
                        Buffer.BlockCopy(packet, 14, cookie, 0, cookie.Length);
                        if (player != IntPtr.Zero) { koko_audio_close(player); player = IntPtr.Zero; }
                        Check(koko_audio_open(cookie, cookie.Length, frames, out player));
                        first = true; marker = skipped = false; audioPts = -1; lastAlignment = 0;
                        formatName = codec == "aace" ? "AAC-ELD" : "AAC-LC";
                    }
                } finally {
                    if (player != IntPtr.Zero) koko_audio_close(player);
                    CloseInput(helper);
                    if (!helper.Process.WaitForExit(1500)) helper.Interrupt();
                }
            }
        }
    }
}
