using System;
using System.Collections;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Threading.Tasks;

namespace KoKo.WindowsApp
{
    sealed class UpdateException : Exception
    {
        public UpdateException(string message) : base(message) { }
    }

    /// A GitHub release that carries both Windows packages and their checksums.
    sealed class WindowsRelease
    {
        public Version Number;
        public string Tag, Notes;
        public string Text { get { return Number.ToString(3); } }
        public string Page { get { return Updates.Repository + "/releases/tag/" + Tag; } }
        public string Asset(string name) { return Updates.Repository + "/releases/download/" + Tag + "/" + name; }
    }

    /// Finds, downloads and installs newer KoKo releases from GitHub. The Windows packages are not
    /// code-signed, so a download is installed only when its SHA-256 matches the release's
    /// SHA256SUMS.txt. That catches broken or altered downloads; it does not protect against a
    /// release published from a compromised GitHub account.
    static class Updates
    {
        public const string Repository = "https://github.com/Kizai/koko";
        public const string ArchiveName = "KoKo-Windows-x64.zip";
        public const string PortableName = "KoKo-Portable-Windows-x64.exe";
        public const string ChecksumsName = "SHA256SUMS.txt";
        /// Set by the portable launcher, which exits once KoKo starts, so its file can be replaced.
        public const string PortableVariable = "KOKO_PORTABLE_EXE";
        /// The KoKo process a new one waits for, so the single-instance check passes after an update.
        public const string WaitVariable = "KOKO_WAIT_FOR_PID";
        /// Makes an unpacked new KoKo.exe copy itself over this folder, then start it.
        public const string ApplyVariable = "KOKO_APPLY_UPDATE";

        public static readonly Version Installed = ReadInstalled();

        static string UpdatesRoot
        {
            get { return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "KoKo", "Updates"); }
        }

        /// The portable executable that started this KoKo, or null when KoKo runs from an unpacked folder.
        public static string PortablePath
        {
            get
            {
                var path = Environment.GetEnvironmentVariable(PortableVariable);
                return !string.IsNullOrEmpty(path) && File.Exists(path) ? path : null;
            }
        }

        static Version ReadInstalled()
        {
            var attribute = Assembly.GetExecutingAssembly().GetCustomAttribute<AssemblyInformationalVersionAttribute>();
            return attribute == null ? null : Parse(attribute.InformationalVersion);
        }

        /// Accepts exactly MAJOR.MINOR.PATCH, the form of KoKo's vMAJOR.MINOR.PATCH release tags.
        public static Version Parse(string text)
        {
            var parts = (text ?? "").Split('.');
            int major, minor, patch;
            if (parts.Length != 3
                || !int.TryParse(parts[0], NumberStyles.None, CultureInfo.InvariantCulture, out major)
                || !int.TryParse(parts[1], NumberStyles.None, CultureInfo.InvariantCulture, out minor)
                || !int.TryParse(parts[2], NumberStyles.None, CultureInfo.InvariantCulture, out patch))
                return null;
            var version = new Version(major, minor, patch);
            return version.ToString(3) == text ? version : null;
        }

        static WebClient Client()
        {
            // An app compiled without a target framework attribute runs with .NET 4.0 defaults, which
            // leave out TLS 1.2; GitHub accepts nothing older.
            ServicePointManager.SecurityProtocol |= SecurityProtocolType.Tls12;
            var client = new WebClient { Encoding = Encoding.UTF8 };
            // GitHub's API refuses requests without a User-Agent.
            client.Headers[HttpRequestHeader.UserAgent] = "KoKo-Windows";
            return client;
        }

        static string Explain(WebException error)
        {
            var response = error.Response as HttpWebResponse;
            if (response == null) return "连接 GitHub 失败，请检查网络后重试。";
            var status = (int)response.StatusCode;
            if (status == 403 || status == 429) return "GitHub 暂时限制了检查次数，请稍后再试。";
            return "GitHub 返回了 HTTP " + status + "，请稍后再试。";
        }

        /// The newest release after this version that has both Windows packages and their checksums.
        /// KoKo 0.x publishes its builds as pre-releases, so those count until 1.0.
        public static async Task<WindowsRelease> Newest()
        {
            if (Installed == null) throw new UpdateException("开发版本没有版本号，无法检查更新。");
            string json;
            using (var client = Client())
            {
                client.Headers[HttpRequestHeader.Accept] = "application/vnd.github+json";
                try { json = await client.DownloadStringTaskAsync("https://api.github.com/repos/Kizai/koko/releases?per_page=30"); }
                catch (WebException error) { throw new UpdateException(Explain(error)); }
            }
            List<Dictionary<string, object>> releases;
            try { releases = Wire.Read<List<Dictionary<string, object>>>(json); }
            catch (ArgumentException) { releases = null; }
            catch (InvalidOperationException) { releases = null; }
            if (releases == null) throw new UpdateException("无法读取 GitHub 发布信息，请稍后再试。");

            WindowsRelease newest = null;
            foreach (var release in releases)
            {
                if (release == null || release.Flag("draft") || (release.Flag("prerelease") && Installed.Major != 0)) continue;
                var tag = release.Text("tag_name");
                var number = tag.StartsWith("v", StringComparison.Ordinal) ? Parse(tag.Substring(1)) : null;
                if (number == null || number <= Installed || (newest != null && number <= newest.Number)) continue;
                var uploaded = new HashSet<string>();
                var assets = release.Item<IEnumerable>("assets");
                if (assets != null)
                    foreach (var item in assets)
                    {
                        var asset = item as Dictionary<string, object>;
                        if (asset != null && asset.Text("state") == "uploaded") uploaded.Add(asset.Text("name"));
                    }
                if (!uploaded.Contains(ArchiveName) || !uploaded.Contains(PortableName) || !uploaded.Contains(ChecksumsName)) continue;
                newest = new WindowsRelease { Number = number, Tag = tag, Notes = release.Text("body").Trim() };
            }
            return newest;
        }

        /// Downloads the package this KoKo needs and checks it against SHA256SUMS.txt.
        public static async Task<string> Download(WindowsRelease release, bool portable, IProgress<double> progress)
        {
            var name = portable ? PortableName : ArchiveName;
            var folder = Path.Combine(UpdatesRoot, release.Text);
            Directory.CreateDirectory(folder);
            var target = Path.Combine(folder, name);
            var partial = target + ".part";
            string expected;
            using (var client = Client())
            {
                try
                {
                    expected = Checksum(await client.DownloadStringTaskAsync(release.Asset(ChecksumsName)), name);
                    if (expected == null) throw new UpdateException("发布页的 SHA256SUMS.txt 没有列出 " + name + "，已停止更新。");
                    client.DownloadProgressChanged += (sender, args) =>
                    {
                        if (args.TotalBytesToReceive > 0) progress.Report((double)args.BytesReceived / args.TotalBytesToReceive);
                    };
                    await client.DownloadFileTaskAsync(new Uri(release.Asset(name)), partial);
                }
                catch (WebException error) { throw new UpdateException("下载更新失败：" + Explain(error)); }
            }
            if (!string.Equals(Hash(partial), expected, StringComparison.OrdinalIgnoreCase))
            {
                File.Delete(partial);
                throw new UpdateException("下载的文件与发布页的 SHA256SUMS.txt 不一致，已删除，没有安装。");
            }
            if (File.Exists(target)) File.Delete(target);
            File.Move(partial, target);
            return target;
        }

        /// Reads `hash  name` or `hash *name` lines, as written by sha256sum and build-windows.ps1.
        static string Checksum(string sums, string name)
        {
            foreach (var raw in sums.Split('\n'))
            {
                var line = raw.Trim();
                var split = line.IndexOfAny(new[] { ' ', '\t' });
                if (split != 64) continue;
                var hash = line.Substring(0, 64);
                var file = line.Substring(64).Trim().TrimStart('*');
                if (file == name && IsHex(hash)) return hash;
            }
            return null;
        }

        static bool IsHex(string text)
        {
            foreach (var character in text)
                if (!Uri.IsHexDigit(character)) return false;
            return true;
        }

        static string Hash(string path)
        {
            using (var sha = SHA256.Create())
            using (var stream = File.OpenRead(path))
                return BitConverter.ToString(sha.ComputeHash(stream)).Replace("-", "");
        }

        /// Swaps in the new portable executable. Its launcher already exited, so the file is free.
        public static void ReplacePortable(string downloaded, string portable)
        {
            var staged = portable + ".new";
            File.Copy(downloaded, staged, true);
            File.Replace(staged, portable, null);
        }

        /// Unpacks the downloaded folder package next to the download.
        public static string Unpack(string archive)
        {
            var files = Path.Combine(Path.GetDirectoryName(archive), "files");
            if (Directory.Exists(files)) Directory.Delete(files, true);
            try { ZipFile.ExtractToDirectory(archive, files); }
            catch (InvalidDataException) { throw new UpdateException("更新包无法解压，没有安装。"); }
            if (!File.Exists(Path.Combine(files, "KoKo.exe"))) throw new UpdateException("更新包里没有 KoKo.exe，没有安装。");
            return files;
        }

        /// Starts `program` once this KoKo has exited. `install` asks an unpacked KoKo.exe to copy
        /// itself into that folder first.
        public static void StartAfterExit(string program, string install)
        {
            var start = new ProcessStartInfo(program) { UseShellExecute = false, WorkingDirectory = Path.GetDirectoryName(program) };
            start.EnvironmentVariables[WaitVariable] = Process.GetCurrentProcess().Id.ToString(CultureInfo.InvariantCulture);
            if (install != null) start.EnvironmentVariables[ApplyVariable] = install;
            using (Process.Start(start)) { }
        }

        /// Waits for the KoKo that started this one to exit, so the single-instance check passes.
        public static void WaitForPrevious()
        {
            int id;
            if (!int.TryParse(Environment.GetEnvironmentVariable(WaitVariable), NumberStyles.None, CultureInfo.InvariantCulture, out id)) return;
            Environment.SetEnvironmentVariable(WaitVariable, null);
            try
            {
                using (var previous = Process.GetProcessById(id)) previous.WaitForExit(30000);
            }
            catch (ArgumentException) { }
        }

        /// Copies the unpacked new version over `install` and starts it. Runs from the unpacked
        /// folder, so none of the files it replaces are in use. Returns false with no update to apply.
        public static bool FinishFolderUpdate(Action<string> report)
        {
            var install = Environment.GetEnvironmentVariable(ApplyVariable);
            if (string.IsNullOrEmpty(install)) return false;
            var source = AppDomain.CurrentDomain.BaseDirectory;
            try
            {
                foreach (var file in Directory.GetFiles(source, "*", SearchOption.AllDirectories))
                {
                    var target = Path.Combine(install, file.Substring(source.Length));
                    Directory.CreateDirectory(Path.GetDirectoryName(target));
                    CopyWhenFree(file, target);
                }
            }
            catch (IOException error) { report(Unfinished(install, source, error.Message)); }
            catch (UnauthorizedAccessException error) { report(Unfinished(install, source, error.Message)); }
            var start = new ProcessStartInfo(Path.Combine(install, "KoKo.exe")) { UseShellExecute = false, WorkingDirectory = install };
            start.EnvironmentVariables.Remove(ApplyVariable);
            start.EnvironmentVariables.Remove(WaitVariable);
            try { using (Process.Start(start)) { } }
            catch (Win32Exception error) { report("无法启动 KoKo：" + error.Message); }
            return true;
        }

        static string Unfinished(string install, string source, string reason)
        {
            return "KoKo 没能替换 " + install + " 中的文件：" + reason + "\n\n新版本已解压在 " + source + "，可以手动复制过去。";
        }

        /// The previous KoKo's helpers may hold their files for a moment after it exits.
        static void CopyWhenFree(string source, string target)
        {
            for (var attempt = 1; ; attempt++)
            {
                try
                {
                    File.Copy(source, target, true);
                    return;
                }
                catch (IOException)
                {
                    if (attempt == 20) throw;
                    Thread.Sleep(500);
                }
            }
        }

        /// Removes finished downloads, and unpacked portable versions other than this one. A folder
        /// still in use cannot be renamed, so it is left for a later start.
        public static void CleanUp()
        {
            Remove(UpdatesRoot);
            if (PortablePath == null) return;
            var current = AppDomain.CurrentDomain.BaseDirectory.TrimEnd(Path.DirectorySeparatorChar);
            var cache = Path.GetDirectoryName(current);
            try
            {
                foreach (var directory in Directory.GetDirectories(cache))
                    if (!string.Equals(directory, current, StringComparison.OrdinalIgnoreCase)) Remove(directory);
            }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }

        /// Renames first, so a launcher never finds a half-deleted version under its usual name.
        static void Remove(string directory)
        {
            if (!Directory.Exists(directory)) return;
            var doomed = directory + ".old-" + Guid.NewGuid().ToString("N");
            try
            {
                Directory.Move(directory, doomed);
                Directory.Delete(doomed, true);
            }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
    }
}
