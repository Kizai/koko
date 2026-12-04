using System;
using System.ComponentModel;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Runtime.InteropServices;
using System.Windows.Forms;

namespace KoKo.WindowsApp
{
    sealed class TrayMenu : ContextMenuStrip
    {
        [DllImport("user32.dll")]
        static extern IntPtr MonitorFromPoint(Point point, uint flags);
        [DllImport("shcore.dll")]
        static extern int GetDpiForMonitor(IntPtr monitor, int type, out uint x, out uint y);

        Font labelFont, symbolFont;
        float scale;
        readonly ToolStripMenuItem lockItem;
        readonly Func<bool> canLock;

        public TrayMenu(Action show, Func<bool> canLock, Action lockDown, Action help, Action update, Action quit)
        {
            this.canLock = canLock;
            ShowImageMargin = false;
            ShowCheckMargin = false;
            AutoSize = false;
            LayoutStyle = ToolStripLayoutStyle.Flow;
            var layout = (FlowLayoutSettings)LayoutSettings;
            layout.FlowDirection = FlowDirection.TopDown;
            layout.WrapContents = false;
            Renderer = new MenuRenderer(this);
            AddCommand("显示主界面", "\uE80F", show);
            lockItem = AddCommand("安全锁定", "\uE72E", lockDown);
            AddCommand("帮助与反馈", "?", help);
            Items.Add(new ToolStripSeparator());
            AddCommand("检查更新", "\uE72C", update);
            Items.Add(new ToolStripSeparator());
            AddCommand("退出", "\uE7E8", quit);
        }

        ToolStripMenuItem AddCommand(string label, string symbol, Action action)
        {
            var item = new ToolStripMenuItem(label, null, (sender, args) => action()) { Tag = symbol };
            Items.Add(item);
            return item;
        }

        int Px(float value) { return (int)Math.Round(value * scale); }

        protected override void OnOpening(CancelEventArgs e)
        {
            uint x, y;
            var monitor = MonitorFromPoint(Cursor.Position, 2);
            var nextScale = GetDpiForMonitor(monitor, 0, out x, out y) == 0 ? x / 96f : 1f;
            if (scale != nextScale)
            {
                scale = nextScale;
                if (labelFont != null) labelFont.Dispose();
                if (symbolFont != null) symbolFont.Dispose();
                labelFont = new Font("Microsoft YaHei UI", 13 * scale, GraphicsUnit.Pixel);
                symbolFont = new Font("Segoe MDL2 Assets", 15 * scale, GraphicsUnit.Pixel);
                Padding = new Padding(Px(5));
                int height = Padding.Vertical;
                foreach (ToolStripItem item in Items)
                {
                    item.AutoSize = false;
                    item.Margin = Padding.Empty;
                    item.Size = new Size(Px(144), Px(item is ToolStripSeparator ? 7 : 32));
                    height += item.Height;
                }
                Size = new Size(Px(144) + Padding.Horizontal, height);
                using (var outline = Rounded(0, 0, Width, Height, Px(8)))
                    Region = new Region(outline);
            }
            lockItem.Enabled = canLock();
            base.OnOpening(e);
        }

        static GraphicsPath Rounded(int x, int y, int width, int height, int radius)
        {
            var path = new GraphicsPath();
            int d = 2 * radius;
            path.AddArc(x, y, d, d, 180, 90);
            path.AddArc(x + width - d, y, d, d, 270, 90);
            path.AddArc(x + width - d, y + height - d, d, d, 0, 90);
            path.AddArc(x, y + height - d, d, d, 90, 90);
            path.CloseFigure();
            return path;
        }

        protected override void Dispose(bool disposing)
        {
            if (disposing)
            {
                if (labelFont != null) labelFont.Dispose();
                if (symbolFont != null) symbolFont.Dispose();
            }
            base.Dispose(disposing);
        }

        sealed class MenuRenderer : ToolStripRenderer
        {
            readonly TrayMenu menu;
            public MenuRenderer(TrayMenu menu) { this.menu = menu; }
            static bool HighContrast { get { return SystemInformation.HighContrast; } }
            protected override void OnRenderToolStripBackground(ToolStripRenderEventArgs e)
            {
                e.Graphics.Clear(HighContrast ? SystemColors.Menu : Color.FromArgb(251, 251, 252));
            }
            protected override void OnRenderToolStripBorder(ToolStripRenderEventArgs e)
            {
                e.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
                using (var pen = new Pen(HighContrast ? SystemColors.MenuText : Color.FromArgb(213, 214, 217)))
                using (var path = Rounded(0, 0, menu.Width - 1, menu.Height - 1, menu.Px(8)))
                    e.Graphics.DrawPath(pen, path);
            }
            protected override void OnRenderMenuItemBackground(ToolStripItemRenderEventArgs e)
            {
                if (!e.Item.Enabled || !e.Item.Selected) return;
                e.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
                using (var fill = new SolidBrush(HighContrast ? SystemColors.Highlight : Color.FromArgb(232, 233, 236)))
                using (var path = Rounded(0, 0, e.Item.Width, e.Item.Height, menu.Px(4)))
                    e.Graphics.FillPath(fill, path);
            }
            protected override void OnRenderItemText(ToolStripItemTextRenderEventArgs e)
            {
                var color = !e.Item.Enabled ? SystemColors.GrayText :
                    HighContrast ? (e.Item.Selected ? SystemColors.HighlightText : SystemColors.MenuText) : Color.FromArgb(36, 37, 40);
                const TextFormatFlags flags = TextFormatFlags.VerticalCenter | TextFormatFlags.SingleLine | TextFormatFlags.NoPadding;
                var icon = new Rectangle(menu.Px(7), 0, menu.Px(22), e.Item.Height);
                var symbol = (string)e.Item.Tag;
                if (symbol == "?")
                {
                    int size = menu.Px(15);
                    e.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
                    using (var pen = new Pen(color, menu.scale))
                        e.Graphics.DrawEllipse(pen, icon.Left + (icon.Width - size) / 2, (icon.Height - size) / 2, size, size);
                }
                TextRenderer.DrawText(e.Graphics, symbol, symbol == "?" ? menu.labelFont : menu.symbolFont, icon, color, flags | TextFormatFlags.HorizontalCenter);
                int left = menu.Px(36);
                TextRenderer.DrawText(e.Graphics, e.Text, menu.labelFont, new Rectangle(left, 0, e.Item.Width - left, e.Item.Height), color, flags);
            }
            protected override void OnRenderSeparator(ToolStripSeparatorRenderEventArgs e)
            {
                int y = e.Item.Height / 2;
                using (var pen = new Pen(HighContrast ? SystemColors.MenuText : Color.FromArgb(225, 225, 228)))
                    e.Graphics.DrawLine(pen, menu.Px(5), y, e.Item.Width - menu.Px(5), y);
            }
        }
    }
}
