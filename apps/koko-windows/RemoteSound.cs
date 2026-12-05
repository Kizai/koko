using System;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Shapes;

namespace KoKo.WindowsApp
{
    sealed partial class RemoteWindow
    {
        readonly Geometry soundOn = Geometry.Parse("M1,7 H4 L9,3 V15 L4,11 H1 Z M12,6 Q16,9 12,12 M15,3 Q22,9 15,15");
        readonly Geometry soundOff = Geometry.Parse("M1,7 H4 L9,3 V15 L4,11 H1 Z M13,7 L18,12 M18,7 L13,12");
        bool soundWanted = true, soundReady;
        CancellationTokenSource soundCancel;
        Task soundTask;
        RemoteAudio sound;
        string soundError;

        void BindSound()
        {
            var button = At<Button>("Audio");
            button.Click += (s, e) => {
                soundWanted = !soundWanted;
                soundError = null;
                if (!soundWanted && soundCancel != null) soundCancel.Cancel();
                UpdateSound();
            };
            UpdateSound();
        }

        void UpdateSound()
        {
            if (ending) return;
            if (soundReady && soundWanted && (soundTask == null || soundTask.IsCompleted))
                soundTask = PlaySound();
            var button = At<Button>("Audio");
            string format = sound == null ? null : sound.Format;
            string state = soundError != null ? "声音不可用 · " + soundError :
                !soundWanted ? "已静音" : format == null ? "等待被控端声音" :
                format + (sound.Kbps > 0 ? " · " + sound.Kbps + " kbps" : "") + " · 缓冲 " + sound.QueuedMs + " ms";
            string action = soundWanted ? "点击静音" : soundError != null ? "点击重试" : "点击开启声音";
            At<Path>("SoundGlyph").Data = soundWanted ? soundOn : soundOff;
            button.ToolTip = state + (format == null ? "" : sound.Datagrams ? " · QUIC 数据报" : " · QUIC 可靠流") + "，" + action;
            AutomationProperties.SetName(button, "远端声音，" + action);
            At<TextBlock>("SoundInfo").Text = state;
            At<TextBlock>("SoundBreaks").Text = format == null ? "—" : sound.Underruns + " 次";
            int skew = sound == null ? int.MinValue : sound.SkewMs;
            At<TextBlock>("SoundSkew").Text = skew == int.MinValue ? "—" :
                skew == 0 ? "约 0 ms" : (skew > 0 ? "声音晚约 " : "声音早约 ") + Math.Abs(skew) + " ms";
        }

        async Task PlaySound()
        {
            int reconnects = 0;
            // A rapid mute/unmute must finish releasing the host's old audio slot first.
            while (soundWanted && !ending) {
                using (var stopping = CancellationTokenSource.CreateLinkedTokenSource(cancel.Token)) {
                    soundCancel = stopping;
                    var stream = new RemoteAudio(() => {
                        var current = Volatile.Read(ref video);
                        return current == null ? null : current.Clock;
                    });
                    sound = stream;
                    int retryDelay = 0;
                    try {
                        await Task.Run(() => stream.Receive(key, hostId, address, stopping.Token));
                    } catch (Exception error) {
                        if (!stopping.IsCancellationRequested) {
                            if (error is System.IO.EndOfStreamException && reconnects < 3) {
                                sound = null;
                                retryDelay = 500 << reconnects++;
                            } else {
                                soundWanted = false; soundError = error.Message;
                            }
                        }
                    }
                    if (retryDelay != 0) {
                        try { await Task.Delay(retryDelay, stopping.Token); }
                        catch (OperationCanceledException) { }
                    }
                    soundCancel = null; sound = null;
                }
            }
            UpdateSound();
        }
    }
}
