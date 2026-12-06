# Screenshot one top-level window of the running Drime OD app (by exact title) into a PNG.
# Only that window's rectangle is captured, nothing else on screen.
param([Parameter(Mandatory)] [string]$Title, [Parameter(Mandatory)] [string]$Out)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System; using System.Runtime.InteropServices; using System.Text;
public static class W {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int s);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
}
"@
[void][W]::SetProcessDPIAware()
$procs = (Get-Process drime-od-app -ErrorAction SilentlyContinue).Id
$found = [IntPtr]::Zero
[W]::EnumWindows({ param($h, $l)
  $sb = New-Object System.Text.StringBuilder 256
  [void][W]::GetWindowText($h, $sb, 256)
  $pid2 = 0; [void][W]::GetWindowThreadProcessId($h, [ref]$pid2)
  if ($sb.ToString() -eq $Title -and [W]::IsWindowVisible($h) -and ($procs -contains $pid2)) { $script:found = $h; return $false }
  return $true }, [IntPtr]::Zero) | Out-Null
if ($found -eq [IntPtr]::Zero) { Write-Error "window '$Title' not found/visible"; exit 1 }
$r = New-Object W+RECT; $wr = New-Object W+RECT
[void][W]::DwmGetWindowAttribute($found, 9, [ref]$r, 16)   # visible frame
[void][W]::GetWindowRect($found, [ref]$wr)                 # incl. invisible resize borders
$fw = $wr.R - $wr.L; $fh = $wr.B - $wr.T
$full = New-Object System.Drawing.Bitmap $fw, $fh
$g = [System.Drawing.Graphics]::FromImage($full)
$hdc = $g.GetHdc()
[void][W]::PrintWindow($found, $hdc, 2)  # PW_RENDERFULLCONTENT: works for WebView2 and occluded windows
$g.ReleaseHdc($hdc)
$w = $r.R - $r.L; $h = $r.B - $r.T
$x0 = [Math]::Max(0, $r.L - $wr.L); $y0 = [Math]::Max(0, $r.T - $wr.T)
$w = [Math]::Min($w, $fw - $x0); $h = [Math]::Min($h, $fh - $y0)
$bmp = $full.Clone((New-Object System.Drawing.Rectangle $x0, $y0, $w, $h), $full.PixelFormat)
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
"$w x $h -> $Out"
