# make_icons.ps1
# Regenerates every raster/Windows icon from the SVG masters in assets\.
#   assets\<name>.svg
#     -> assets\png\<name>_<size>.png
#     -> assets\icons\hicolor\<size>x<size>\apps\<name>.png   (GTK4 icon theme)
#     -> assets\<name>.ico                                    (exe resource, installer)
#   assets\ribbon\<name>.svg -> assets\ribbon\<name>_<32|48|64>.png (Outlook ribbon buttons,
#     alpha PNG; the add-in picks the size from the system DPI)
#
# Usage: powershell -ExecutionPolicy Bypass -File scripts\make_icons.ps1
# Requires rsvg-convert.exe (default: C:\msys64\ucrt64\bin\rsvg-convert.exe,
# or set -Rsvg / $Env:RSVG_CONVERT).
param(
    [string]$Rsvg = $(if ($Env:RSVG_CONVERT) { $Env:RSVG_CONVERT } else { "C:\msys64\ucrt64\bin\rsvg-convert.exe" }),
    [string[]]$Names = @("spambayes", "spambayes_clues")
)
$ErrorActionPreference = "Stop"
if (-not (Test-Path $Rsvg)) { throw "rsvg-convert not found at '$Rsvg'. Pass -Rsvg <path>." }

$assets = Join-Path (Split-Path -Parent $PSScriptRoot) "assets"
$sizes  = 16, 24, 32, 48, 64, 128, 256

foreach ($name in $Names) {
    $svg = Join-Path $assets "$name.svg"
    if (-not (Test-Path $svg)) { throw "Missing $svg" }
    $pngDir = Join-Path $assets "png"
    New-Item -ItemType Directory -Force -Path $pngDir | Out-Null

    $pngs = @{}
    foreach ($s in $sizes) {
        $png = Join-Path $pngDir "${name}_$s.png"
        & $Rsvg -w $s -h $s -o $png $svg
        if ($LASTEXITCODE -ne 0) { throw "rsvg-convert failed for $svg at $s px" }
        $pngs[$s] = $png

        $themeDir = Join-Path $assets "icons\hicolor\${s}x${s}\apps"
        New-Item -ItemType Directory -Force -Path $themeDir | Out-Null
        Copy-Item -Force $png (Join-Path $themeDir "$name.png")
    }

    # Build a multi-size .ico whose images are PNG-compressed (Vista and later).
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($ms)
    $bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$sizes.Count)
    $offset = 6 + 16 * $sizes.Count
    $blobs = foreach ($s in $sizes) { ,[System.IO.File]::ReadAllBytes($pngs[$s]) }
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $s = $sizes[$i]
        $dim = if ($s -ge 256) { 0 } else { $s }
        $bw.Write([byte]$dim); $bw.Write([byte]$dim)
        $bw.Write([byte]0); $bw.Write([byte]0)
        $bw.Write([uint16]1); $bw.Write([uint16]32)
        $bw.Write([uint32]$blobs[$i].Length); $bw.Write([uint32]$offset)
        $offset += $blobs[$i].Length
    }
    foreach ($b in $blobs) { $bw.Write($b) }
    $bw.Flush()
    [System.IO.File]::WriteAllBytes((Join-Path $assets "$name.ico"), $ms.ToArray())
    Write-Host "Generated $name.ico + PNGs"
}

# Ribbon button images (alpha PNG at 100/150/200% DPI sizes).
$ribbon = Join-Path $assets "ribbon"
foreach ($svg in Get-ChildItem $ribbon -Filter *.svg) {
    foreach ($s in 32, 48, 64) {
        & $Rsvg -w $s -h $s -o (Join-Path $ribbon "$($svg.BaseName)_$s.png") $svg.FullName
        if ($LASTEXITCODE -ne 0) { throw "rsvg-convert failed for $($svg.Name) at $s px" }
    }
    Write-Host "Generated ribbon PNGs for $($svg.BaseName)"
}