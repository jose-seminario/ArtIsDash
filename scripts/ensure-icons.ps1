# Genera iconos minimalistas ArtIsDash (negro/grafito + acento rojo) en src-tauri/icons/
# unicamente cuando no existen. Pensado para ejecutarse dentro de GitHub Actions (windows-2022).
$ErrorActionPreference = "Stop"

$iconDir = Join-Path $PSScriptRoot "..\src-tauri\icons"
if (-not (Test-Path $iconDir)) {
    New-Item -ItemType Directory -Path $iconDir -Force | Out-Null
}

Add-Type -AssemblyName System.Drawing

function New-ArtIsDashBitmap([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.Clear([System.Drawing.Color]::FromArgb(255, 11, 13, 18))

    $penSize = [Math]::Max(2, [int]($size / 14))
    $borderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 38, 42, 52), $penSize)
    $pad = [int]($penSize / 2)
    $g.DrawRectangle($borderPen, $pad, $pad, $size - $penSize, $size - $penSize)

    # Tres barras de ecualizador en rojo acento
    $redBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 225, 29, 46))
    $whiteBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 232, 235, 240))
    $barW = [Math]::Max(2, [int]($size * 0.14))
    $gap = [Math]::Max(2, [int]($size * 0.08))
    $totalW = ($barW * 3) + ($gap * 2)
    $startX = [int](($size - $totalW) / 2)
    $baseY = [int]($size * 0.78)

    $h1 = [int]($size * 0.32)
    $h2 = [int]($size * 0.56)
    $h3 = [int]($size * 0.42)

    $g.FillRectangle($whiteBrush, $startX, $baseY - $h1, $barW, $h1)
    $g.FillRectangle($redBrush, $startX + $barW + $gap, $baseY - $h2, $barW, $h2)
    $g.FillRectangle($whiteBrush, $startX + ($barW + $gap) * 2, $baseY - $h3, $barW, $h3)

    $redBrush.Dispose()
    $whiteBrush.Dispose()
    $borderPen.Dispose()
    $g.Dispose()
    return $bmp
}

function Save-PngIfMissing([string]$name, [int]$size) {
    $path = Join-Path $iconDir $name
    if (-not (Test-Path $path)) {
        $bmp = New-ArtIsDashBitmap $size
        $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
        $bmp.Dispose()
        Write-Host "Generated $path"
    }
}

Save-PngIfMissing "32x32.png" 32
Save-PngIfMissing "128x128.png" 128
Save-PngIfMissing "128x128@2x.png" 256

$icoPath = Join-Path $iconDir "icon.ico"
if (-not (Test-Path $icoPath)) {
    # Empaquetado ICO valido con payload PNG de 256x256 (soportado desde Windows Vista+)
    $pngBytes = [System.IO.File]::ReadAllBytes((Join-Path $iconDir "128x128@2x.png"))
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($ms)
    # ICONDIR header
    $bw.Write([UInt16]0)     # reserved
    $bw.Write([UInt16]1)     # type: 1 = icon
    $bw.Write([UInt16]1)     # count
    # ICONDIRENTRY
    $bw.Write([Byte]0)       # width (0 = 256)
    $bw.Write([Byte]0)       # height (0 = 256)
    $bw.Write([Byte]0)       # color palette
    $bw.Write([Byte]0)       # reserved
    $bw.Write([UInt16]1)     # planes
    $bw.Write([UInt16]32)    # bpp
    $bw.Write([UInt32]$pngBytes.Length)
    $bw.Write([UInt32]22)    # image offset (6 + 16)
    $bw.Write($pngBytes)
    [System.IO.File]::WriteAllBytes($icoPath, $ms.ToArray())
    $bw.Dispose()
    $ms.Dispose()
    Write-Host "Generated $icoPath"
}
