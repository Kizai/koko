param([Parameter(Mandatory=$true)][string]$BuildDir)
$ErrorActionPreference = 'Stop'
$name = 'fdk-aac-2.0.3'
$source = Join-Path $BuildDir $name
$archive = "$source.tar.gz"
$hash = 'E25671CD96B10BAD896AA42AB91A695A9E573395262BAED4E4A2FF178D6A3A78'
if (!(Test-Path -LiteralPath $archive)) {
    Invoke-WebRequest -UseBasicParsing -Uri 'https://codeload.github.com/mstorsjo/fdk-aac/tar.gz/refs/tags/v2.0.3' -OutFile "$archive.download"
    if ((Get-FileHash "$archive.download").Hash -ne $hash) { throw 'Unexpected FDK AAC source checksum' }
    Move-Item -LiteralPath "$archive.download" -Destination $archive -Force
}
if ((Get-FileHash $archive).Hash -ne $hash) { throw 'Unexpected FDK AAC source checksum' }
$work = Join-Path $BuildDir "$name-msvc-x64"
$library = Join-Path $work 'fdk.lib'
if (!(Test-Path -LiteralPath $library) -or !(Test-Path -LiteralPath "$source/NOTICE")) {
    & tar.exe -xf $archive -C $BuildDir
    if ($LASTEXITCODE -ne 0) { throw 'Cannot unpack FDK AAC' }
    $modules = Get-ChildItem -LiteralPath $source -Directory -Filter 'lib*'
    $includes = $modules | ForEach-Object { '/I' + $_.FullName + '/include' }
    foreach ($module in $modules) {
        $objects = Join-Path $work $module.Name
        New-Item -Type Directory -Path $objects -Force | Out-Null
        $files = Get-ChildItem -LiteralPath "$($module.FullName)/src" -Filter '*.cpp' -File
        Push-Location -LiteralPath $objects
        try {
            & cl.exe /nologo /MP4 /c /O2 /MT /EHsc /w /D_CRT_SECURE_NO_WARNINGS @includes $files.FullName | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot build $($module.Name)" }
        } finally { Pop-Location }
    }
    $objects = Get-ChildItem -LiteralPath $work -File -Recurse -Filter '*.obj'
    $response = Join-Path $work 'objects.rsp'
    [IO.File]::WriteAllLines($response, [string[]]($objects | ForEach-Object { '"' + $_.FullName + '"' }), [Text.Encoding]::Unicode)
    & lib.exe /nologo "/out:$library.tmp" "@$response" | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Cannot link FDK AAC' }
    Move-Item -LiteralPath "$library.tmp" -Destination $library -Force
}
