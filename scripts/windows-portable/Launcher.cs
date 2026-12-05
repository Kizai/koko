using System;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Security.Cryptography;
using System.Windows.Forms;

[assembly: AssemblyTitle("KoKo Portable")]
[assembly: AssemblyProduct("KoKo")]

internal static class Launcher
{
    [STAThread]
    private static int Main()
    {
        try
        {
            string cache = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "KoKo", "Portable");
            string directory = Prepare(cache);
            var start = new ProcessStartInfo(Path.Combine(directory, "KoKo.exe"))
            {
                WorkingDirectory = directory,
                UseShellExecute = false
            };
            // Tells KoKo which file to replace when it installs an update; this launcher exits next.
            start.EnvironmentVariables["KOKO_PORTABLE_EXE"] = Assembly.GetExecutingAssembly().Location;
            using (Process.Start(start)) { }
            return 0;
        }
        catch (Exception error)
        {
            MessageBox.Show(error.Message, "KoKo 便携版无法启动", MessageBoxButtons.OK, MessageBoxIcon.Error);
            return 1;
        }
    }

    private static string Prepare(string cache)
    {
        using (var payload = Assembly.GetExecutingAssembly().GetManifestResourceStream("KoKo.zip"))
        using (var sha = SHA256.Create())
        {
            string version = BitConverter.ToString(sha.ComputeHash(payload)).Replace("-", "");
            string destination = Path.Combine(cache, version);
            if (Directory.Exists(destination)) return destination;

            Directory.CreateDirectory(cache);
            string staging = Path.Combine(cache, Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(staging);
            try
            {
                payload.Position = 0;
                using (var archive = new ZipArchive(payload, ZipArchiveMode.Read))
                {
                    archive.ExtractToDirectory(staging);
                }
                // Publish the complete directory in one rename, even on concurrent first launches.
                try { Directory.Move(staging, destination); }
                catch (IOException) { if (!Directory.Exists(destination)) throw; }
            }
            finally
            {
                if (Directory.Exists(staging)) Directory.Delete(staging, true);
            }
            return destination;
        }
    }
}
