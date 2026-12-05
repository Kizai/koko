using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media.Imaging;
using System.Windows.Threading;

// A normal remote window, driven without sending input to any physical desktop.
class AudioSessionCheck
{
    [STAThread] static int Main(string[] args)
    {
        bool weak = args.Length > 3 && args[3] == "weak";
        var app = new Application();
        var dispatcher = Dispatcher.CurrentDispatcher;
        SynchronizationContext.SetSynchronizationContext(new DispatcherSynchronizationContext(dispatcher));
        var assembly = Assembly.LoadFrom(Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "KoKo.exe"));
        var type = assembly.GetType("KoKo.WindowsApp.RemoteWindow");
        var window = (Window)Activator.CreateInstance(type, "Audio fixture", args[0], args[1], args[2],
            false, new Action<string>(Console.WriteLine), "macos");
        var grid = (Grid)window.Content;
        Func<string,string> field = name => ((TextBlock)grid.FindName(name)).Text;
        var rates = (ListBox)grid.FindName("FrameRate");
        var button = (Button)grid.FindName("Audio");
        Action toggle = () => button.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
        rates.SelectedItem = 120;
        toggle();
        var session = (Task)type.GetMethod("Run", BindingFlags.NonPublic | BindingFlags.Instance).Invoke(window, null);
        var timer = new DispatcherTimer {Interval = TimeSpan.FromMilliseconds(1150)};
        var elapsed = Stopwatch.StartNew();
        var readings = new List<double>();
        var picture = (Image)grid.FindName("Picture");
        object jpegSurface = null;
        int sameSurfaceSamples = 0;
        var switchWatch = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(10) };
        var switchClock = new Stopwatch();
        bool previewSeen = false, fullSeen = false;
        switchWatch.Tick += (s,e) => {
            if (picture.Source == null) throw new Exception("Black frame while switching");
            if (!previewSeen && picture.Source is BitmapImage) {
                previewSeen = true;
                Console.WriteLine("Target display preview at {0} ms", switchClock.ElapsedMilliseconds);
            }
            if (previewSeen && !(picture.Source is BitmapImage)) {
                fullSeen = true;
                Console.WriteLine("Full video at {0} ms", switchClock.ElapsedMilliseconds);
                switchWatch.Stop();
            }
        };
        int stage = 0, exit = 1, underruns = 0;
        var offsets = new List<int>();
        var sampleTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        sampleTimer.Tick += (s, e) => {
            if (!weak || stage != 1 || elapsed.Elapsed.TotalSeconds < 5) return;
            var audio = type.GetField("sound",BindingFlags.NonPublic|BindingFlags.Instance).GetValue(window);
            if (audio == null) return;
            int skew = (int)audio.GetType().GetField("SkewMs").GetValue(audio);
            if (skew != int.MinValue) offsets.Add(Math.Abs(skew));
        };
        sampleTimer.Start();
        timer.Tick += async (sender, ev) => {
            if (args[3] == "preview-recovery" && stage == 0) {
                if (field("Codec") == "JPEG") {
                    if (jpegSurface != null && !ReferenceEquals(jpegSurface, picture.Source))
                        throw new Exception("JPEG surface was replaced between preview frames");
                    jpegSurface = picture.Source;
                    sameSurfaceSamples++;
                } else if (field("Codec") == "H.264" && sameSurfaceSamples < 2)
                    throw new Exception("Missing continuous JPEG preview before recovery");
            }
            string sound = field("SoundInfo");
            bool ready = stage == 0 ? sound == "已静音" : sound.StartsWith(stage == 3 ? "AAC-LC" : "AAC-ELD");
            double fps;
            if (ready && field("FrameSize") == "1920 × 1080" && elapsed.Elapsed.TotalSeconds > 4 &&
                ((stage == 0 || stage == 3) == (field("SoundSkew") == "—")) &&
                double.TryParse(field("ReceiveRate").Split(' ')[0], NumberStyles.Number,
                                CultureInfo.CurrentCulture, out fps) && fps > 0) {
                if (weak && field("PeerAddress") != args[2])
                    throw new Exception("Media escaped weak-link proxy: " + field("PeerAddress"));
                readings.Add(fps);
                if (stage > 0) {
                    var audio = type.GetField("sound",BindingFlags.NonPublic|BindingFlags.Instance).GetValue(window);
                    if (weak && !(bool)audio.GetType().GetField("Datagrams").GetValue(audio))
                        throw new Exception("Weak-link fixture did not exercise media datagrams");
                    Func<string,int> stat = n => (int)audio.GetType().GetField(n).GetValue(audio);
                    underruns = stat("Underruns");
                    Console.WriteLine("Queue={0}, underflows={1}, discarded={2}, RTT={3}, skew_ms={4}",
                        stat("QueuedMs"), stat("Underruns"), stat("Dropped"), field("NetRtt"), stat("SkewMs"));
                    if (stat("QueuedMs") > 200 || (stage < 3 && Math.Abs((long)stat("SkewMs")) > 200))
                        throw new Exception("Unbounded audio delay");
                }
                Console.WriteLine("{0} target={1}, receive={2}, audio={3}, skew={4}, decoder={5}, retry={6}", stage, rates.SelectedItem, fps, sound, field("SoundSkew"), field("Pipeline"), type.GetField("videoFailure",BindingFlags.NonPublic|BindingFlags.Instance).GetValue(window));
                if (readings.Count < (weak && stage == 1 ? 55 : 5)) return;
                if (weak && stage == 1) {
                    offsets.Sort();
                    if (offsets.Count < 500) throw new Exception("Missing timestamp samples");
                    int p95 = offsets[(offsets.Count - 1) * 95 / 100];
                    Console.WriteLine("Steady audio: {0:F1}s, {1} estimates, p95 absolute skew={2}ms, peak={3}ms, average video={4:F1}fps; {5} underflows",
                        elapsed.Elapsed.TotalSeconds, offsets.Count, p95, offsets[offsets.Count-1], readings.Average(), field("SoundBreaks"));
                    if (p95 > 100 || readings.Average() < 108 || underruns > 3)
                        throw new Exception("Weak-link playback regression");
                }
                readings.Clear(); stage++; elapsed.Restart();
                if (stage == 1) { toggle(); return; }
                if (stage == 2) {
                    var old = picture.Source;
                    switchClock.Start();
                    ((ListBox)grid.FindName("Monitors")).SelectedIndex = 1;
                    if (old == null || picture.Source != old ||
                        (bool)type.GetProperty("Interactive", BindingFlags.NonPublic | BindingFlags.Instance).GetValue(window,null))
                        throw new Exception("Unsafe display transition");
                    switchWatch.Start(); return;
                }
                if (stage == 3) {
                    if (!fullSeen) throw new Exception("Missing target-screen handover");
                    rates.SelectedItem = 165; toggle(); toggle(); return;
                }
                exit = 0;
            } else if (elapsed.Elapsed.TotalSeconds < (weak && stage == 1 ? 95 : 25) && !session.IsCompleted) return;
            if (exit != 0) Console.WriteLine("Timed out: {0}, {1}, {2}", sound, field("Info"), field("SoundSkew"));
            timer.Stop();
            await (Task)type.GetMethod("Disconnect").Invoke(window, null);
            dispatcher.BeginInvokeShutdown(DispatcherPriority.Background);
        };
        bool failing = false;
        dispatcher.UnhandledException += async (s, e) => {
            e.Handled = true;
            if (failing) return;
            failing = true;
            exit = 1;
            Console.Error.WriteLine("Session assertion: " + e.Exception.Message);
            timer.Stop();
            sampleTimer.Stop();
            switchWatch.Stop();
            try { await (Task)type.GetMethod("Disconnect").Invoke(window, null); }
            finally { dispatcher.BeginInvokeShutdown(DispatcherPriority.Background); }
        };
        timer.Start();
        Dispatcher.Run();
        GC.KeepAlive(app);
        return exit;
    }
}
