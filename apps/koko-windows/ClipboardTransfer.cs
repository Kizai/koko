using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;

namespace KoKo.WindowsApp
{
    sealed class ClipboardTransferError : Exception
    {
        public ClipboardTransferError(string code) : base(code) { }
    }

    sealed class ClipboardContents
    {
        public readonly string Text;
        public readonly string[] Paths;
        public ClipboardContents(string text, string[] paths) { Text = text; Paths = paths; }
        public object WireItems() { return new { text = Text, paths = Paths }; }
    }

    static class ClipboardTransfer
    {
        [DllImport("user32.dll")]
        public static extern uint GetClipboardSequenceNumber();

        public static ClipboardContents Read()
        {
            var data = Clipboard.GetDataObject();
            if (data == null) throw new ClipboardTransferError("clipboard_unsupported");
            if (data.GetDataPresent(DataFormats.FileDrop, false))
            {
                var paths = data.GetData(DataFormats.FileDrop, false) as string[];
                if (paths != null && paths.Length != 0) return new ClipboardContents(null, paths);
            }
            var text = data.GetData(DataFormats.UnicodeText) as string;
            if (!string.IsNullOrEmpty(text) && !text.Contains("\0") && Encoding.UTF8.GetByteCount(text) <= 1024 * 1024)
                return new ClipboardContents(text, new string[0]);
            throw new ClipboardTransferError("clipboard_unsupported");
        }

        public static async Task<ClipboardContents> WaitForCopy(uint before, CancellationToken token)
        {
            for (int attempt = 0; attempt < 50; attempt++)
            {
                await Task.Delay(40, token);
                var sequence = GetClipboardSequenceNumber();
                try
                {
                    // Reading also asks applications such as Explorer to render delayed file formats.
                    var items = Read();
                    if (sequence != before && GetClipboardSequenceNumber() == sequence) return items;
                }
                catch (ExternalException) { }
                catch (ClipboardTransferError) {
                    if (sequence != before && GetClipboardSequenceNumber() == sequence) throw;
                }
            }
            throw new ClipboardTransferError("clipboard_unchanged");
        }

        public static ClipboardContents Decode(Dictionary<string, object> reply)
        {
            var paths = reply.Item<IEnumerable>("paths");
            return new ClipboardContents(reply.Item<string>("text"), paths == null ? new string[0] : paths.Cast<string>().ToArray());
        }

        public static void Publish(ClipboardContents items)
        {
            var data = new DataObject();
            if (items.Text != null)
            {
                data.SetData(DataFormats.UnicodeText, items.Text);
                Clipboard.SetDataObject(data, true);
                return;
            }
            if (items.Paths.Length == 0) throw new ClipboardTransferError("clipboard_unsupported");
            data.SetData(DataFormats.FileDrop, items.Paths);
            using (var effect = new MemoryStream(BitConverter.GetBytes(1)))
            {
                // The received files are staged for copying into Explorer's destination.
                data.SetData("Preferred DropEffect", effect);
                Clipboard.SetDataObject(data, true);
            }
        }

        public static string CreateFolder()
        {
            var root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "KoKo", "Clipboard");
            Directory.CreateDirectory(root);
            var expiry = DateTime.UtcNow.AddDays(-1);
            foreach (var folder in new DirectoryInfo(root).EnumerateDirectories("KoKo-*"))
            {
                Guid marker;
                if (Guid.TryParseExact(folder.Name.Substring(5), "N", out marker)
                    && (folder.Attributes & FileAttributes.ReparsePoint) == 0 && folder.CreationTimeUtc < expiry)
                    DiscardFolder(folder.FullName);
            }
            var target = Path.Combine(root, "KoKo-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(target);
            return target;
        }

        public static void DiscardFolder(string folder)
        {
            try { Directory.Delete(folder, true); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }

        public static string ErrorText(string code)
        {
            switch (code)
            {
                case "clipboard_unsupported": return "剪贴板里没有可传输的文件或文字。";
                case "clipboard_unchanged": return "没有检测到新的复制内容。";
                case "clipboard_replaced": return "已保留本机剪贴板里的新内容。";
                case "clipboard_file_permission": return "KoKo 无法访问所选文件或文件夹。";
                case "clipboard_invalid": return "这批文件的名称或路径无法在接收设备上使用。";
                case "clipboard_busy": return "正在处理另一项剪贴板操作。";
                default: return "剪贴板传输失败。";
            }
        }
    }
}
