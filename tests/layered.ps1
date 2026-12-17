# A throwaway window that is an ordinary Win32 window but draws itself with UpdateLayeredWindow
# (per-pixel alpha), as overlays and some games and tools do. It takes posted mouse messages as
# any classic window does, so deskcrew has to post them and never fall back to the pen.
# Everything that reaches it is logged.
param([string]$Title, [string]$Log, [int]$X = 200, [int]$Y = 120, [switch]$Quiet)
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public class LayeredPad : Form
{
    [StructLayout(LayoutKind.Sequential)] struct PT { public int x, y; }
    [StructLayout(LayoutKind.Sequential)] struct SZ { public int cx, cy; }
    [StructLayout(LayoutKind.Sequential, Pack = 1)] struct BLEND { public byte Op, Flags, Alpha, Format; }
    [DllImport("user32.dll", SetLastError = true)] static extern bool UpdateLayeredWindow(IntPtr hwnd, IntPtr hdcDst, ref PT dst, ref SZ size, IntPtr hdcSrc, ref PT src, int key, ref BLEND blend, int flags);
    [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr hwnd);
    [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr hwnd, IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr dc);
    [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr dc, IntPtr obj);
    [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr obj);

    protected override bool ShowWithoutActivation { get { return true; } }

    public string LogPath;
    public void Note(string text) { File.AppendAllText(LogPath, text + "\n"); }

    protected override CreateParams CreateParams
    {
        get { CreateParams cp = base.CreateParams; cp.ExStyle |= 0x80000; return cp; }
    }

    public void Draw()
    {
        using (Bitmap bitmap = new Bitmap(Width, Height, System.Drawing.Imaging.PixelFormat.Format32bppArgb))
        {
            using (Graphics g = Graphics.FromImage(bitmap))
            {
                g.Clear(Color.FromArgb(255, 250, 240, 0));
                // A fully transparent corner, so the alpha really is per pixel.
                using (Brush hole = new SolidBrush(Color.FromArgb(0, 0, 0, 0)))
                {
                    g.CompositingMode = System.Drawing.Drawing2D.CompositingMode.SourceCopy;
                    g.FillRectangle(hole, 0, 0, 20, 20);
                }
            }
            IntPtr screen = GetDC(IntPtr.Zero);
            IntPtr memory = CreateCompatibleDC(screen);
            IntPtr hbitmap = bitmap.GetHbitmap(Color.FromArgb(0));
            IntPtr old = SelectObject(memory, hbitmap);
            PT at = new PT { x = Left, y = Top };
            SZ size = new SZ { cx = Width, cy = Height };
            PT src = new PT();
            BLEND blend = new BLEND { Op = 0, Flags = 0, Alpha = 255, Format = 1 };
            bool done = UpdateLayeredWindow(Handle, screen, ref at, ref size, memory, ref src, 0, ref blend, 2);
            SelectObject(memory, old);
            DeleteObject(hbitmap);
            DeleteDC(memory);
            ReleaseDC(IntPtr.Zero, screen);
            Note(done ? "layered" : "layered failed " + Marshal.GetLastWin32Error());
        }
    }

    protected override void OnMouseDown(MouseEventArgs e) { Note("down " + e.Button + " " + e.X + "," + e.Y); base.OnMouseDown(e); }
    protected override void OnMouseUp(MouseEventArgs e) { Note("up " + e.Button + " " + e.X + "," + e.Y); base.OnMouseUp(e); }
}
'@
$form = New-Object LayeredPad
$form.LogPath = $Log
$form.Text = $Title
$form.FormBorderStyle = 'None'
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point($X, $Y)
$form.Size = New-Object System.Drawing.Size(420, 300)
$form.Add_Shown({ $form.Draw(); [System.IO.File]::AppendAllText($Log, "ready`n") })
[System.Windows.Forms.Application]::Run($form)
