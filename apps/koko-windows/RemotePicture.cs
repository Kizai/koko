using System;
using System.Diagnostics;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;

namespace KoKo.WindowsApp
{
    sealed partial class RemoteWindow
    {
        bool supportsVideo;
        bool videoFeedback = true, showingVideo;
        readonly Stopwatch previewRetry = new Stopwatch();
        D3DImage gpuImage;
        WriteableBitmap videoBitmap;
        uint? pictureDisplay, previewDisplay;
        int maxVideoEdge = 4096, videoGeneration, videoAttempt;
        RemoteVideo video;
        Task<string> receiver;
        CancellationTokenSource videoCancel;
        TaskCompletionSource<bool> videoChanged;
        string videoFailure;
        readonly Stopwatch rateWindow = Stopwatch.StartNew();
        long previousFrames, previousBytes, previousDecoded, previousTicks, jpegFrames, jpegBytes;

        int Edge(Display display)
        {
            int native = Math.Max(display.Width, display.Height);
            int limit = supportsVideo ? maxVideoEdge : 4096;
            int cap = new[] { limit, 1280, 1920, 2560, 3840 }[resolution.SelectedIndex];
            return Math.Max(320, Math.Min(Math.Min(cap, limit), native));
        }

        void UpdateSourceSize()
        {
            var display = Selected;
            var source = display == null ? "—" : display.Width + " × " + display.Height;
            At<TextBlock>("SourceSize").Text = source;
            At<TextBlock>("SourceHint").Text = display == null ? "正在读取屏幕尺寸…" : "被控屏幕  " + source +
                (Math.Max(display.Width, display.Height) > maxVideoEdge ? "   ·   此版本长边上限 " + maxVideoEdge : "");
        }

        void StopVideo()
        {
            showingVideo = false;
            videoGeneration++;
            if (videoChanged != null) { videoChanged.TrySetResult(true); videoChanged = null; }
            if (videoCancel != null)
            {
                var stopping = videoCancel;
                stopping.Cancel();
                receiver.ContinueWith(_ => stopping.Dispose(), TaskScheduler.Default);
            }
            videoCancel = null; receiver = null; video = null;
        }

        void ResetVideo()
        {
            StopVideo();
            videoAttempt = 0; videoFailure = null;
            previewRetry.Reset();
            ResetStats();
            UpdateSourceSize();
        }

        void ResetStats()
        {
            previousFrames = previousBytes = previousDecoded = previousTicks = jpegFrames = jpegBytes = 0;
            rateWindow.Restart();
            foreach (var field in new[] { "ReceiveRate", "Bandwidth", "Bitrate", "Codec", "Pipeline",
                "Capture", "FrameTime", "DecodeTime", "TargetRate", "LocalAddress", "Loss", "NetRtt", "Transport" })
                At<TextBlock>(field).Text = "—";
            At<TextBlock>("PeerAddress").Text = address;
            At<TextBlock>("TimingLabel").Text = "首帧耗时";
            At<TextBlock>("Latency").Text = "网络";
            At<Button>("Network").Foreground = Brushes.DimGray;
        }

        void UpdateRates(long framesRead, long bytesRead)
        {
            var seconds = rateWindow.Elapsed.TotalSeconds;
            if (seconds < 1) return;
            At<TextBlock>("ReceiveRate").Text = ((framesRead - previousFrames) / seconds).ToString("0.0") + " fps";
            At<TextBlock>("Bandwidth").Text = Mbps((bytesRead - previousBytes) * 8 / seconds);
            if (video != null)
            {
                long decoded = Interlocked.Read(ref video.DecodedFrames), ticks = Interlocked.Read(ref video.DecodeTicks);
                At<TextBlock>("DecodeTime").Text = decoded > previousDecoded ?
                    ((ticks - previousTicks) * 1000.0 / Stopwatch.Frequency / (decoded - previousDecoded)).ToString("0.0") + " ms" : "—";
                previousDecoded = decoded; previousTicks = ticks;
            }
            previousFrames = framesRead; previousBytes = bytesRead; rateWindow.Restart();
        }

        static string Mbps(double bits) { return (bits / 1000000).ToString("0.00") + " Mbps"; }

        async Task PreviewSwitch(Display display)
        {
            // The display-list channel is already connected. This single small JPEG races
            // the independent full-quality subscription without queuing extra captures.
            int generation = videoGeneration;
            try {
                var reply = await frames.Request(new { action = "capture", display = display.Id,
                    edge = 960, quality = 60, format = "jpeg", cursor = includeHostCursor });
                if (generation != videoGeneration || ending || pictureDisplay == display.Id || reply.Text("status") != "image") return;
                var preview = await Decode(Convert.FromBase64String(reply.Text("image")));
                if (generation != videoGeneration || ending || pictureDisplay == display.Id) return;
                image.Source = preview;
                pictureDisplay = display.Id;
                info.Text = display.Name + " · 正在接入高清画面";
            } catch (System.IO.IOException) { } // The video stream can still present the first frame.
              catch (FormatException) { }
              catch (NotSupportedException) { }
        }

        void StartVideo(Display display)
        {
            int generation = videoGeneration, fps = targetFps;
            int edge = Edge(display), requestedQuality = quality;
            double scale = Math.Min(1.0, edge / (double)Math.Max(display.Width, display.Height));
            int width = Math.Max(2, (int)(display.Width * scale) & ~1);
            int height = Math.Max(2, (int)(display.Height * scale) & ~1);
            // Pixels belong to the MF decoder until the next read. Synchronous dispatch
            // bounds presentation to one pending frame and releases the native buffer promptly.
            int lastWidth = 0, lastHeight = 0;
            var stream = new RemoteVideo(width, height, fps, (pixels, w, h, sharedDecoder) =>
                Dispatcher.Invoke(new Action(() => {
                    if (generation != videoGeneration || ending) return;
                    if (sharedDecoder != IntPtr.Zero)
                    {
                        if (gpuImage == null) gpuImage = new D3DImage();
                        gpuImage.Lock();
                        try {
                            gpuImage.SetBackBuffer(D3DResourceType.IDirect3DSurface9, pixels, true);
                            RemoteVideo.PaintShared(sharedDecoder);
                            gpuImage.AddDirtyRect(new Int32Rect(0, 0, w, h));
                        } finally { gpuImage.Unlock(); }
                        if (image.Source != gpuImage) image.Source = gpuImage;
                    }
                    else
                    {
                        if (videoBitmap == null || videoBitmap.PixelWidth != w || videoBitmap.PixelHeight != h)
                            videoBitmap = new WriteableBitmap(w, h, 96, 96, PixelFormats.Bgr32, null);
                        videoBitmap.WritePixels(new Int32Rect(0, 0, w, h), pixels, checked(w * h * 4), w * 4);
                        if (image.Source != videoBitmap) image.Source = videoBitmap;
                    }
                    if (lastWidth != w || lastHeight != h)
                    {
                        showingVideo = true;
                        pictureDisplay = display.Id;
                        lastWidth = w; lastHeight = h;
                        string size = w + " × " + h;
                        At<TextBlock>("FrameSize").Text = size;
                        info.Text = size + "  ·  视频流  ·  目标 " + fps + " fps";
                    }
                }), DispatcherPriority.Render));
            stream.Feedback = videoFeedback;
            video = stream;
            videoCancel = CancellationTokenSource.CreateLinkedTokenSource(cancel.Token);
            videoChanged = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
            var token = videoCancel.Token;
            bool hevc = videoAttempt == 0, gpu = videoAttempt < 2;
            bool sharedSurface = videoAttempt == 0;
            ResetStats();
            At<TextBlock>("TargetRate").Text = fps + " fps";
            info.Text = image.Source != null && pictureDisplay == null ? "正在切换到 " + display.Name :
                "正在接收视频 · " + fps + " fps";
            receiver = Task.Run(() => {
                while (!token.IsCancellationRequested) {
                    try {
                        stream.Receive(key, hostId, address, display.Id, edge, requestedQuality, hevc, gpu, sharedSurface, includeHostCursor, token);
                        return null;
                    } catch (System.IO.EndOfStreamException) {
                        if (!stream.Feedback || stream.Codec != null) return null;
                        // Retry an empty duplex subscription with the same codec and
                        // dimensions, using a request stream closed after the JSON.
                        stream.Feedback = false;
                    }
                    catch (Exception error) { return error.Message; }
                }
                return null;
            });
        }

        async Task PollVideo(Display display)
        {
            if (receiver == null) StartVideo(display);
            if (receiver.IsCompleted)
            {
                string failure = await receiver;
                // A clean EOF after presentation is a transport/host closure. Keep
                // the known working decoder and the last picture on resubscription.
                bool resume = failure == null && video.FirstFrameMs >= 0;
                if (resume) videoFeedback = video.Feedback;
                videoFailure = failure ?? "视频通道已关闭";
                StopVideo();
                if (!resume) videoAttempt++;
                if (videoAttempt >= 3) previewRetry.Restart();
                ResetStats();
                return;
            }
            var stream = video;
            if (stream.FirstFrameMs >= 0) {
                videoFeedback = stream.Feedback;
                if (previewRetry.IsRunning) {
                    ResetStats();
                    At<TextBlock>("TargetRate").Text = targetFps + " fps";
                }
                previewRetry.Reset();
                soundReady = true;
            }
            UpdateSound();
            UpdateRates(Interlocked.Read(ref stream.Frames), Interlocked.Read(ref stream.Bytes));
            if (stream.FirstFrameMs >= 0) At<TextBlock>("FrameTime").Text = stream.FirstFrameMs + " ms";
            if (stream.Rtt >= 0)
            {
                var latency = stream.Rtt == 0 ? "<1 ms" : stream.Rtt + " ms";
                At<TextBlock>("NetRtt").Text = At<TextBlock>("Latency").Text = latency;
                At<Button>("Network").Foreground = stream.Rtt < 100 ? Brushes.ForestGreen : Brushes.DarkOrange;
                At<TextBlock>("Transport").Text = stream.Direct == 1 ? "UDP 直连 · QUIC" : "QUIC 中继";
            }
            At<TextBlock>("Codec").Text = stream.Codec ?? "—";
            var encoder = stream.Encoder == "hardware" ? "硬编" : stream.Encoder == "software" ? "软编" : "—";
            At<TextBlock>("Pipeline").Text = encoder + " / " + (stream.Decoder ?? "—");
            At<TextBlock>("Capture").Text = stream.Capture ?? "—";
            At<TextBlock>("Bitrate").Text = stream.Bitrate > 0 ? Mbps(stream.Bitrate) : "—";
            At<TextBlock>("Loss").Text = stream.Loss ?? "—";
            At<TextBlock>("LocalAddress").Text = String.IsNullOrEmpty(stream.Local) ? "—" : stream.Local;
            if (stream.Loss != null) At<TextBlock>("PeerAddress").Text = String.IsNullOrEmpty(stream.Peer) ? "—" : stream.Peer;
            // Resume after the selection handler has finished replacing this subscription.
            await Task.WhenAny(videoChanged.Task, Task.Delay(200, cancel.Token));
        }
    }
}
