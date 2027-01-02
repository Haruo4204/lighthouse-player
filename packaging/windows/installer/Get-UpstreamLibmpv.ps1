param(
    [Parameter(Mandatory)] [string] $InstalledDll,
    [Parameter(Mandatory)] [string] $Stage,
    [switch] $Install
)

$ErrorActionPreference = 'Stop'
function Get-Sha256([string] $Path) {
    $stream = [IO.File]::OpenRead($Path)
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-', '')
    }
    finally {
        $sha256.Dispose()
        $stream.Dispose()
    }
}
try {
    $pin = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'libmpv-provenance.json') -Raw | ConvertFrom-Json
    $output = Join-Path $Stage 'libmpv-2.dll'
    if ($Install) {
        if ((Get-Sha256 $output) -ne $pin.dll_sha256) {
            throw 'The staged playback library checksum did not match.'
        }
        [IO.File]::Copy($output, $InstalledDll, $true)
        if ((Get-Sha256 $InstalledDll) -ne $pin.dll_sha256) {
            throw 'The installed playback library checksum did not match.'
        }
        exit 0
    }
    if ((Test-Path -LiteralPath $InstalledDll -PathType Leaf) -and
        (Get-Sha256 $InstalledDll) -eq $pin.dll_sha256) {
        Copy-Item -LiteralPath $InstalledDll -Destination $output
    }
    else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $archive = Join-Path $Stage 'upstream-libmpv.zip'
        $request = [Net.WebRequest]::Create($pin.download_url)
        $request.Timeout = 180000
        $request.ReadWriteTimeout = 180000
        $response = $request.GetResponse()
        try {
            $download = $response.GetResponseStream()
            $file = [IO.File]::Create($archive)
            try {
                $download.CopyTo($file)
            }
            finally {
                $file.Dispose()
                $download.Dispose()
            }
        }
        finally {
            $response.Dispose()
        }
        if ((Get-Sha256 $archive) -ne $pin.archive_sha256) {
            throw 'The upstream playback archive checksum did not match.'
        }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $dll = $zip.GetEntry('libmpv-2.dll')
            if ($null -eq $dll) { throw 'The playback library is missing from the archive.' }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($dll, $output, $true)
        }
        finally {
            $zip.Dispose()
        }
    }
    if ((Get-Sha256 $output) -ne $pin.dll_sha256) {
        throw 'The playback library checksum did not match.'
    }
}
catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
