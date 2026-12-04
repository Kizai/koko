using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

namespace KoKo.WindowsApp
{
    static class Wire
    {
        static JavaScriptSerializer Serializer()
        {
            return new JavaScriptSerializer { MaxJsonLength = 24 * 1024 * 1024 };
        }

        public static string Write(object value) { return Serializer().Serialize(value); }
        public static T Read<T>(string value) { return Serializer().Deserialize<T>(value); }

        public static string Text(this Dictionary<string, object> value, string key)
        {
            object item;
            return value.TryGetValue(key, out item) ? item as string ?? "" : "";
        }

        public static bool Flag(this Dictionary<string, object> value, string key)
        {
            object item;
            return value.TryGetValue(key, out item) && item is bool && (bool)item;
        }

        public static T Item<T>(this Dictionary<string, object> value, string key) where T : class
        {
            object item;
            return value.TryGetValue(key, out item) ? item as T : null;
        }
    }

    sealed class Helper : IDisposable
    {
        static readonly UTF8Encoding Utf8 = new UTF8Encoding(false);
        public readonly Process Process;
        public readonly StreamReader Output;
        public readonly Task<string> Diagnostics;
        readonly StreamWriter input;
        readonly SemaphoreSlim writes = new SemaphoreSlim(1);

        public Helper(string executable, params string[] args)
        {
            var path = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, executable + ".exe");
            Process = Process.Start(new ProcessStartInfo(path, string.Join(" ", args.Select(Quote))) {
                UseShellExecute = false, CreateNoWindow = true,
                RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
                StandardOutputEncoding = Utf8, StandardErrorEncoding = Utf8,
                WorkingDirectory = AppDomain.CurrentDomain.BaseDirectory,
            });
            Output = Process.StandardOutput;
            Diagnostics = Process.StandardError.ReadToEndAsync();
            input = new StreamWriter(Process.StandardInput.BaseStream, Utf8) { AutoFlush = true };
        }

        // CreateProcess uses backslash/quote escaping for command-line arguments.
        static string Quote(string argument)
        {
            var value = new StringBuilder("\"");
            int slashes = 0;
            foreach (char character in argument)
            {
                if (character == '\\') { slashes++; continue; }
                value.Append('\\', character == '"' ? slashes * 2 + 1 : slashes);
                value.Append(character);
                slashes = 0;
            }
            return value.Append('\\', slashes * 2).Append('"').ToString();
        }

        public async Task Send(string line)
        {
            await writes.WaitAsync().ConfigureAwait(false);
            try { await input.WriteLineAsync(line).ConfigureAwait(false); }
            finally { writes.Release(); }
        }

        public async Task CloseInput()
        {
            await writes.WaitAsync().ConfigureAwait(false);
            try { input.Close(); }
            finally { writes.Release(); }
        }

        public async Task<int> Exit()
        {
            return await Task.Run(() => { Process.WaitForExit(); return Process.ExitCode; }).ConfigureAwait(false);
        }

        public void Interrupt()
        {
            try { if (!Process.HasExited) Process.Kill(); }
            catch (InvalidOperationException) { }
            catch (System.ComponentModel.Win32Exception) { if (!Process.HasExited) throw; }
        }

        public void Dispose()
        {
            Interrupt();
            Process.Dispose();
        }

        public static async Task<string> Run(string executable, string[] args, string[] lines, CancellationToken token)
        {
            using (var helper = new Helper(executable, args))
            using (token.Register(helper.Interrupt))
            {
                var output = helper.Output.ReadToEndAsync();
                foreach (string line in lines) await helper.Send(line).ConfigureAwait(false);
                await helper.CloseInput().ConfigureAwait(false);
                var text = await output.ConfigureAwait(false);
                var status = await helper.Exit().ConfigureAwait(false);
                var error = await helper.Diagnostics.ConfigureAwait(false);
                token.ThrowIfCancellationRequested();
                if (status != 0) throw new IOException(FailureText(status, error));
                return text;
            }
        }

        public static string FailureText(int status, string diagnostic)
        {
            var error = diagnostic.Trim();
            return (error.Length > 600 ? error.Substring(error.Length - 600) : error) +
                " (0x" + unchecked((uint)status).ToString("X8") + ")";
        }
    }

    sealed class CommandChannel : IDisposable
    {
        readonly Helper client;
        public CommandChannel(string key, string hostId, string address)
        {
            client = new Helper("koko-agent", "remote-stream", key, hostId, address);
        }

        // Each channel has one reader and one outstanding request. Frames and input use separate channels.
        public async Task<Dictionary<string, object>> Request(object command)
        {
            await client.Send(Wire.Write(command)).ConfigureAwait(false);
            var reply = await client.Output.ReadLineAsync().ConfigureAwait(false);
            if (reply == null)
                throw new IOException(Helper.FailureText(await client.Exit().ConfigureAwait(false),
                    await client.Diagnostics.ConfigureAwait(false)));
            return Wire.Read<Dictionary<string, object>>(reply);
        }

        public void Dispose() { client.Dispose(); }
    }
}
