using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Markup;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using Forms = System.Windows.Forms;

namespace KoKo.WindowsApp
{
    sealed class LocalSettings
    {
        public bool AllowAssistance { get; set; }
        public string ProtectedCustomCode { get; set; }
        public bool CrossSystemShortcuts { get; set; }
        public bool KeepInTray { get; set; }
        public bool HideCode { get; set; }
        public bool LockAfterSession { get; set; }
        public bool KeepAwake { get; set; }
        public bool KeepAwakeOnBattery { get; set; }
        public bool AutoCheckUpdates { get; set; }
        public List<Device> History { get; set; }
        public List<Device> Favorites { get; set; }
        public LocalSettings()
        {
            CrossSystemShortcuts = true;
            KeepInTray = true;
            HideCode = true;
            LockAfterSession = true;
            KeepAwake = true;
            AutoCheckUpdates = true;
            History = new List<Device>();
            Favorites = new List<Device>();
        }
    }

    sealed class Device
    {
        public string Name { get; set; }
        public string Id { get; set; }
        public string Number { get; set; }
        public string OS { get; set; }
        public string Address { get; set; }
        public string Request { get; set; }
        public bool Online { get; set; }
        internal TimeSpan LastSeen;
        [System.Web.Script.Serialization.ScriptIgnore]
        public string Status { get { return Online ? "在线" : "离线"; } }
        [System.Web.Script.Serialization.ScriptIgnore]
        public Brush StatusColor { get { return Online ? Brushes.SeaGreen : Brushes.SlateGray; } }

        public Device Remembered()
        {
            return new Device { Id = Id, Address = Address, Name = Name, Number = Number, Request = Request, OS = OS };
        }
    }

    sealed class MainApp
    {
        enum Page { Assist, Overview, Favorites, Device, Settings }

        readonly Window window;
        readonly Forms.NotifyIcon tray;
        readonly System.Drawing.Icon trayIcon;
        readonly string data;
        readonly ObservableCollection<Device> devices = new ObservableCollection<Device>();
        readonly List<Device> discovered = new List<Device>();
        readonly Stopwatch discoveryClock = Stopwatch.StartNew();
        string discoveryNotice;
        readonly LocalSettings settings;
        readonly string name = Environment.MachineName;
        readonly CancellationTokenSource lifetime = new CancellationTokenSource();
        Helper host;
        Task hostTask;
        bool stoppingHost, closing, exitRequested, scanning;
        bool changingDevices, revealCode;
        Page page = Page.Assist;
        Device selectedDevice;
        CancellationTokenSource pairing;
        RemoteWindow remote;
        string deviceId = "", pairCode = "", customCode = "", invite = "";
        long pendingPair;
        int trusted;
        WindowsRelease update;
        bool checkingUpdate, installingUpdate;
        DateTime lastUpdateCheck = DateTime.MinValue;

        [STAThread]
        static void Main()
        {
            Updates.WaitForPrevious();
            if (Updates.FinishFolderUpdate(message => MessageBox.Show(message, "KoKo 更新未完成", MessageBoxButton.OK, MessageBoxImage.Warning)))
                return;
            var desktop = new Application { ShutdownMode = ShutdownMode.OnExplicitShutdown };
            bool first;
            using (var mutex = new Mutex(true, @"Local\KoKo.Windows." + Environment.UserName, out first))
            {
                if (!first)
                {
                    MessageBox.Show("KoKo 已运行。请从任务栏或系统托盘打开窗口。", "KoKo");
                    return;
                }
                Updates.CleanUp();
                try
                {
                    var directory = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".koko");
                    desktop.Run(new MainApp(directory).window);
                }
                catch (Exception error) { MessageBox.Show(error.Message, "KoKo 无法启动", MessageBoxButton.OK, MessageBoxImage.Error); }
            }
        }

        public static BitmapImage BrandIcon()
        {
            using (var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("KokoLogo.png"))
                return LoadImage(stream);
        }

        public static BitmapImage LoadImage(Stream source)
        {
            var image = new BitmapImage();
            image.BeginInit();
            image.CacheOption = BitmapCacheOption.OnLoad;
            image.StreamSource = source;
            image.EndInit();
            image.Freeze();
            return image;
        }

        MainApp(string directory)
        {
            data = directory;
            Directory.CreateDirectory(data);
            var settingsPath = Path.Combine(data, "windows-settings.json");
            LocalSettings saved = null;
            if (File.Exists(settingsPath))
            {
                try { saved = Wire.Read<LocalSettings>(File.ReadAllText(settingsPath)); }
                catch (ArgumentException) { }
                catch (InvalidOperationException) { }
            }
            settings = saved ?? new LocalSettings();
            if (settings.History == null) settings.History = new List<Device>();
            if (settings.Favorites == null) settings.Favorites = new List<Device>();
            if (!string.IsNullOrEmpty(settings.ProtectedCustomCode))
            {
                try
                {
                    var savedCode = Encoding.ASCII.GetString(ProtectedData.Unprotect(
                        Convert.FromBase64String(settings.ProtectedCustomCode), null, DataProtectionScope.CurrentUser));
                    if (ValidCustomCode(savedCode)) customCode = savedCode;
                }
                catch (CryptographicException) { }
                catch (FormatException) { }
            }
            revealCode = !settings.HideCode;
            using (var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("MainWindow.xaml"))
                window = (Window)XamlReader.Load(stream);
            window.Icon = BrandIcon();
            At<Image>("Brand").Source = window.Icon;
            using (var cover = Assembly.GetExecutingAssembly().GetManifestResourceStream("DeviceCover.jpg"))
                At<Border>("CoverPhoto").Background = new ImageBrush(LoadImage(cover)) { Stretch = Stretch.UniformToFill };
            Label("DeviceName", name);
            At<ListBox>("Devices").ItemsSource = devices;
            At<ListBox>("Devices").SelectionChanged += SelectDevice;
            At<ListBox>("DeviceGrid").SelectionChanged += SelectDevice;
            At<CheckBox>("Share").Click += async (sender, args) => await ToggleHost();
            At<CheckBox>("Share").IsChecked = settings.AllowAssistance;
            Bind("AllDevices", () => Navigate(Page.Overview));
            Bind("AssistNav", () => Navigate(Page.Assist));
            Bind("FavoritesNav", () => Navigate(Page.Favorites));
            Bind("Settings", () => Navigate(Page.Settings));
            Bind("OverviewConnect", () => Navigate(Page.Assist));
            Bind("Refresh", async () => await Discover());
            Bind("OverviewRefresh", async () => await Discover());
            Bind("SettingsRefresh", async () => await Discover());
            Bind("CopyId", () => Copy(deviceId, "已复制本设备 ID。"));
            Bind("CopyCode", () => Copy(CurrentCode(), "已复制验证码。"));
            Bind("RevealCode", () => { revealCode = !revealCode; ShowCode(); });
            Bind("EditCode", async () => await EditCustomCode());
            Bind("CopyInvite", () => Copy(invite, "已复制直连邀请。"));
            Bind("RefreshCode", async () => await SendHost(new { action = "refresh_code" }));
            Bind("EndSession", async () => await SendHost(new { action = "end_session" }));
            Bind("EndAgent", async () => await SendHost(new { action = "end_agent" }));
            Bind("Approve", async () => await DecidePair("approve", false));
            Bind("Remember", async () => await DecidePair("approve", true));
            Bind("Decline", async () => await DecidePair("decline", false));
            Bind("Connect", async () => await Connect(false));
            Bind("ViewOnly", async () => await Connect(true));
            Bind("DeviceConnect", async () => await Connect(false, selectedDevice));
            Bind("DeviceViewOnly", async () => await Connect(true, selectedDevice));
            Bind("CopyDetailId", () => { if (selectedDevice != null) Copy(selectedDevice.Number, "已复制设备 ID。"); });
            Bind("FavoriteDevice", ToggleFavorite);
            Bind("ClearHistory", ClearHistory);
            Bind("CancelPair", CancelPairing);
            Bind("CancelDetail", CancelPairing);
            At<TextBox>("Target").KeyDown += async (sender, args) => { if (args.Key == Key.Enter) { args.Handled = true; await Connect(false); } };
            At<PasswordBox>("Code").KeyDown += async (sender, args) => { if (args.Key == Key.Enter) { args.Handled = true; await Connect(false); } };
            At<PasswordBox>("DetailCode").KeyDown += async (sender, args) => { if (args.Key == Key.Enter) { args.Handled = true; await Connect(false, selectedDevice); } };
            BindSetting("KeepTray", settings.KeepInTray, value => settings.KeepInTray = value);
            BindSetting("CrossSystem", settings.CrossSystemShortcuts, value => settings.CrossSystemShortcuts = value);
            BindSetting("LockAfterSession", settings.LockAfterSession, value => settings.LockAfterSession = value);
            BindSetting("KeepAwake", settings.KeepAwake, value => settings.KeepAwake = value);
            BindSetting("KeepAwakeOnBattery", settings.KeepAwakeOnBattery, value => settings.KeepAwakeOnBattery = value);
            BindSetting("AutoUpdateCheck", settings.AutoCheckUpdates, value => settings.AutoCheckUpdates = value);
            At<Image>("AboutLogo").Source = window.Icon;
            Label("AboutVersion", (Updates.Installed == null ? "开发版本" : "版本 " + Updates.Installed.ToString(3))
                + " · Windows x64 · " + (Updates.PortablePath == null ? "解压版" : "单文件便携版"));
            Bind("UpdateCheck", async () => await CheckForUpdate(true));
            Bind("UpdateInstall", async () => await InstallUpdate());
            Bind("UpdateNotes", () => { if (update != null) OpenPage(update.Page); });
            Bind("AboutHome", () => OpenPage(Updates.Repository));
            Bind("AboutReleases", () => OpenProjectPage("releases"));
            Bind("AboutIssues", () => OpenProjectPage("issues"));
            Bind("AboutLicense", () => OpenBundledText("LICENSE"));
            Bind("AboutNotices", () => OpenBundledText("FDK-AAC-NOTICE.txt"));
            BindSetting("HideCodeSetting", settings.HideCode, value => { settings.HideCode = value; revealCode = !value; ShowCode(); });
            Bind("ForgetTrusted", async () => {
                if (MessageBox.Show(window, "清除后会结束当前共享会话，下次连接需要重新确认。", "清除信任", MessageBoxButton.OKCancel) == MessageBoxResult.OK)
                    await SendHost(new { action = "forget_trusted" });
            });
            Bind("OpenData", () => {
                try { Process.Start(new ProcessStartInfo(data) { UseShellExecute = true }); }
                catch (Win32Exception error) { Label("Status", "无法打开应用数据目录。" + error.Message); }
            });
            RefreshDevices();
            RefreshRecent();
            ShowCode();
            window.ContentRendered += OpenMainWindow;
            window.Closing += Close;

            using (var icon = Assembly.GetExecutingAssembly().GetManifestResourceStream("KoKo.ico"))
                trayIcon = new System.Drawing.Icon(icon, Forms.SystemInformation.SmallIconSize);
            tray = new Forms.NotifyIcon { Text = "KoKo", Icon = trayIcon };
            tray.ContextMenuStrip = new TrayMenu(ShowWindow,
                () => !closing && (settings.AllowAssistance || host != null || pairing != null || remote != null),
                async () => await LockSharing(), () => OpenProjectPage("issues"), async () => { ShowAbout(); await CheckForUpdate(true); },
                () => window.Dispatcher.InvokeAsync(() => { exitRequested = true; window.Close(); }));
            tray.DoubleClick += (sender, args) => ShowWindow();
        }

        async void OpenMainWindow(object sender, EventArgs args)
        {
            window.ContentRendered -= OpenMainWindow;
            if (settings.AllowAssistance) await StartHost();
            await Discover();
            try
            {
                while (!closing)
                {
                    if (settings.AutoCheckUpdates && DateTime.UtcNow - lastUpdateCheck >= TimeSpan.FromHours(24))
                        await CheckForUpdate(false);
                    await Task.Delay(TimeSpan.FromSeconds(8), lifetime.Token);
                    if (window.IsVisible) await Discover(true);
                }
            }
            catch (OperationCanceledException) { }
        }

        T At<T>(string id) where T : class { return (T)window.FindName(id); }
        void Label(string id, string text) { At<TextBlock>(id).Text = text; }
        void Bind(string id, Action action) { At<Button>(id).Click += (sender, args) => action(); }
        void Enabled(string id, bool value) { At<UIElement>(id).IsEnabled = value; }
        void Visible(string id, bool value) { At<UIElement>(id).Visibility = value ? Visibility.Visible : Visibility.Collapsed; }

        void BindSetting(string id, bool initial, Action<bool> update)
        {
            var box = At<CheckBox>(id);
            box.IsChecked = initial;
            box.Click += (sender, args) => { update(box.IsChecked == true); SaveSettings(); };
        }

        void ShowWindow()
        {
            window.Dispatcher.InvokeAsync(() => { window.Show(); window.WindowState = WindowState.Normal; window.Activate(); tray.Visible = false; });
        }

        async Task LockSharing()
        {
            CancelPairing();
            if (remote != null) remote.Close();
            settings.AllowAssistance = false;
            At<CheckBox>("Share").IsChecked = false;
            var stopped = StopHost();
            var saved = SaveSettings();
            await stopped;
            if (saved) Label("Status", "已安全锁定。需要再次接受协助时，请重新开启共享。");
            else ShowWindow();
        }

        void OpenProjectPage(string page) { OpenPage(Updates.Repository + "/" + page); }

        void OpenPage(string address)
        {
            try { Process.Start(new ProcessStartInfo(address) { UseShellExecute = true }); }
            catch (Win32Exception error) { MessageBox.Show("无法打开默认浏览器。" + error.Message, "KoKo"); }
        }

        void OpenBundledText(string file)
        {
            var path = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, file);
            if (!File.Exists(path)) { Label("UpdateStatus", "没有找到 " + file + "。"); return; }
            try { Process.Start(new ProcessStartInfo("notepad.exe", "\"" + path + "\"") { UseShellExecute = true }); }
            catch (Win32Exception error) { Label("UpdateStatus", "无法打开 " + file + "。" + error.Message); }
        }

        void ShowAbout()
        {
            ShowWindow();
            Navigate(Page.Settings);
            At<TabControl>("SettingsTabs").SelectedItem = At<TabItem>("AboutTab");
        }

        /// A manual check reports every outcome; the daily check only mentions a new version.
        async Task CheckForUpdate(bool manual)
        {
            if (checkingUpdate || installingUpdate) return;
            checkingUpdate = true;
            lastUpdateCheck = DateTime.UtcNow;
            Enabled("UpdateCheck", false);
            if (manual) Label("UpdateStatus", "正在检查 GitHub 发布页…");
            try
            {
                update = await Updates.Newest();
                if (update == null) Label("UpdateStatus", "当前已是最新版本。");
                else
                {
                    Label("UpdateStatus", "有新版本 " + update.Text + "。更新会下载约几十 MB，校验通过后自动重启 KoKo。");
                    if (!manual) Label("Status", "发现 KoKo " + update.Text + "，可在「设置 → 关于」中更新。");
                }
            }
            catch (UpdateException error) { if (manual) Label("UpdateStatus", error.Message); }
            finally
            {
                checkingUpdate = false;
                Enabled("UpdateCheck", true);
                ShowUpdate();
            }
        }

        void ShowUpdate()
        {
            var available = update != null;
            Visible("UpdateInstall", available);
            Visible("UpdateNotes", available);
            Visible("UpdateNotesPanel", available && update.Notes.Length != 0);
            if (!available) return;
            At<Button>("UpdateInstall").Content = "更新到 " + update.Text;
            Label("UpdateNotesText", update.Notes);
        }

        /// Downloads and checks the package, then hands over to the new version and quits. A
        /// portable copy replaces its executable; an unpacked copy lets the new KoKo.exe copy itself
        /// over this folder once this one has exited.
        async Task InstallUpdate()
        {
            var release = update;
            if (release == null || installingUpdate || checkingUpdate) return;
            if ((remote != null || At<Button>("EndSession").IsEnabled)
                && MessageBox.Show(window, "更新会断开当前的远程会话，安装后 KoKo 会自动重新启动。", "更新 KoKo", MessageBoxButton.OKCancel) != MessageBoxResult.OK)
                return;
            installingUpdate = true;
            Enabled("UpdateCheck", false);
            Enabled("UpdateInstall", false);
            var bar = At<ProgressBar>("UpdateProgress");
            bar.Value = 0;
            Visible("UpdateProgress", true);
            var portable = Updates.PortablePath;
            try
            {
                Label("UpdateStatus", "正在下载 KoKo " + release.Text + "…");
                var file = await Updates.Download(release, portable != null, new Progress<double>(value => bar.Value = value));
                Label("UpdateStatus", "校验通过，正在安装…");
                if (portable != null)
                {
                    Updates.ReplacePortable(file, portable);
                    Updates.StartAfterExit(portable, null);
                }
                else
                {
                    var files = await Task.Run(() => Updates.Unpack(file));
                    Updates.StartAfterExit(Path.Combine(files, "KoKo.exe"), AppDomain.CurrentDomain.BaseDirectory.TrimEnd(Path.DirectorySeparatorChar));
                }
                exitRequested = true;
                window.Close();
                return;
            }
            catch (UpdateException error) { Label("UpdateStatus", error.Message); }
            catch (UnauthorizedAccessException error) { Label("UpdateStatus", "没有权限写入 KoKo 所在位置，请从发布页手动下载。" + error.Message); }
            catch (IOException error) { Label("UpdateStatus", "无法写入更新文件。" + error.Message); }
            catch (Win32Exception error) { Label("UpdateStatus", "无法启动新版本。" + error.Message); }
            installingUpdate = false;
            Enabled("UpdateCheck", true);
            Enabled("UpdateInstall", true);
            Visible("UpdateProgress", false);
        }

        async void Close(object sender, CancelEventArgs args)
        {
            if (closing) return;
            args.Cancel = true;
            if (!exitRequested && host != null && settings.KeepInTray)
            {
                tray.Visible = true;
                window.Hide();
                return;
            }
            closing = true;
            lifetime.Cancel();
            if (remote != null) await remote.Disconnect();
            await StopHost();
            var menu = tray.ContextMenuStrip;
            tray.Dispose();
            menu.Dispose();
            trayIcon.Dispose();
            Application.Current.Shutdown();
        }

        void Copy(string text, string message)
        {
            if (text.Length == 0) return;
            try { Clipboard.SetText(text); Label("Status", message); }
            catch (System.Runtime.InteropServices.ExternalException) { Label("Status", "剪贴板正忙，请再试一次。"); }
        }

        async Task ToggleHost()
        {
            settings.AllowAssistance = At<CheckBox>("Share").IsChecked == true;
            SaveSettings();
            if (settings.AllowAssistance) await StartHost();
            else await StopHost();
        }

        async Task StartHost()
        {
            if (host != null || closing) return;
            try
            {
                var args = new List<string> { "--app-bridge", Path.Combine(data, "host.key"), "0.0.0.0:27688", name };
                if (!settings.CrossSystemShortcuts) args.Add("--no-cross-system-shortcuts");
                if (!settings.LockAfterSession) args.Add("--no-lock-after-session");
                if (!settings.KeepAwake) args.Add("--no-keep-awake");
                if (settings.KeepAwakeOnBattery) args.Add("--keep-awake-on-battery");
                Enabled("Share", false);
                SharingStatus("正在启动共享…", false);
                host = new Helper("koko-host", args.ToArray());
                stoppingHost = false;
                hostTask = ReadHost(host);
                if (customCode.Length != 0) await SendHost(new { action = "custom_code", value = customCode });
            }
            catch (Exception error)
            {
                Enabled("Share", true);
                SharingStatus("共享启动失败", false);
                HostError(error.Message);
            }
        }

        async Task StopHost()
        {
            var current = host;
            if (current == null) return;
            stoppingHost = true;
            Enabled("Share", false);
            try { await current.CloseInput(); }
            catch (IOException) { }
            var finished = hostTask;
            if (await Task.WhenAny(finished, Task.Delay(5000)) != finished) current.Interrupt();
            await finished;
        }

        async Task ReadHost(Helper process)
        {
            try
            {
                string line;
                while ((line = await process.Output.ReadLineAsync()) != null)
                    HostEvent(Wire.Read<Dictionary<string, object>>(line));
                var code = await process.Exit();
                if (!stoppingHost) HostError(Helper.FailureText(code, await process.Diagnostics));
            }
            catch (Exception error) { if (!stoppingHost) HostError(error.Message); }
            finally
            {
                process.Dispose();
                host = null;
                ClearPair();
                pairCode = "";
                invite = "";
                Label("HostAddress", "");
                Label("NetworkValue", "共享已关闭");
                Label("TrustedSummary", "开启共享后可管理已信任设备。");
                ShowCode();
                SharingStatus(stoppingHost ? "共享已关闭" : "共享已停止", false);
                At<CheckBox>("Share").IsChecked = settings.AllowAssistance;
                Enabled("Share", true);
                Enabled("CopyInvite", false);
                Enabled("ForgetTrusted", false);
                Enabled("RefreshCode", false);
                Enabled("EndSession", false);
                Visible("AgentStatus", false);
                Visible("EndAgent", false);
            }
        }

        void HostError(string error)
        {
            Label("Status", "共享进程退出。可重新开启共享。" + error);
            try { File.AppendAllText(Path.Combine(data, "windows-host.log"), DateTimeOffset.Now.ToString("O") + " " + error + Environment.NewLine); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }

        void HostEvent(Dictionary<string, object> update)
        {
            switch (update.Text("event"))
            {
                case "listening":
                    SharingStatus("等待连接", true);
                    Label("HostAddress", update.Text("address"));
                    Label("NetworkValue", update.Text("address"));
                    Enabled("Share", true);
                    Enabled("RefreshCode", true);
                    break;
                case "device_id":
                    deviceId = update.Text("value");
                    if (discovered.RemoveAll(item => item.Number == deviceId) != 0) RefreshDevices();
                    Label("DeviceId", FormattedNumber(deviceId));
                    Enabled("CopyId", deviceId.Length != 0);
                    break;
                case "code":
                    pairCode = update.Text("value");
                    revealCode = !settings.HideCode;
                    ShowCode();
                    break;
                case "invite":
                    invite = update.Text("value");
                    Enabled("CopyInvite", invite.Length != 0);
                    break;
                case "clipboard": CompleteClipboard(update); break;
                case "trusted":
                    trusted = Convert.ToInt32(update["count"]);
                    Label("TrustedSummary", "当前已信任 " + trusted + " 台设备。");
                    Enabled("ForgetTrusted", trusted > 0);
                    break;
                case "pair_request":
                    pendingPair = Convert.ToInt64(update["id"]);
                    var requester = update.Text("name");
                    if (requester.Length == 0) requester = update.Text("peer");
                    Label("PairRequest", requester + (update.Text("kind") == "agent" ? " 请求以 Agent 身份连接。" : " 请求查看和控制此电脑。"));
                    Visible("PairCard", true);
                    Navigate(Page.Assist);
                    if (!window.IsVisible) tray.ShowBalloonTip(4000, "KoKo", "有新的远程协助请求，请打开 KoKo 处理。", Forms.ToolTipIcon.Info);
                    break;
                case "pair_ended": ClearPair(); break;
                case "connected":
                    ClearPair(); SharingStatus("正在共享", true); Enabled("EndSession", true); break;
                case "disconnected": SharingStatus("等待连接", true); Enabled("EndSession", false); break;
                case "code_locked": Label("Status", "验证码错误次数过多，请稍后再试。"); break;
                case "custom_code_rejected":
                    Label("Status", "共享进程拒绝了自定义验证码，请重新设置。");
                    break;
                case "agent_connected":
                    ClearPair(); Label("AgentStatus", "Agent 已连接 · " + update.Text("name"));
                    Visible("AgentStatus", true); Visible("EndAgent", true); break;
                case "agent_disconnected": Visible("AgentStatus", false); Visible("EndAgent", false); break;
            }
        }

        async void CompleteClipboard(Dictionary<string, object> request)
        {
            var current = host;
            if (current == null) return;
            object reply;
            try
            {
                switch (request.Text("action"))
                {
                    case "clipboard_read":
                        var items = await ClipboardTransfer.WaitForCopy(Convert.ToUInt32(request["sequence"]), lifetime.Token);
                        reply = new { status = "clipboard_items", text = items.Text, paths = items.Paths };
                        break;
                    case "clipboard_target":
                        reply = new { status = "clipboard_folder", path = ClipboardTransfer.CreateFolder() };
                        break;
                    case "clipboard_publish":
                        ClipboardTransfer.Publish(ClipboardTransfer.Decode(request));
                        reply = new { status = "ok" };
                        break;
                    default: reply = new { status = "error", code = "clipboard_failed" }; break;
                }
            }
            catch (OperationCanceledException) { return; }
            catch (ClipboardTransferError error) { reply = new { status = "error", code = error.Message }; }
            catch (UnauthorizedAccessException) { reply = new { status = "error", code = "clipboard_file_permission" }; }
            catch (Exception) { reply = new { status = "error", code = "clipboard_failed" }; }

            if (current == host) await SendHost(new { action = "clipboard_reply", id = Convert.ToInt64(request["id"]), reply });
        }

        void SharingStatus(string text, bool active)
        {
            Label("SharingStatus", text);
            At<System.Windows.Shapes.Ellipse>("SharingDot").Fill = active ? Brushes.SeaGreen : Brushes.SlateGray;
        }

        string CurrentCode()
        {
            return pairCode.Length == 0 || customCode.Length == 0 ? pairCode : customCode;
        }

        void ShowCode()
        {
            var code = CurrentCode();
            Label("CodeCaption", customCode.Length == 0 ? "临时验证码" : "自定义验证码");
            Label("PairCode", code.Length == 0 ? "— — —" : revealCode ? code : new string('●', code.Length));
            At<Button>("RevealCode").Content = revealCode ? "隐藏" : "显示";
            Enabled("RevealCode", code.Length != 0);
            Enabled("CopyCode", code.Length != 0);
        }

        static bool ValidCustomCode(string code)
        {
            return code.Length >= 8 && code.Length <= 16
                && code.All(c => c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z' || c >= '0' && c <= '9')
                && code.Any(char.IsLetter) && code.Any(char.IsDigit);
        }

        async Task EditCustomCode()
        {
            var dialog = new Window {
                Title = "自定义验证码", Width = 472, SizeToContent = SizeToContent.Height,
                ResizeMode = ResizeMode.NoResize, ShowInTaskbar = false,
                Owner = window, WindowStartupLocation = WindowStartupLocation.CenterOwner,
                FontFamily = window.FontFamily, FontSize = window.FontSize, Icon = window.Icon,
                WindowStyle = WindowStyle.None, AllowsTransparency = true, Background = Brushes.Transparent,
                Foreground = window.Foreground, UseLayoutRounding = true,
            };
            dialog.Resources.MergedDictionaries.Add(window.Resources);
            var card = new Border {
                Style = (Style)window.FindResource("Card"), CornerRadius = new CornerRadius(16),
                Margin = new Thickness(18), Padding = new Thickness(25),
                Effect = new System.Windows.Media.Effects.DropShadowEffect { Color = Color.FromRgb(36, 29, 74), BlurRadius = 25, ShadowDepth = 4, Opacity = 0.24 },
            };
            var form = new StackPanel();
            dialog.Content = card;
            card.Child = form;
            var title = new DockPanel { Margin = new Thickness(0, 0, 0, 8) };
            form.Children.Add(title);
            var close = new Button { Content = "×", Style = (Style)window.FindResource("Quiet"), Width = 30, MinHeight = 30, Padding = new Thickness(0), Margin = new Thickness(0), FontSize = 21 };
            System.Windows.Automation.AutomationProperties.SetName(close, "关闭");
            DockPanel.SetDock(close, Dock.Right);
            title.Children.Add(close);
            title.Children.Add(new TextBlock { Text = "自定义验证码", FontSize = 21, FontWeight = FontWeights.SemiBold, VerticalAlignment = VerticalAlignment.Center });
            form.Children.Add(new TextBlock {
                Text = "使用 8–16 位英文字母和数字，至少各一个。",
                Foreground = (Brush)window.FindResource("Muted"), TextWrapping = TextWrapping.Wrap, LineHeight = 20,
            });
            form.Children.Add(new TextBlock { Text = "验证码", FontWeight = FontWeights.SemiBold, Margin = new Thickness(0, 19, 0, 7) });
            var input = new PasswordBox { Password = customCode, Style = (Style)window.FindResource("DialogPassword") };
            System.Windows.Automation.AutomationProperties.SetName(input, "自定义验证码");
            form.Children.Add(input);
            var error = new TextBlock { Foreground = Brushes.Firebrick, TextWrapping = TextWrapping.Wrap, Visibility = Visibility.Collapsed, Margin = new Thickness(0, 8, 0, 0) };
            form.Children.Add(error);
            var actions = new DockPanel { LastChildFill = false, Margin = new Thickness(0, 22, 0, 0) };
            form.Children.Add(actions);
            var temporary = new Button { Content = "改用临时验证码", Style = (Style)window.FindResource("Quiet"), Padding = new Thickness(0, 6, 8, 6) };
            var cancel = new Button { Content = "取消", IsCancel = true, MinWidth = 72, Margin = new Thickness(0, 0, 8, 0) };
            var save = new Button { Content = "保存", IsDefault = true, MinWidth = 80, Margin = new Thickness(0), Style = (Style)window.FindResource("Primary") };
            if (customCode.Length != 0) actions.Children.Add(temporary);
            DockPanel.SetDock(save, Dock.Right);
            DockPanel.SetDock(cancel, Dock.Right);
            actions.Children.Add(save);
            actions.Children.Add(cancel);
            string value = "";
            close.Click += (sender, args) => dialog.DialogResult = false;
            temporary.Click += (sender, args) => { dialog.DialogResult = true; };
            save.Click += (sender, args) => {
                var draft = input.Password.Trim();
                if (!ValidCustomCode(draft))
                {
                    error.Text = "请输入 8–16 位英文字母和数字，两种都要包含。";
                    error.Visibility = Visibility.Visible;
                    return;
                }
                value = draft.ToUpperInvariant();
                dialog.DialogResult = true;
            };
            input.PasswordChanged += (sender, args) => error.Visibility = Visibility.Collapsed;
            dialog.Loaded += (sender, args) => input.Focus();
            if (dialog.ShowDialog() == true) await SaveCustomCode(value);
        }

        async Task SaveCustomCode(string value)
        {
            var previous = settings.ProtectedCustomCode;
            try
            {
                settings.ProtectedCustomCode = value.Length == 0 ? null : Convert.ToBase64String(
                    ProtectedData.Protect(Encoding.ASCII.GetBytes(value), null, DataProtectionScope.CurrentUser));
            }
            catch (CryptographicException)
            {
                Label("Status", "Windows 无法保护此验证码，设置未保存。");
                return;
            }
            if (!SaveSettings())
            {
                settings.ProtectedCustomCode = previous;
                return;
            }
            customCode = value;
            revealCode = !settings.HideCode;
            ShowCode();
            Label("Status", value.Length == 0 ? "已改用临时验证码。" : "已保存自定义验证码。");
            await SendHost(new { action = "custom_code", value });
        }

        static string FormattedNumber(string number) { return number != null && number.Length == 9 ? number.Insert(6, " ").Insert(3, " ") : number; }

        void ClearPair() { pendingPair = 0; Visible("PairCard", false); }

        async Task DecidePair(string action, bool remember)
        {
            if (pendingPair == 0) return;
            var id = pendingPair;
            ClearPair();
            await SendHost(new { action, id, remember });
        }

        async Task SendHost(object command)
        {
            var current = host;
            if (current == null || stoppingHost) return;
            try { await current.Send(Wire.Write(command)); }
            catch (IOException error) { HostError(error.Message); }
            catch (ObjectDisposedException) { }
        }

        async Task Discover(bool quiet = false)
        {
            if (scanning || closing) return;
            scanning = true;
            Enabled("Refresh", false);
            Enabled("OverviewRefresh", false);
            Enabled("SettingsRefresh", false);
            if (!quiet) ShowDiscoveryNotice("正在查找局域网设备…");
            try
            {
                using (var timeout = CancellationTokenSource.CreateLinkedTokenSource(lifetime.Token))
                {
                    timeout.CancelAfter(12000);
                    var json = await Helper.Run("koko-agent", new[] { "discover" }, new string[0], timeout.Token);
                    var found = Wire.Read<List<Dictionary<string, object>>>(json).Select(item => new Device {
                        Name = item.Text("label"), Id = item.Text("id"), Number = item.Text("device_id"),
                        Request = item.Text("request"), OS = item.Text("os"), Online = true,
                    }).Where(item => item.Number != deviceId).ToList();
                    UpdateDiscovered(found);
                    if (At<TextBlock>("Status").Text == discoveryNotice)
                        ShowDiscoveryNotice(discovered.Count == 0 ? "暂无在线设备，可以通过设备 ID 或直连邀请连接。" : "找到 " + discovered.Count + " 台局域网设备。");
                }
            }
            catch (OperationCanceledException) { if (!closing && !quiet) ShowDiscoveryNotice("设备搜索超时，可以重试。"); }
            catch (Exception error) { if (!quiet) ShowDiscoveryNotice("设备搜索失败。" + error.Message); }
            finally { scanning = false; Enabled("Refresh", true); Enabled("OverviewRefresh", true); Enabled("SettingsRefresh", true); }
        }

        void ShowDiscoveryNotice(string message)
        {
            discoveryNotice = message;
            Label("Status", message);
        }

        void UpdateDiscovered(List<Device> found)
        {
            var now = discoveryClock.Elapsed;
            bool changed = false;
            foreach (var item in found)
            {
                var index = discovered.FindIndex(previous => previous.Id == item.Id);
                item.LastSeen = now;
                if (index < 0)
                {
                    discovered.Add(item);
                    changed = true;
                }
                else
                {
                    var previous = discovered[index];
                    if (previous.Name != item.Name || previous.Number != item.Number || previous.Request != item.Request || previous.OS != item.OS)
                    {
                        discovered[index] = item;
                        changed = true;
                    }
                    else previous.LastSeen = now;
                }
            }
            // As on macOS, allow a missed mDNS response before marking a device offline.
            if (discovered.RemoveAll(item => now - item.LastSeen >= TimeSpan.FromSeconds(20)) != 0 || changed)
                RefreshDevices();
        }

        void SelectDevice(object sender, SelectionChangedEventArgs args)
        {
            if (changingDevices) return;
            var selected = ((ListBox)sender).SelectedItem as Device;
            if (selected != null) OpenDevice(selected);
        }

        void OpenDevice(Device device)
        {
            if (selectedDevice == null || selectedDevice.Id != device.Id) At<PasswordBox>("DetailCode").Clear();
            selectedDevice = device;
            changingDevices = true;
            At<ListBox>("Devices").SelectedItem = devices.FirstOrDefault(item => item.Id == device.Id);
            changingDevices = false;
            Navigate(Page.Device);
        }

        void Navigate(Page next)
        {
            page = next;
            Visible("AssistPage", next == Page.Assist);
            Visible("OverviewPage", next == Page.Overview || next == Page.Favorites);
            Visible("DevicePage", next == Page.Device);
            Visible("SettingsPage", next == Page.Settings);
            At<Button>("AllDevices").Tag = next == Page.Overview ? "active" : null;
            At<Button>("FavoritesNav").Tag = next == Page.Favorites ? "active" : null;
            At<Button>("AssistNav").Tag = next == Page.Assist ? "active" : null;
            At<Button>("Settings").Tag = next == Page.Settings ? "active" : null;
            switch (next)
            {
                case Page.Assist: Label("Heading", "远程协助"); break;
                case Page.Overview: Label("Heading", "全部设备"); RefreshOverview(); break;
                case Page.Favorites: Label("Heading", "收藏设备"); RefreshOverview(); break;
                case Page.Device: RefreshDetails(); break;
                case Page.Settings: Label("Heading", "设置"); break;
            }
            if (next != Page.Device) At<ListBox>("Devices").SelectedItem = null;
            At<ScrollViewer>("PageScroll").ScrollToTop();
        }

        void RefreshDevices()
        {
            var all = discovered.Concat(settings.History).Concat(settings.Favorites).GroupBy(item => item.Id).Select(group => group.First()).ToList();
            changingDevices = true;
            devices.Clear();
            foreach (var item in all) devices.Add(item);
            if (page == Page.Device && selectedDevice != null)
            {
                selectedDevice = all.FirstOrDefault(item => item.Id == selectedDevice.Id) ?? selectedDevice.Remembered();
                At<ListBox>("Devices").SelectedItem = selectedDevice;
                RefreshDetails();
            }
            changingDevices = false;
            if (page == Page.Overview || page == Page.Favorites) RefreshOverview();
        }

        void RefreshOverview()
        {
            var favorites = page == Page.Favorites;
            var list = favorites ? devices.Where(item => IsFavorite(item.Id)).ToList() : devices.ToList();
            At<ListBox>("DeviceGrid").ItemsSource = list;
            At<ListBox>("DeviceGrid").SelectedItem = null;
            Label("OverviewSummary", list.Count + " 台设备 · " + list.Count(item => item.Online) + " 台在线");
            Visible("OverviewEmpty", list.Count == 0);
            Label("OverviewEmptyTitle", favorites ? "还没有收藏设备" : "暂无设备");
            Label("OverviewEmptyHint", favorites ? "打开设备详情后，可将常用设备加入收藏。" : "刷新局域网设备，或通过设备 ID 和直连邀请发起连接。");
        }

        void RefreshDetails()
        {
            var device = selectedDevice;
            Label("Heading", device.Name);
            Label("DetailStatus", device.Status);
            Label("DetailId", FormattedNumber(device.Number));
            At<System.Windows.Shapes.Ellipse>("DetailDot").Fill = device.StatusColor;
            At<Button>("FavoriteDevice").Content = IsFavorite(device.Id) ? "取消收藏" : "收藏设备";
        }

        bool IsFavorite(string id) { return settings.Favorites.Any(item => item.Id == id); }

        void ToggleFavorite()
        {
            var device = selectedDevice;
            if (device == null) return;
            if (settings.Favorites.RemoveAll(item => item.Id == device.Id) == 0) settings.Favorites.Insert(0, device.Remembered());
            SaveSettings();
            RefreshDevices();
        }

        void RefreshRecent()
        {
            var recent = At<WrapPanel>("RecentDevices");
            recent.Children.Clear();
            foreach (var item in settings.History.Take(4))
            {
                var label = new TextBlock { Text = item.Name, MaxWidth = 117, TextTrimming = TextTrimming.CharacterEllipsis };
                var button = new Button { Content = label, ToolTip = item.Name + " · " + item.Number, Margin = new Thickness(0, 0, 8, 5), MinHeight = 29, Padding = new Thickness(9, 3, 9, 3) };
                button.Click += (sender, args) => OpenDevice(devices.FirstOrDefault(device => device.Id == item.Id) ?? item);
                recent.Children.Add(button);
            }
            Enabled("ClearHistory", recent.Children.Count != 0);
            Visible("RecentEmpty", recent.Children.Count == 0);
        }

        void ClearHistory()
        {
            if (MessageBox.Show(window, "清除这台电脑上的最近连接记录？", "清除记录", MessageBoxButton.OKCancel) != MessageBoxResult.OK) return;
            settings.History.Clear();
            SaveSettings();
            RefreshDevices();
            RefreshRecent();
        }

        void CancelPairing() { if (pairing != null) pairing.Cancel(); }

        void PairingControls(bool waiting)
        {
            Visible("CancelPair", waiting);
            Visible("CancelDetail", waiting);
            Enabled("Connect", !waiting);
            Enabled("ViewOnly", !waiting);
            Enabled("DeviceConnect", !waiting);
            Enabled("DeviceViewOnly", !waiting);
        }

        async Task Connect(bool viewOnly, Device selected = null)
        {
            if (pairing != null || closing) return;
            if (remote != null) { remote.Activate(); return; }
            var key = Path.Combine(data, "controller.key");
            var target = selected == null ? At<TextBox>("Target").Text.Trim() : selected.Request;
            var code = At<PasswordBox>(selected == null ? "Code" : "DetailCode").Password.Trim();
            if (target.Length == 0) { Label("Status", "请输入设备 ID，或粘贴直连邀请。"); return; }
            if (target == deviceId || (selected != null && selected.Number == deviceId)) { Label("Status", "请选择另一台设备。"); return; }
            if (target.Contains("\n") || target.Contains("\r") || code.Contains("\n") || code.Contains("\r"))
            { Label("Status", "请在每个输入框中填写一行。"); return; }
            var args = new List<string> { "pair", key, "-", "--name", name, "--prefer-lan" };
            var stdin = new List<string> { target };
            var numberInput = target.Replace(" ", "").Replace("-", "");
            var known = settings.History.Concat(settings.Favorites).FirstOrDefault(item => item.Number == numberInput && !String.IsNullOrEmpty(item.Address));
            if (known != null) { args.Add("--known"); args.Add(known.Id + "/" + known.Address); }
            if (code.Length != 0) { args.Add("--code-stdin"); stdin.Add(code); }
            using (var attempt = CancellationTokenSource.CreateLinkedTokenSource(lifetime.Token))
            {
                pairing = attempt;
                attempt.CancelAfter(90000);
                PairingControls(true);
                Label("Status", "正在配对，请在被控设备上确认连接。");
                try
                {
                    var json = await Helper.Run("koko-agent", args.ToArray(), stdin.ToArray(), attempt.Token);
                    attempt.Token.ThrowIfCancellationRequested();
                    var reply = Wire.Read<Dictionary<string, object>>(json);
                    var id = reply.Text("host_id"); var address = reply.Text("address"); var number = reply.Text("device_id");
                    var label = reply.Text("name");
                    if (label.Length == 0 && selected != null && selected.Id == id) label = selected.Name;
                    if (label.Length == 0) label = number;
                    if (id.Length == 0 || address.Length == 0) throw new IOException("被控设备未返回可用地址。");
                    var remembered = new Device { Id = id, Address = address, Number = number, Name = label, Request = "koko://request/v1/" + id + "/" + address };
                    var peer = devices.FirstOrDefault(item => item.Id == id);
                    remembered.OS = reply.Text("os");
                    if (string.IsNullOrEmpty(remembered.OS) && peer != null) remembered.OS = peer.OS;
                    settings.History.RemoveAll(item => item.Id == id);
                    settings.History.Insert(0, remembered);
                    var favoriteIndex = settings.Favorites.FindIndex(item => item.Id == id);
                    if (favoriteIndex >= 0) settings.Favorites[favoriteIndex] = remembered;
                    SaveSettings();
                    RefreshDevices();
                    RefreshRecent();
                    if (selected == null) At<TextBox>("Target").Text = number;
                    At<PasswordBox>(selected == null ? "Code" : "DetailCode").Clear();
                    remote = new RemoteWindow(label, key, id, address, viewOnly, value => Label("Status", value), remembered.OS);
                    remote.Closed += (sender, ev) => remote = null;
                    remote.Show();
                    Label("Status", "已连接 " + label + "。");
                }
                catch (OperationCanceledException) { if (!closing) Label("Status", "连接已取消或等待超时。"); }
                catch (Exception error) { if (!closing) Label("Status", "连接失败。" + error.Message); }
                finally { pairing = null; PairingControls(false); }
            }
        }

        bool SaveSettings()
        {
            try
            {
                var path = Path.Combine(data, "windows-settings.json");
                var temporary = path + ".tmp";
                File.WriteAllText(temporary, Wire.Write(settings));
                if (File.Exists(path)) File.Replace(temporary, path, null);
                else File.Move(temporary, path);
                return true;
            }
            catch (IOException error) { Label("Status", "设置保存失败。" + error.Message); }
            catch (UnauthorizedAccessException error) { Label("Status", "设置保存失败。" + error.Message); }
            return false;
        }

    }
}
