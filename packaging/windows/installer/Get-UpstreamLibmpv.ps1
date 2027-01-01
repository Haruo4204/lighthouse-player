param(
    [Parameter(Mandatory)] [string] $InstalledDll,
    [Parameter(Mandatory)] [string] $Stage
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
    $pin = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'libmpv-provenance.json') -Raw | ConvertFrom-Json
    $output = Join-Path $Stage 'libmpv-2.dll'
    if ((Test-Path -LiteralPath $InstalledDll -PathType Leaf) -and
        (Get-FileHash -LiteralPath $InstalledDll -Algorithm SHA256).Hash -eq $pin.dll_sha256) {
        Copy-Item -LiteralPath $InstalledDll -Destination $output
    }
    else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $archive = Join-Path $Stage 'upstream-libmpv.zip'
        Invoke-WebRequest -Uri $pin.download_url -OutFile $archive -UseBasicParsing -TimeoutSec 180
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $pin.archive_sha256) {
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
    if ((Get-FileHash -LiteralPath $output -Algorithm SHA256).Hash -ne $pin.dll_sha256) {
        throw 'The playback library checksum did not match.'
    }
}
catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
