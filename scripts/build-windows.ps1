$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
$buildDir = Join-Path $repoRoot 'target/koko-windows'
$archive = Join-Path $buildDir 'KoKo-Windows-x64.zip'

function New-KokoWindowsIcon([string]$sourcePath, [string]$outputPath) {
    Add-Type -AssemblyName System.Drawing
    $source = [Drawing.Bitmap]::new($sourcePath)
    $sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
    $frames = [Collections.Generic.List[byte[]]]::new()
    try {
        # Trim the logo's transparent outer padding so the mark stays legible in the tray.
        $inset = [int]($source.Width * 0.07)
        foreach ($size in $sizes) {
            $bitmap = [Drawing.Bitmap]::new($size, $size, [Drawing.Imaging.PixelFormat]::Format32bppArgb)
            $graphics = [Drawing.Graphics]::FromImage($bitmap)
            $frame = [IO.MemoryStream]::new()
            try {
                $graphics.InterpolationMode = [Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
                $graphics.PixelOffsetMode = [Drawing.Drawing2D.PixelOffsetMode]::HighQuality
                $destination = [Drawing.Rectangle]::new(0, 0, $size, $size)
                $graphics.DrawImage($source, $destination, $inset, $inset, ($source.Width - 2 * $inset),
                    ($source.Height - 2 * $inset), [Drawing.GraphicsUnit]::Pixel)
                $bitmap.Save($frame, [Drawing.Imaging.ImageFormat]::Png)
                $frames.Add($frame.ToArray())
            }
            finally {
                $frame.Dispose()
                $graphics.Dispose()
                $bitmap.Dispose()
            }
        }
    }
    finally { $source.Dispose() }

    $writer = [IO.BinaryWriter]::new([IO.File]::Create($outputPath))
    try {
        $writer.Write([uint16]0)
        $writer.Write([uint16]1)
        $writer.Write([uint16]$frames.Count)
        $offset = 6 + 16 * $frames.Count
        for ($index = 0; $index -lt $sizes.Count; $index++) {
            # ICO uses a zero byte for 256 px and a 16-byte directory entry per image.
            $dimension = [byte]($sizes[$index] % 256)
            $writer.Write($dimension)
            $writer.Write($dimension)
            $writer.Write([uint16]0)
            $writer.Write([uint16]1)
            $writer.Write([uint16]32)
            $writer.Write([uint32]$frames[$index].Length)
            $writer.Write([uint32]$offset)
            $offset += $frames[$index].Length
        }
        foreach ($frame in $frames) { $writer.Write($frame) }
    }
    finally { $writer.Dispose() }
}

Push-Location -LiteralPath $repoRoot
$previousRustFlags = $env:RUSTFLAGS
try {
    # Include the MSVC runtime so the ZIP can run on machines without build tools.
    $env:RUSTFLAGS = "$previousRustFlags -C target-feature=+crt-static".Trim()
    cargo build --locked --release --target $target --target-dir $buildDir `
        -p koko-host-windows -p koko-daemon -p koko-agent --bin koko-host --bin koko-daemon --bin koko-agent
    if ($LASTEXITCODE -ne 0) { throw "KoKo Windows build failed ($LASTEXITCODE)" }

    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed ($LASTEXITCODE)" }
    $version = ($metadata | ConvertFrom-Json).packages[0].version
    $binDir = Join-Path $buildDir "$target/release"
    $framework = Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319'
    $wpf = Join-Path $framework 'WPF'
    $appDir = Join-Path $repoRoot 'apps/koko-windows'
    $appBuild = Join-Path $buildDir 'app'
    New-Item -ItemType Directory -Force -Path $appBuild | Out-Null
    $app = Join-Path $appBuild 'KoKo.exe'
    $decoder = Join-Path $appBuild 'KoKo.Video.dll'
    if (!(Get-Command cl.exe -ErrorAction SilentlyContinue)) {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
        $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        Import-Module (Join-Path $vs 'Common7/Tools/Microsoft.VisualStudio.DevShell.dll')
        Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64'
    }
    & cl.exe /nologo /O2 /EHsc /MT /LD /utf-8 "/Fo$appBuild/VideoDecoder.obj" "$appDir/VideoDecoder.cpp" /link "/out:$decoder" "/implib:$appBuild/VideoDecoder.lib" mfplat.lib mf.lib mfuuid.lib d3d11.lib d3d9.lib user32.lib ole32.lib
    if ($LASTEXITCODE -ne 0) { throw "KoKo video decoder build failed ($LASTEXITCODE)" }
    & (Join-Path $PSScriptRoot 'build-windows-aac.ps1') $buildDir
    $aac = Join-Path $buildDir 'fdk-aac-2.0.3'
    $audio = Join-Path $appBuild 'KoKo.Audio.dll'
    & cl.exe /nologo /std:c++17 /O2 /MT /EHsc /LD /utf-8 "/I$aac/libSYS/include" "/I$aac/libAACdec/include" "/Fo$appBuild/AudioPlayer.obj" "$appDir/AudioPlayer.cpp" /link "/out:$audio" "/implib:$appBuild/AudioPlayer.lib" "$aac-msvc-x64/fdk.lib" ole32.lib
    if ($LASTEXITCODE -ne 0) { throw "KoKo audio decoder build failed ($LASTEXITCODE)" }
    $audioNotice = Join-Path $appBuild 'FDK-AAC-NOTICE.txt'
    Copy-Item -LiteralPath "$aac/NOTICE" -Destination $audioNotice -Force
    $logo = Join-Path $repoRoot 'docs/assets/koko-logo.png'
    $icon = Join-Path $appBuild 'KoKo.ico'
    New-KokoWindowsIcon $logo $icon
    # The in-app updater compares this version with the vMAJOR.MINOR.PATCH release tags.
    $versionSource = Join-Path $appBuild 'Version.cs'
    Set-Content -LiteralPath $versionSource -Encoding UTF8 -Value @(
        'using System.Reflection;'
        "[assembly: AssemblyVersion(""$version.0"")]"
        "[assembly: AssemblyFileVersion(""$version.0"")]"
        "[assembly: AssemblyInformationalVersion(""$version"")]"
    )
    $references = @('System.dll', 'System.Core.dll', 'System.Drawing.dll', 'System.Security.dll', 'System.Windows.Forms.dll', 'System.Web.Extensions.dll', 'System.Xaml.dll',
        'System.IO.Compression.dll', 'System.IO.Compression.FileSystem.dll') |
        ForEach-Object { '/reference:' + (Join-Path $framework $_) }
    $references += @('WindowsBase.dll', 'PresentationCore.dll', 'PresentationFramework.dll', 'UIAutomationTypes.dll') |
        ForEach-Object { '/reference:' + (Join-Path $wpf $_) }
    $sources = @(Get-ChildItem -LiteralPath $appDir -Filter '*.cs' -File | Select-Object -ExpandProperty FullName) + $versionSource
    & (Join-Path $framework 'csc.exe') /nologo /target:winexe /platform:x64 /optimize+ /warnaserror+ /codepage:65001 `
        "/out:$app" "/win32manifest:$appDir\KoKo.manifest" "/win32icon:$icon" "/resource:$appDir\MainWindow.xaml,MainWindow.xaml" `
        "/resource:$appDir\RemoteSession.xaml,RemoteSession.xaml" "/resource:$logo,KokoLogo.png" "/resource:$icon,KoKo.ico" `
        "/resource:$appDir\assets\device-cover.jpg,DeviceCover.jpg" @references @sources
    if ($LASTEXITCODE -ne 0) { throw "KoKo Windows UI build failed ($LASTEXITCODE)" }

    $files = @(
        $app
        $decoder
        $audio
        $audioNotice
        "$aac.tar.gz"
        (Join-Path $binDir 'koko-host.exe')
        (Join-Path $binDir 'koko-daemon.exe')
        (Join-Path $binDir 'koko-agent.exe')
        (Join-Path $repoRoot 'docs/windows-portable.md')
        (Join-Path $repoRoot 'LICENSE')
    )
    Compress-Archive -LiteralPath $files -DestinationPath $archive -Force
    Write-Output $archive
    $portable = Join-Path $buildDir 'KoKo-Portable-Windows-x64.exe'
    & (Join-Path $framework 'csc.exe') /nologo /target:winexe /platform:x64 /optimize+ /warnaserror+ /codepage:65001 `
        "/out:$portable" "/win32manifest:$appDir\KoKo.manifest" "/win32icon:$icon" "/resource:$archive,KoKo.zip" `
        /reference:System.IO.Compression.dll /reference:System.IO.Compression.FileSystem.dll /reference:System.Windows.Forms.dll `
        (Join-Path $PSScriptRoot 'windows-portable/Launcher.cs') $versionSource
    if ($LASTEXITCODE -ne 0) { throw "KoKo portable launcher build failed ($LASTEXITCODE)" }
    Write-Output $portable
    # Upload this file with both packages: the in-app updater installs only downloads that match it.
    $checksums = Join-Path $buildDir 'SHA256SUMS.txt'
    $lines = foreach ($file in @($archive, $portable)) {
        $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $(Split-Path -Leaf $file)"
    }
    [IO.File]::WriteAllText($checksums, (($lines -join "`n") + "`n"), [Text.UTF8Encoding]::new($false))
    Write-Output $checksums
}
finally {
    $env:RUSTFLAGS = $previousRustFlags
    Pop-Location
}
