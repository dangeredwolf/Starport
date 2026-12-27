# Makes the icons next to the clock out of Icon\Tray.svg. Run it after changing that picture.
# Windows does not recolor these itself, so there is one for a light taskbar and one for a dark one.
# Only the paths of the picture are read, and drawn as lines. Its colors are ignored.
param(
    [string] $Source = (Join-Path $PSScriptRoot '..\Icon\Tray.svg'),
    [string] $Target = (Join-Path $PSScriptRoot '..\Starport\Assets'))
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName PresentationCore, WindowsBase

$svg = [xml] (Get-Content -Raw -LiteralPath $Source)
$box = [double] ($svg.svg.viewBox -split ' ')[2]
$paths = @($svg.svg.path)

function New-Picture([int] $Size, [System.Windows.Media.Brush] $Color) {
    $visual = New-Object System.Windows.Media.DrawingVisual
    $context = $visual.RenderOpen()
    $context.PushTransform((New-Object System.Windows.Media.ScaleTransform ($Size / $box), ($Size / $box)))
    foreach ($path in $paths) {
        $width = if ($path.'stroke-width') { [double] $path.'stroke-width' } else { 1 }
        $pen = New-Object System.Windows.Media.Pen $Color, $width
        $pen.LineJoin = 'Round'
        $context.DrawGeometry($null, $pen, [System.Windows.Media.Geometry]::Parse($path.d))
    }
    $context.Close()

    $bitmap = New-Object System.Windows.Media.Imaging.RenderTargetBitmap $Size, $Size, 96, 96, ([System.Windows.Media.PixelFormats]::Pbgra32)
    $bitmap.Render($visual)
    $encoder = New-Object System.Windows.Media.Imaging.PngBitmapEncoder
    $encoder.Frames.Add([System.Windows.Media.Imaging.BitmapFrame]::Create($bitmap))
    $stream = New-Object System.IO.MemoryStream
    $encoder.Save($stream)
    , $stream.ToArray()
}

# The small icon at the usual display scales.
$sizes = 16, 20, 24, 28, 32, 40, 48, 64
# Named after the taskbar they go on.
$icons = @{ 'TrayLight.ico' = [System.Windows.Media.Brushes]::Black; 'TrayDark.ico' = [System.Windows.Media.Brushes]::White }
foreach ($icon in $icons.GetEnumerator()) {
    $pictures = $sizes | ForEach-Object { , (New-Picture $_ $icon.Value) }
    $file = New-Object System.IO.MemoryStream
    $writer = New-Object System.IO.BinaryWriter $file
    $writer.Write([uint16] 0); $writer.Write([uint16] 1); $writer.Write([uint16] $sizes.Count)
    $offset = 6 + 16 * $sizes.Count
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $size = [byte] $sizes[$i]
        $writer.Write($size); $writer.Write($size); $writer.Write([uint16] 0)
        $writer.Write([uint16] 1); $writer.Write([uint16] 32)
        $writer.Write([uint32] $pictures[$i].Length); $writer.Write([uint32] $offset)
        $offset += $pictures[$i].Length
    }
    $pictures | ForEach-Object { $writer.Write([byte[]] $_) }
    [System.IO.File]::WriteAllBytes([System.IO.Path]::GetFullPath((Join-Path $Target $icon.Key)), $file.ToArray())
}
