using System;
using System.Collections;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Reflection;
using System.Windows.Markup;
using System.Windows.Shell;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;

namespace KoKo.WindowsApp
{
    sealed partial class RemoteWindow : Window
    {
        sealed class Display
        {
            public uint Id;
            public int Width, Height;
            public string Name { get; set; }
            public string Caption { get; set; }
        }

        readonly string key, hostId, address;
        readonly bool includeHostCursor;
        readonly Action<string> notify;
        readonly CancellationTokenSource cancel = new CancellationTokenSource();
        readonly Grid layout;
        readonly ListBox monitors, resolution, displayChoices, frameRate;
        int targetFps = 60;
        readonly CheckBox view;
        readonly TextBlock info, clipboardNotice;
        readonly Border surface;
        readonly Image image;
        readonly TextBox textBox;
        readonly Button sendText;
        Button openPanelButton;
        bool refreshRequested, fullScreen;
        WindowState beforeFullScreen;
        WindowChrome decoratedChrome;
        readonly HashSet<int> localShortcuts = new HashSet<int>();
        readonly DispatcherTimer flush = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(16) };
        readonly List<object> queued = new List<object>();
        readonly HashSet<int> keys = new HashSet<int>();
        readonly HashSet<int> clipboardKeys = new HashSet<int>();
        CommandChannel frames, input;
        Dictionary<string, int> keyboard;
        HwndSource hwnd;
        object move;
        uint queuedDisplay;
        bool sending, ending, canClose;
        bool clipboardStream, clipboardBusy;
        int quality = 75;

        [DllImport("user32.dll")]
        static extern short GetKeyState(int key);

        public RemoteWindow(string title, string key, string hostId, string address, bool viewOnly, Action<string> notify, string peerOS = null)
        {
            this.key = key; this.hostId = hostId; this.address = address; this.notify = notify;
            // Direct invites can omit the OS. Keep the local pointer alone when the peer might be a Mac.
            includeHostCursor = peerOS == "windows";
            Title = title + " · KoKo 远程桌面";
            Width = 1080; Height = 720; MinWidth = 680; MinHeight = 450;
            WindowStartupLocation = WindowStartupLocation.CenterScreen;
            FontFamily = new FontFamily("Segoe UI, Microsoft YaHei UI"); FontSize = 14;
            Icon = MainApp.BrandIcon();
            WindowChrome.SetWindowChrome(this, new WindowChrome {
                CaptionHeight = 38, ResizeBorderThickness = SystemParameters.WindowResizeBorderThickness,
                GlassFrameThickness = new Thickness(0), CornerRadius = new CornerRadius(0), UseAeroCaptionButtons = false
            });
            using (var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("RemoteSession.xaml"))
                layout = (Grid)XamlReader.Load(stream);
            Content = layout;
            BindSound();
            At<Image>("SessionLogo").Source = Icon;
            At<Button>("ChooseKeyboard").Visibility = peerOS == "windows" ? Visibility.Collapsed : Visibility.Visible;
            FontSize = 13;
            surface = At<Border>("Surface");
            image = At<Image>("Picture");
            view = At<CheckBox>("WatchOnly");
            view.IsChecked = viewOnly;
            monitors = At<ListBox>("Monitors");
            displayChoices = At<ListBox>("DisplayChoices");
            resolution = At<ListBox>("Resolution");
            resolution.ItemsSource = new[] { "原尺寸", "720P", "1080P", "2K", "4K" };
            resolution.SelectedIndex = 0;
            resolution.SelectionChanged += (s, e) => ResetVideo();
            frameRate = At<ListBox>("FrameRate");
            frameRate.ItemsSource = new[] { 30, 60, 90, 100, 120, 144, 165, 240 };
            frameRate.SelectedItem = targetFps;
            frameRate.SelectionChanged += (s, e) => {
                // Ctrl+click can clear a WPF ListBox selection. A video session always has a target.
                if (frameRate.SelectedItem == null) { frameRate.SelectedItem = targetFps; return; }
                int selected = (int)frameRate.SelectedItem;
                if (selected == targetFps) return;
                targetFps = selected;
                ResetVideo();
            };
            var qualities = At<ListBox>("Quality");
            qualities.ItemsSource = new[] { "流畅", "标准", "清晰", "最高" };
            qualities.SelectedIndex = 2;
            qualities.SelectionChanged += (s, e) => { quality = 45 + 15 * qualities.SelectedIndex; ResetVideo(); };
            info = At<TextBlock>("Info");
            info.Text = "正在读取远程画面…";
            clipboardNotice = At<TextBlock>("ClipboardNotice");
            textBox = At<TextBox>("TextEntry");
            sendText = At<Button>("SendText");
            At<TextBlock>("HostName").Text = title;
            At<TextBlock>("HostName").ToolTip = title;
            At<TextBlock>("PeerAddress").Text = address;
            At<Button>("Minimize").Click += (s, e) => SystemCommands.MinimizeWindow(this);
            At<Button>("Maximize").Click += (s, e) => {
                if (WindowState == WindowState.Maximized) SystemCommands.RestoreWindow(this);
                else SystemCommands.MaximizeWindow(this);
            };
            StateChanged += (s, e) => {
                Dispatcher.InvokeAsync(FitWorkArea, DispatcherPriority.Loaded);
                bool maximized = WindowState == WindowState.Maximized;
                At<TextBlock>("MaxGlyph").Text = maximized ? "\uE923" : "\uE922";
                At<Button>("Maximize").ToolTip = maximized ? "还原" : "最大化";
                System.Windows.Automation.AutomationProperties.SetName(At<Button>("Maximize"), maximized ? "还原" : "最大化");
            };
            At<Button>("CloseWindow").Click += (s, e) => Close();
            At<Button>("Disconnect").Click += (s, e) => Close();
            BindPanel("Controls", "ControlPanel");
            BindPanel("Network", "NetworkPanel");
            BindPanel("AddDisplay", "DisplayPanel");
            BindSubmenu("ChooseScreen", "DisplayPanel");
            BindSubmenu("ChooseQuality", "QualityPanel");
            BindSubmenu("ChooseKeyboard", "KeyboardPanel");
            BindSubmenu("ChooseAccess", "AccessPanel");
            BindSubmenu("ChooseTools", "ToolsPanel");
            At<Button>("PanelBack").Click += (s, e) => ShowPanel("ControlPanel");
            At<Button>("NextScreen").IsEnabled = false;
            At<Button>("NextScreen").Click += (s, e) => NextDisplay();
            At<Button>("Fullscreen").Click += (s, e) => ToggleFullScreen();
            At<Button>("MacSwitcher").Click += async (s, e) => await SendCommandChord(0x30);
            At<Button>("MacSearch").Click += async (s, e) => await SendCommandChord(0x31);
            At<Button>("MacSave").Click += async (s, e) => await SendCommandChord(0x01);
            var overlay = At<Grid>("Overlay");
            overlay.MouseDown += (s, e) => {
                if (e.OriginalSource == overlay) { ClosePanel(); e.Handled = true; }
            };
            SizeChanged += (s, e) => PositionPanel();
            PreviewKeyDown += (s, e) => {
                if (e.Key == Key.Escape && openPanelButton != null)
                {
                    if (At<Button>("PanelBack").IsVisible) ShowPanel("ControlPanel");
                    else ClosePanel();
                    e.Handled = true;
                }
            };
            At<Button>("RefreshDisplays").Click += (s, e) => { refreshRequested = true; ClosePanel(); };
            displayChoices.SelectionChanged += (s, e) => {
                if (displayChoices.SelectedItem != null) monitors.SelectedItem = displayChoices.SelectedItem;
            };
            At<Button>("CopyRemote").Click += async (s, e) => { ClosePanel(); await TransferClipboard(true); };
            At<Button>("PasteRemote").Click += async (s, e) => { ClosePanel(); await TransferClipboard(false); };
            sendText.Click += async (sender, args) => await SendUnicode();
            monitors.SelectionChanged += (sender, args) => {
                ReleaseInput();
                ResetVideo();
                pictureDisplay = null;
                previewDisplay = null;
                At<TextBlock>("FrameSize").Text = "—";
                displayChoices.SelectedItem = monitors.SelectedItem;
                UpdateSourceSize();
                At<Button>("ChooseScreen").Content = Selected == null ? "显示屏" : "显示屏 " + Selected.Caption;
                if (monitors.SelectedItem != null) monitors.ScrollIntoView(monitors.SelectedItem);
                if (!ending && Selected != null && image.Source != null && supportsVideo) {
                    previewDisplay = Selected.Id;
                    StartVideo(Selected);
                }
            };
            view.Click += (sender, args) => { ReleaseInput(); UpdateMode(); };
            UpdateMode();
            surface.PreviewMouseDown += MouseDownOnSurface;
            surface.PreviewMouseUp += MouseUpOnSurface;
            surface.PreviewMouseMove += (sender, args) => {
                int x, y;
                if (Interactive && Position(args, out x, out y)) move = new { kind = "move", x, y };
            };
            surface.PreviewMouseWheel += (sender, args) => {
                int x, y;
                if (Interactive && Position(args, out x, out y))
                {
                    Enqueue(new { kind = "scroll", x, y, dx = 0, dy = args.Delta / 3 });
                    args.Handled = true;
                }
            };
            surface.LostKeyboardFocus += (sender, args) => ReleaseInput();
            surface.LostMouseCapture += (sender, args) => { if (Mouse.LeftButton == MouseButtonState.Pressed || Mouse.RightButton == MouseButtonState.Pressed) ReleaseInput(); };
            Deactivated += (sender, args) => { localShortcuts.Clear(); clipboardKeys.Clear(); ReleaseInput(); };
            SourceInitialized += (sender, args) => {
                hwnd = HwndSource.FromHwnd(new WindowInteropHelper(this).Handle);
                ComponentDispatcher.ThreadFilterMessage += FilterKeyboard;
            };
            LocationChanged += (s, e) => {
                if (WindowState == WindowState.Maximized) Dispatcher.InvokeAsync(FitWorkArea, DispatcherPriority.Loaded);
            };
            flush.Tick += async (sender, args) => await Flush(false);
            Loaded += async (sender, args) => await Run();
            Closing += async (sender, args) => {
                if (canClose) return;
                args.Cancel = true;
                if (ending) return;
                await Disconnect();
                Close();
            };
        }

        Display Selected { get { return monitors.SelectedItem as Display; } }
        bool Interactive { get { return !ending && view.IsChecked != true && Selected != null && pictureDisplay == Selected.Id; } }

        T At<T>(string name) where T : FrameworkElement { return (T)layout.FindName(name); }

        void FitWorkArea()
        {
            if (hwnd == null || hwnd.IsDisposed) return;
            var margin = new Thickness();
            if (WindowState == WindowState.Maximized && !fullScreen)
            {
                // A maximized custom caption extends into the invisible resize frame.
                var work = System.Windows.Forms.Screen.FromHandle(hwnd.Handle).WorkingArea;
                var origin = PointToScreen(new Point(0, 0));
                var corner = PointToScreen(new Point(ActualWidth, ActualHeight));
                var scale = hwnd.CompositionTarget.TransformFromDevice;
                margin = new Thickness(Math.Max(0, work.Left - origin.X) * scale.M11,
                    Math.Max(0, work.Top - origin.Y) * scale.M22,
                    Math.Max(0, corner.X - work.Right) * scale.M11,
                    Math.Max(0, corner.Y - work.Bottom) * scale.M22);
            }
            layout.Margin = margin;
        }

        void NextDisplay()
        {
            if (monitors.Items.Count > 1) monitors.SelectedIndex = (monitors.SelectedIndex + 1) % monitors.Items.Count;
            ClosePanel();
        }

        void ToggleFullScreen()
        {
            ClosePanel();
            if (!fullScreen)
            {
                beforeFullScreen = WindowState;
                decoratedChrome = WindowChrome.GetWindowChrome(this);
                fullScreen = true;
                WindowState = WindowState.Normal;
                WindowChrome.SetWindowChrome(this, null);
                WindowStyle = WindowStyle.None;
                ResizeMode = ResizeMode.NoResize;
                WindowState = WindowState.Maximized;
            }
            else
            {
                fullScreen = false;
                WindowState = WindowState.Normal;
                ResizeMode = ResizeMode.CanResize;
                WindowStyle = WindowStyle.SingleBorderWindow;
                WindowChrome.SetWindowChrome(this, decoratedChrome);
                WindowState = beforeFullScreen;
            }
            At<Button>("Fullscreen").Content = fullScreen ? "退出全屏" : "全屏";
            At<Button>("Maximize").IsEnabled = !fullScreen;
        }

        void UpdateMode()
        {
            bool watching = view.IsChecked == true;
            textBox.IsEnabled = sendText.IsEnabled = !watching;
            At<TextBlock>("ViewBadge").Visibility = watching ? Visibility.Visible : Visibility.Collapsed;
            At<StackPanel>("ClipboardActions").Visibility = clipboardStream && !watching ? Visibility.Visible : Visibility.Collapsed;
            At<StackPanel>("KeyboardPanel").IsEnabled = !watching;
        }

        void BindPanel(string buttonName, string panelName)
        {
            var button = At<Button>(buttonName);
            button.Click += (s, e) => {
                if (openPanelButton == button) { ClosePanel(); return; }
                ReleaseInput();
                openPanelButton = button;
                At<Grid>("Overlay").Visibility = Visibility.Visible;
                ShowPanel(panelName);
            };
        }

        void BindSubmenu(string button, string panel)
        {
            At<Button>(button).Click += (s, e) => ShowPanel(panel);
        }

        void ShowPanel(string panel)
        {
            foreach (var name in new[] { "DisplayPanel", "NetworkPanel", "ControlPanel", "QualityPanel", "KeyboardPanel", "AccessPanel", "ToolsPanel" })
                At<StackPanel>(name).Visibility = name == panel ? Visibility.Visible : Visibility.Collapsed;
            var back = At<Button>("PanelBack");
            back.Visibility = openPanelButton == At<Button>("Controls") && panel != "ControlPanel" ? Visibility.Visible : Visibility.Collapsed;
            PositionPanel();
            if (back.Visibility == Visibility.Visible) back.Focus();
            else openPanelButton.Focus();
        }

        void PositionPanel()
        {
            if (openPanelButton == null) return;
            var card = At<Border>("Card");
            var overlay = At<Grid>("Overlay");
            card.Measure(new Size(double.PositiveInfinity, Math.Max(1, overlay.ActualHeight)));
            var anchor = openPanelButton.TranslatePoint(new Point(0, 0), layout).X;
            var width = card.DesiredSize.Width - card.Margin.Left - card.Margin.Right;
            if (openPanelButton == At<Button>("Controls")) anchor += openPanelButton.ActualWidth - width;
            card.Margin = new Thickness(Math.Max(4, Math.Min(anchor, layout.ActualWidth - width - 4)), 4, 0, 4);
        }

        void ClosePanel()
        {
            if (openPanelButton == null) return;
            openPanelButton = null;
            At<Grid>("Overlay").Visibility = Visibility.Collapsed;
            surface.Focus();
        }

        void UpdateNetwork(Dictionary<string, object> frame, long requestMilliseconds)
        {
            object value;
            var rtt = frame.TryGetValue("rtt_ms", out value) && value != null ? (long?)Convert.ToInt64(value) : null;
            var latency = rtt.HasValue ? (rtt == 0 ? "<1 ms" : rtt + " ms") : "—";
            At<TextBlock>("Latency").Text = rtt.HasValue ? latency : "网络";
            At<Button>("Network").Foreground = !rtt.HasValue ? Brushes.DimGray : rtt < 100 ? Brushes.ForestGreen : Brushes.DarkOrange;
            At<TextBlock>("NetRtt").Text = latency;
            At<TextBlock>("FrameTime").Text = requestMilliseconds + " ms";
            At<TextBlock>("Transport").Text = frame.TryGetValue("direct", out value) && value is bool
                ? ((bool)value ? "UDP 直连 · QUIC" : "QUIC 中继") : "—";
        }

        async Task Run()
        {
            try
            {
                frames = new CommandChannel(key, hostId, address);
                input = new CommandChannel(key, hostId, address);
                var mapping = Helper.Run("koko-host", new[] { "--keyboard-map" }, new string[0], cancel.Token);
                await RefreshMonitors();
                keyboard = Wire.Read<Dictionary<string, int>>(await mapping);
                var version = await Helper.Run("koko-agent", new[] { "--version" }, new string[0], cancel.Token);
                At<TextBlock>("ClientVersion").Text = version.Trim().Replace("koko-agent ", "KoKo ");
                var os = Environment.OSVersion.Version;
                At<TextBlock>("ClientOS").Text = "Windows " + (os.Build >= 22000 ? "11" : "10") + " · " + os.Build + " · x64";
                flush.Start();
                var refresh = Stopwatch.StartNew();
                WriteableBitmap previewBitmap = null;
                byte[] previewPixels = null;
                while (!cancel.IsCancellationRequested)
                {
                    var display = Selected;
                    if (refreshRequested || display == null || refresh.ElapsedMilliseconds > 4000)
                    {
                        refreshRequested = false;
                        await RefreshMonitors();
                        refresh.Restart();
                        display = Selected;
                    }
                    if (display == null)
                    {
                        info.Text = "等待可用的显示器…";
                        await Task.Delay(700, cancel.Token);
                        continue;
                    }
                    if (supportsVideo && videoAttempt >= 3 && previewRetry.ElapsedMilliseconds >= 15000)
                        videoAttempt = 0;
                    if (supportsVideo && videoAttempt < 3)
                    {
                        if (previewDisplay == display.Id) {
                            previewDisplay = null;
                            if (pictureDisplay != display.Id) await PreviewSwitch(display);
                            continue;
                        }
                        await PollVideo(display);
                        if (!previewRetry.IsRunning || showingVideo || Selected != display || ending) continue;
                    }
                    var generation = videoGeneration;
                    var stopwatch = Stopwatch.StartNew();
                    int previewEdge = supportsVideo ? Math.Min(1600, Edge(display)) : Edge(display);
                    var frame = await frames.Request(new { action = "capture", display = display.Id, edge = previewEdge, quality = supportsVideo ? Math.Min(quality, 65) : quality, format = "jpeg", cursor = includeHostCursor });
                    if (generation != videoGeneration || showingVideo || ending) continue;
                    UpdateNetwork(frame, stopwatch.ElapsedMilliseconds);
                    if (frame.Text("status") == "image")
                    {
                        var encoded = Convert.FromBase64String(frame.Text("image"));
                        var bitmap = await Decode(encoded);
                        if (generation == videoGeneration && !showingVideo && !ending)
                        {
                            int w = bitmap.PixelWidth, h = bitmap.PixelHeight;
                            int stride = (w * bitmap.Format.BitsPerPixel + 7) / 8;
                            if (previewBitmap == null || previewBitmap.PixelWidth != w || previewBitmap.PixelHeight != h || previewBitmap.Format != bitmap.Format) {
                                previewBitmap = new WriteableBitmap(w, h, 96, 96, bitmap.Format, bitmap.Palette);
                                previewPixels = new byte[checked(stride * h)];
                            }
                            await Task.Run(() => bitmap.CopyPixels(previewPixels, stride, 0));
                            if (generation != videoGeneration || showingVideo || ending) continue;
                            previewBitmap.WritePixels(new Int32Rect(0, 0, w, h), previewPixels, stride, 0);
                            if (image.Source != previewBitmap) image.Source = previewBitmap;
                            pictureDisplay = display.Id;
                            soundReady = true;
                            UpdateSound();
                            var size = bitmap.PixelWidth + " × " + bitmap.PixelHeight;
                            At<TextBlock>("FrameSize").Text = size;
                            jpegFrames++; jpegBytes += encoded.Length;
                            UpdateRates(jpegFrames, jpegBytes);
                            At<TextBlock>("TimingLabel").Text = "帧请求耗时";
                            At<TextBlock>("Codec").Text = "JPEG";
                            info.Text = size + "  ·  截图预览" + (videoFailure == null ? "" : "  ·  " + videoFailure);
                        }
                    }
                    else
                    {
                        info.Text = "等待远程画面 · " + frame.Text("code");
                        await Task.Delay(220, cancel.Token);
                    }
                    await Task.Delay(Math.Max(1, 95 - (int)stopwatch.ElapsedMilliseconds), cancel.Token);
                }
            }
            catch (OperationCanceledException) { }
            catch (Exception error)
            {
                if (!ending)
                {
                    notify("远程会话已结束。" + error.Message);
                    Close();
                }
            }
        }

        static Task<BitmapImage> Decode(byte[] jpeg)
        {
            return Task.Run(() => { using (var buffer = new MemoryStream(jpeg, false)) return MainApp.LoadImage(buffer); });
        }

        async Task RefreshMonitors()
        {
            var reply = await frames.Request(new { action = "displays" });
            if (reply.Text("status") != "displays") return;
            object limit;
            int edge = reply.TryGetValue("max_video_edge", out limit) ? Math.Max(320, Math.Min(8192, Convert.ToInt32(limit))) : 4096;
            if (supportsVideo != reply.Flag("video") || maxVideoEdge != edge)
            {
                supportsVideo = reply.Flag("video"); maxVideoEdge = edge;
                ResetVideo();
                frameRate.IsEnabled = supportsVideo;
            }
            clipboardStream = reply.Flag("clipboard_stream");
            UpdateMode();
            var list = reply.Item<IEnumerable>("displays");
            if (list == null) return;
            var displays = list.Cast<Dictionary<string, object>>().Select((value, index) => new Display {
                Id = Convert.ToUInt32(value["id"]), Name = value.Text("name"), Caption = (index + 1) + " " + value.Text("name"),
                Width = Convert.ToInt32(value["width"]), Height = Convert.ToInt32(value["height"])
            }).ToList();
            var current = monitors.ItemsSource as List<Display>;
            if (current != null && current.Count == displays.Count && current.Zip(displays, (a, b) =>
                a.Id == b.Id && a.Name == b.Name && a.Width == b.Width && a.Height == b.Height).All(same => same)) return;
            var previous = Selected;
            ReleaseInput();
            displayChoices.ItemsSource = displays;
            monitors.ItemsSource = displays;
            At<Button>("NextScreen").IsEnabled = displays.Count > 1;
            monitors.SelectedItem = displays.FirstOrDefault(item => previous != null && item.Id == previous.Id) ?? displays.FirstOrDefault();
            if (displays.Count == 0) image.Source = null;
        }

        bool Position(MouseEventArgs args, out int x, out int y)
        {
            x = y = 0;
            var source = image.Source;
            if (source == null || source.Width <= 0 || source.Height <= 0 || image.ActualWidth == 0 || image.ActualHeight == 0) return false;
            var factor = Math.Min(image.ActualWidth / source.Width, image.ActualHeight / source.Height);
            var width = source.Width * factor; var height = source.Height * factor;
            var point = args.GetPosition(image);
            var nx = (point.X - (image.ActualWidth - width) / 2) / width;
            var ny = (point.Y - (image.ActualHeight - height) / 2) / height;
            if (!surface.IsMouseCaptured && (nx < 0 || nx > 1 || ny < 0 || ny > 1)) return false;
            x = Math.Min(9999, Math.Max(0, (int)(nx * 10000)));
            y = Math.Min(9999, Math.Max(0, (int)(ny * 10000)));
            return true;
        }

        static string ButtonName(MouseButton button)
        {
            switch (button)
            {
                case MouseButton.Left: return "left";
                case MouseButton.Right: return "right";
                case MouseButton.Middle: return "middle";
                case MouseButton.XButton1: return "back";
                case MouseButton.XButton2: return "forward";
                default: throw new ArgumentOutOfRangeException("button");
            }
        }

        void MouseDownOnSurface(object sender, MouseButtonEventArgs args)
        {
            int x, y;
            surface.Focus();
            if (!Interactive || !Position(args, out x, out y)) return;
            surface.CaptureMouse();
            Enqueue(new { kind = "down", x, y, button = ButtonName(args.ChangedButton), clicks = Math.Min(args.ClickCount, 3) });
            args.Handled = true;
        }

        void MouseUpOnSurface(object sender, MouseButtonEventArgs args)
        {
            int x, y;
            if (!Interactive || !Position(args, out x, out y)) return;
            Enqueue(new { kind = "up", x, y, button = ButtonName(args.ChangedButton) });
            if (Mouse.LeftButton == MouseButtonState.Released && Mouse.RightButton == MouseButtonState.Released && Mouse.MiddleButton == MouseButtonState.Released)
                surface.ReleaseMouseCapture();
            args.Handled = true;
        }

        void FilterKeyboard(ref MSG msg, ref bool handled)
        {
            // WPF consumes some navigation and accelerator keys before an HwndSource hook sees them.
            if (handled || hwnd == null || msg.hwnd != hwnd.Handle || !IsActive || openPanelButton != null) return;
            // The title bar and monitor tabs can retain focus after returning from another app.
            // Copy/paste belongs to the session there too. Local panel editors keep normal WPF shortcuts.
            var vk = msg.wParam.ToInt64();
            if (vk == 0x43 || vk == 0x56)
            {
                var keyCode = (int)vk;
                if (msg.message == 0x101 && clipboardKeys.Remove(keyCode)) { handled = true; return; }
                if (msg.message == 0x100 && clipboardStream && Interactive && Pressed(0x11)
                    && !Pressed(0x10) && !Pressed(0x12) && !Pressed(0x5b) && !Pressed(0x5c))
                {
                    handled = true;
                    clipboardKeys.Add(keyCode);
                    if ((msg.lParam.ToInt64() & (1L << 30)) == 0)
                        Dispatcher.InvokeAsync(async () => await TransferClipboard(keyCode == 0x43));
                    return;
                }
            }
            if (surface.IsKeyboardFocusWithin)
                KeyboardMessage(msg.message, msg.wParam, msg.lParam, ref handled);
        }

        void KeyboardMessage(int message, IntPtr keyValue, IntPtr details, ref bool handled)
        {
            if (message < 0x100 || message > 0x105 || message == 0x102 || message == 0x103 ||
                openPanelButton != null || ending) return;
            var vk = keyValue.ToInt32();
            var raw = details.ToInt64();
            var down = message == 0x100 || message == 0x104;
            if (!down && localShortcuts.Remove(vk)) { handled = true; return; }
            if (down && (vk == 0x46 || vk == 0x27) && Pressed(0x11) && Pressed(0x12)
                && !Pressed(0xA5) && !Pressed(0x10) && !Pressed(0x5b) && !Pressed(0x5c))
            {
                handled = true;
                if (localShortcuts.Add(vk))
                {
                    ReleaseInput();
                    if (vk == 0x46) ToggleFullScreen(); else NextDisplay();
                }
                return;
            }
            if (!Interactive || keyboard == null || vk == 0x13 || vk == 0x2c || vk == 0x91 || vk == 0x03) return;
            var scan = (int)((raw >> 16) & 0x1ff);
            int code;
            if (!keyboard.TryGetValue(scan.ToString(), out code)) return;
            var repeat = keys.Contains(code);
            if (down) keys.Add(code);
            else keys.Remove(code);
            if (!down && !repeat) return;
            var flags = ((GetKeyState(0x14) & 1) != 0 ? 1 : 0) | (Pressed(0x10) ? 2 : 0) |
                (Pressed(0x11) ? 4 : 0) | (Pressed(0x12) ? 8 : 0) | (Pressed(0x5b) || Pressed(0x5c) ? 16 : 0);
            if (down) Enqueue(new { kind = "key_down", code, flags, repeat });
            else Enqueue(new { kind = "key_up", code, flags });
            handled = true;
        }

        async Task SendCommandChord(int keyCode)
        {
            if (!Interactive) return;
            ClosePanel();
            ReleaseInput();
            while (Interactive && (sending || queued.Count != 0))
            {
                if (sending) await Task.Delay(16);
                else await Flush(false);
            }
            if (!Interactive) return;
            sending = true;
            try
            {
                // This menu explicitly requests a Mac Command chord. Send canonical Mac positions.
                // Physical keyboard input separately carries source_os=windows for host-side mapping.
                var events = new object[] {
                    new { kind = "key_down", code = 0x37, flags = 16, repeat = false },
                    new { kind = "key_down", code = keyCode, flags = 16, repeat = false },
                    new { kind = "key_up", code = keyCode, flags = 16 },
                    new { kind = "key_up", code = 0x37, flags = 0 }
                };
                var reply = await input.Request(new { action = "pointer", display = Selected.Id, events });
                if (reply.Text("status") != "ok") notify("发送 Mac 快捷键失败。" + reply.Text("code"));
            }
            catch (Exception error) { if (!ending) notify("发送 Mac 快捷键失败。" + error.Message); }
            finally { sending = false; }
        }

        async Task TransferClipboard(bool copying)
        {
            if (!Interactive || !clipboardStream || clipboardBusy) return;
            clipboardBusy = true;
            string folder = null;
            var published = false;
            try
            {
                var before = ClipboardTransfer.GetClipboardSequenceNumber();
                var args = new List<string> { copying ? "clipboard-pull" : "clipboard-push", key, hostId, address, Guid.NewGuid().ToString() };
                var requests = new string[0];
                if (copying)
                {
                    folder = ClipboardTransfer.CreateFolder();
                    args.Add(folder);
                }
                else requests = new[] { Wire.Write(ClipboardTransfer.Read().WireItems()) };

                clipboardNotice.Text = copying ? "正在复制到本机…" : "正在粘贴到远程…";
                ReleaseInput();
                while (!ending && (sending || queued.Count != 0))
                {
                    if (sending) await Task.Delay(16, cancel.Token);
                    else await Flush(false);
                }
                cancel.Token.ThrowIfCancellationRequested();
                var output = await Helper.Run("koko-agent", args.ToArray(), requests, cancel.Token);
                var outcome = Wire.Read<Dictionary<string, object>>(output.TrimEnd().Split('\n').Last());
                if (outcome.Text("status") != "done") throw new ClipboardTransferError(outcome.Text("code"));
                if (copying)
                {
                    if (ClipboardTransfer.GetClipboardSequenceNumber() != before)
                        throw new ClipboardTransferError("clipboard_replaced");
                    var items = ClipboardTransfer.Decode(outcome);
                    ClipboardTransfer.Publish(items);
                    published = items.Paths.Length != 0;
                }
                clipboardNotice.Text = copying ? "已复制到本机" : "已发送到远程剪贴板";
            }
            catch (OperationCanceledException) { }
            catch (ClipboardTransferError error) { clipboardNotice.Text = ClipboardTransfer.ErrorText(error.Message); }
            catch (UnauthorizedAccessException) { clipboardNotice.Text = ClipboardTransfer.ErrorText("clipboard_file_permission"); }
            catch (Exception) { clipboardNotice.Text = ClipboardTransfer.ErrorText("clipboard_failed"); }
            finally
            {
                if (folder != null && !published) ClipboardTransfer.DiscardFolder(folder);
                clipboardBusy = false;
            }
        }

        static bool Pressed(int keyCode) { return GetKeyState(keyCode) < 0; }

        void Enqueue(object item)
        {
            var display = Selected;
            if (display == null) return;
            if (queued.Count == 0) queuedDisplay = display.Id;
            if (queuedDisplay != display.Id) return;
            if (move != null) { queued.Add(move); move = null; }
            queued.Add(item);
        }

        void ReleaseInput()
        {
            if (input == null || ending) return;
            move = null;
            keys.Clear();
            if (queuedDisplay != 0) queued.Add(new { kind = "release" });
            if (surface.IsMouseCaptured) surface.ReleaseMouseCapture();
        }

        async Task Flush(bool text)
        {
            if (sending || ending || input == null) return;
            if (move != null && queued.Count == 0 && Selected != null)
            {
                queuedDisplay = Selected.Id; queued.Add(move); move = null;
            }
            if (!text && queued.Count == 0) return;
            sending = true;
            try
            {
                if (queued.Count > 0)
                {
                    var batch = queued.Take(32).ToArray();
                    queued.RemoveRange(0, batch.Length);
                    var reply = await input.Request(new { action = "pointer", display = queuedDisplay, source_os = "windows", events = batch });
                    if (reply.Text("status") != "ok") notify("键鼠请求失败。" + reply.Text("code"));
                }
                if (text && !ending)
                {
                    var reply = await input.Request(new { action = "text", text = textBox.Text });
                    if (reply.Text("status") == "ok") textBox.Clear();
                    else notify("文本发送失败。" + reply.Text("code"));
                }
            }
            catch (Exception error) { if (!ending) { notify("远程输入连接结束。" + error.Message); Close(); } }
            finally { sending = false; }
        }

        async Task SendUnicode()
        {
            if (!Interactive || textBox.Text.Length == 0) return;
            if (System.Text.Encoding.UTF8.GetByteCount(textBox.Text) > 2048 || textBox.Text.Contains("\0"))
            { info.Text = "文本超过单次可发送长度。"; return; }
            while (sending && !ending) await Task.Delay(16);
            await Flush(true);
        }

        public async Task Disconnect()
        {
            if (ending) return;
            ending = true;
            flush.Stop();
            StopVideo();
            cancel.Cancel();
            if (soundTask != null) await soundTask;
            ComponentDispatcher.ThreadFilterMessage -= FilterKeyboard;
            if (input != null) input.Dispose();
            if (frames != null) frames.Dispose();
            using (var limit = new CancellationTokenSource(2500))
            {
                try { await Helper.Run("koko-agent", new[] { "remote", key, hostId, address }, new[] { "{\"action\":\"disconnect\"}" }, limit.Token); }
                catch (IOException) { }
                catch (OperationCanceledException) { }
            }
            canClose = true;
        }
    }
}
