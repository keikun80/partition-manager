<#
.SYNOPSIS
  Regenerates the application icon: assets\partition-manager.ico (16-256 px, PNG entries)
  and assets\icon-64.rgba (raw RGBA for the egui window icon).
  The generated files are committed; run this only to change the design.
#>
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$root = Split-Path -Parent $PSScriptRoot
$assets = [IO.Path]::Combine($root, "assets")
[IO.Directory]::CreateDirectory($assets) | Out-Null

function New-IconBitmap([int]$size) {
    $bmp = New-Object Drawing.Bitmap $size, $size, ([Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.Clear([Drawing.Color]::Transparent)
    $s = $size / 64.0

    # Rounded dark tile.
    $r = 12 * $s
    $path = New-Object Drawing.Drawing2D.GraphicsPath
    $w = $size - 1
    $path.AddArc(0, 0, 2 * $r, 2 * $r, 180, 90)
    $path.AddArc($w - 2 * $r, 0, 2 * $r, 2 * $r, 270, 90)
    $path.AddArc($w - 2 * $r, $w - 2 * $r, 2 * $r, 2 * $r, 0, 90)
    $path.AddArc(0, $w - 2 * $r, 2 * $r, 2 * $r, 90, 90)
    $path.CloseFigure()
    $g.FillPath((New-Object Drawing.SolidBrush ([Drawing.Color]::FromArgb(255, 32, 40, 56))), $path)

    # Disk bar: blue partition on the left, green growth area on the right.
    $barY = 22 * $s; $barH = 20 * $s
    $g.FillRectangle((New-Object Drawing.SolidBrush ([Drawing.Color]::FromArgb(255, 70, 130, 220))), 8 * $s, $barY, 26 * $s, $barH)
    $g.FillRectangle((New-Object Drawing.SolidBrush ([Drawing.Color]::FromArgb(255, 60, 170, 90))), 35 * $s, $barY, 21 * $s, $barH)

    # Arrow pointing right across the boundary.
    $pen = New-Object Drawing.Pen ([Drawing.Color]::White), ([Math]::Max(1.5, 3.5 * $s))
    $pen.StartCap = [Drawing.Drawing2D.LineCap]::Round
    $pen.EndCap = [Drawing.Drawing2D.LineCap]::Round
    $cy = $barY + $barH / 2
    $g.DrawLine($pen, 20 * $s, $cy, 48 * $s, $cy)
    $g.DrawLine($pen, 48 * $s, $cy, 41 * $s, $cy - 6 * $s)
    $g.DrawLine($pen, 48 * $s, $cy, 41 * $s, $cy + 6 * $s)
    $g.Dispose()
    return $bmp
}

# ICO with PNG-compressed entries (supported since Windows Vista).
$sizes = 16, 24, 32, 48, 64, 128, 256
$pngs = foreach ($sz in $sizes) {
    $bmp = New-IconBitmap $sz
    $ms = New-Object IO.MemoryStream
    $bmp.Save($ms, [Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    , $ms.ToArray()
}
$out = New-Object IO.MemoryStream
$bw = New-Object IO.BinaryWriter $out
$bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $dim = if ($sizes[$i] -ge 256) { 0 } else { $sizes[$i] }
    $bw.Write([byte]$dim); $bw.Write([byte]$dim); $bw.Write([byte]0); $bw.Write([byte]0)
    $bw.Write([uint16]1); $bw.Write([uint16]32)
    $bw.Write([uint32]$pngs[$i].Length); $bw.Write([uint32]$offset)
    $offset += $pngs[$i].Length
}
foreach ($p in $pngs) { $bw.Write($p) }
$bw.Flush()
[IO.File]::WriteAllBytes([IO.Path]::Combine($assets, "partition-manager.ico"), $out.ToArray())

# Raw RGBA 64x64 for eframe's window icon.
$bmp = New-IconBitmap 64
$rgba = New-Object byte[] (64 * 64 * 4)
for ($y = 0; $y -lt 64; $y++) {
    for ($x = 0; $x -lt 64; $x++) {
        $c = $bmp.GetPixel($x, $y)
        $o = ($y * 64 + $x) * 4
        $rgba[$o] = $c.R; $rgba[$o + 1] = $c.G; $rgba[$o + 2] = $c.B; $rgba[$o + 3] = $c.A
    }
}
$bmp.Dispose()
$big = New-IconBitmap 256
$big.Save([IO.Path]::Combine($assets, "icon-256.png"), [Drawing.Imaging.ImageFormat]::Png)
$big.Dispose()
[IO.File]::WriteAllBytes([IO.Path]::Combine($assets, "icon-64.rgba"), $rgba)
Write-Host "wrote assets\partition-manager.ico and assets\icon-64.rgba"
