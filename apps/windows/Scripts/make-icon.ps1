# Makes the icon of the app out of Icon\Starport.png. Run it after changing that picture.
param(
    [string] $Source = (Join-Path $PSScriptRoot '..\Icon\Starport.png'),
    [string] $Target = (Join-Path $PSScriptRoot '..\Starport\Assets\Starport.ico'))
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$original = New-Object System.Drawing.Bitmap ([System.IO.Path]::GetFullPath($Source))
if ($original.Width -ne $original.Height) { throw "$Source has to be square." }

function New-Picture([int] $Size) {
    $bitmap = New-Object System.Drawing.Bitmap $Size, $Size
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.InterpolationMode = 'HighQualityBicubic'
    $graphics.PixelOffsetMode = 'HighQuality'
    $graphics.CompositingQuality = 'HighQuality'
    # Without this the edges get mixed with the nothing around the picture.
    $attributes = New-Object System.Drawing.Imaging.ImageAttributes
    $attributes.SetWrapMode('TileFlipXY')
    $whole = New-Object System.Drawing.Rectangle 0, 0, $Size, $Size
    $graphics.DrawImage($original, $whole, 0, 0, $original.Width, $original.Height, 'Pixel', $attributes)
    $attributes.Dispose()
    $graphics.Dispose()

    $stream = New-Object System.IO.MemoryStream
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
    , $stream.ToArray()
}

# What Windows asks for at the usual display scales, so that it does not have to resize any itself.
$sizes = 16, 20, 24, 30, 32, 36, 40, 48, 60, 64, 72, 80, 96, 128, 256
$pictures = $sizes | ForEach-Object { , (New-Picture $_) }
$original.Dispose()
$file = New-Object System.IO.MemoryStream
$writer = New-Object System.IO.BinaryWriter $file
$writer.Write([uint16] 0); $writer.Write([uint16] 1); $writer.Write([uint16] $sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    # 256 does not fit into a byte, and is written as 0.
    $size = [byte] ($sizes[$i] % 256)
    $writer.Write($size); $writer.Write($size); $writer.Write([uint16] 0)
    $writer.Write([uint16] 1); $writer.Write([uint16] 32)
    $writer.Write([uint32] $pictures[$i].Length); $writer.Write([uint32] $offset)
    $offset += $pictures[$i].Length
}
$pictures | ForEach-Object { $writer.Write([byte[]] $_) }
[System.IO.File]::WriteAllBytes([System.IO.Path]::GetFullPath($Target), $file.ToArray())
