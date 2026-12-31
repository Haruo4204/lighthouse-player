<#
.SYNOPSIS
    Acquire (explicit flag only) or verify the pinned libmpv-2.dll and
    record its provenance. See docs/PACKAGING.md section 5.

.DESCRIPTION
    The only accepted build is the official mpv v0.42.0 LGPLv3 x86_64
    build (docs/LICENSING.md section 3, docs/PLAYER_SPIKE.md section 6).
    shinchiro/SourceForge builds are GPLv3 and zhongfly is rejected as
    primary. The asset is pinned below (Remediation A1, verified
    2026-12-28; evidence in docs/audit/evidence/remediation-a-provenance.md
    and libmpv-provenance.json beside this script). Any other URL or
    hash is refused: bumping libmpv is a deliberate re-verification,
    not a parameter tweak.

    Safety contract:
      * Plan-only by default. Nothing is downloaded, extracted, or
        written without -Execute.
      * Even with -Execute, nothing is downloaded without -Download.
        The URL/hash defaults are the pinned official asset, never a
        floating "latest" (that would break reproducibility and the
        corresponding-source offer).
      * The DLL is never modified, stripped, or re-signed.
      * Refuses to overwrite an existing DLL whose hash differs.

.EXAMPLE
    # Plan only:
    .\Get-Libmpv.ps1

.EXAMPLE
    # Real acquisition (Windows, deliberate):
    .\Get-Libmpv.ps1 -Execute -Download
#>
[CmdletBinding()]
param(
    [switch]$Execute,
    [switch]$Download,
    # Pinned official asset (Remediation A1). Do not change without
    # re-running the full provenance verification and updating
    # libmpv-provenance.json in the same change.
    [string]$Url = 'https://github.com/mpv-player/mpv/releases/download/v0.42.0/libmpv-v0.42.0-x86_64-w64-mingw32-lgpl.zip',
    [string]$ExpectedArchiveSha256 = '8e5f77430efc53ef175804ba6618527e3af0448a0dcabf04d3cc72659d1a6fce',
    [string]$ExpectedDllSha256 = '94fb87247732c59915cd59808bc582e843a71c22214b7b6c1e5563aa8149cef4',
    [string]$AcquiredBy = 'Get-Libmpv.ps1 (pinned official asset)',
    # Where the verified DLL + provenance record land (staging input).
    [string]$OutDir,
    # Already-downloaded archive to verify instead of downloading.
    [string]$ArchivePath
)

. (Join-Path $PSScriptRoot '_Common.ps1')
Assert-WindowsHost -Execute:$Execute

$repoRoot = Get-RepoRoot
if (-not $OutDir) { $OutDir = Join-Path $repoRoot 'packaging\windows\out\libmpv' }
$dllOut = Join-Path $OutDir 'libmpv-2.dll'
$provenanceOut = Join-Path $OutDir 'libmpv-provenance.json'
$template = Join-Path $PSScriptRoot 'libmpv-provenance.template.json'
# Committed, verified provenance record; the staged copy starts from
# it so licence evidence is preserved, not re-typed at acquisition.
$committedProvenance = Join-Path $PSScriptRoot 'libmpv-provenance.json'
$pinnedUrl = 'https://github.com/mpv-player/mpv/releases/download/v0.42.0/libmpv-v0.42.0-x86_64-w64-mingw32-lgpl.zip'
$pinnedArchiveSha256 = '8e5f77430efc53ef175804ba6618527e3af0448a0dcabf04d3cc72659d1a6fce'
$pinnedDllSha256 = '94fb87247732c59915cd59808bc582e843a71c22214b7b6c1e5563aa8149cef4'
if ($Url -ne $pinnedUrl -or $ExpectedArchiveSha256 -ne $pinnedArchiveSha256 -or $ExpectedDllSha256 -ne $pinnedDllSha256) {
    throw 'Refusing non-pinned libmpv source. Only the official mpv v0.42.0 LGPLv3 x86_64 asset pinned in this script is accepted (shinchiro/zhongfly rejected, docs/LICENSING.md section 3). To bump libmpv, re-verify provenance and update the pins + libmpv-provenance.json together.'
}

if ($Download -and -not $Execute) {
    throw '-Download without -Execute does nothing; add -Execute only when you mean it.'
}

if (-not $Execute) {
    Write-Plan "Verify pinned official mpv v0.42.0 LGPLv3 x86_64 libmpv-2.dll into $OutDir"
    if ($Download) {
        Write-Plan "Download $Url and verify archive SHA-256 $ExpectedArchiveSha256 before extracting anything"
    } elseif ($ArchivePath) {
        Write-Plan "Verify existing archive $ArchivePath against its SHA-256 pin, then extract"
    } else {
        Write-Plan 'Verify an already-present DLL only (no -Download, no -ArchivePath)'
    }
    Write-Plan "Extract libmpv-2.dll unmodified to $dllOut; never strip/re-sign/modify it"
    if ($ExpectedDllSha256) { Write-Plan "Verify DLL SHA-256 $ExpectedDllSha256" }
    Write-Plan "Write provenance record to $provenanceOut from $committedProvenance (corresponding-source bundle + per-component audit still outstanding - see its null fields)"
    Write-Plan 'Re-run with -Execute (plus -Download for acquisition) on Windows to do this.'
    return
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$archive = $ArchivePath
if ($Download) {
    $archive = Join-Path $OutDir (Split-Path -Leaf ([Uri]$Url).AbsolutePath)
    if (Test-Path -LiteralPath $archive) {
        Write-Step "Archive already present, verifying instead of re-downloading: $archive"
    } else {
        Write-Step "Downloading $Url"
        Invoke-WebRequest -Uri $Url -OutFile $archive
    }
}

if ($archive) {
    if (-not (Test-Path -LiteralPath $archive)) { throw "Archive not found: $archive" }
    if ($ExpectedArchiveSha256) {
        Assert-Sha256 -Path $archive -Expected $ExpectedArchiveSha256 -Label 'Archive'
    } else {
        Write-Warning "Archive SHA-256 (record this pin): $(Get-Sha256 -Path $archive)"
    }
    # Official asset is a .zip. If that ever changes, update this
    # deliberately - do not add silent format guessing.
    if ($archive -notmatch '\.zip$') {
        throw "Expected a .zip archive, got: $archive. Verify the official asset format before changing this script."
    }
    $extractDir = Join-Path $OutDir 'extracted'
    Expand-Archive -LiteralPath $archive -DestinationPath $extractDir -Force
    # @(...): a single match is a scalar FileInfo in PS 5.1 and
    # has no .Count under Set-StrictMode (real Haruo failure).
    $found = @(Get-ChildItem -LiteralPath $extractDir -Recurse -Filter 'libmpv-2.dll')
    if ($found.Count -ne 1) {
        throw "Expected exactly one libmpv-2.dll in the archive, found $($found.Count). Inspect the asset layout manually; do not guess."
    }
    if ((Test-Path -LiteralPath $dllOut) -and
        ((Get-Sha256 -Path $dllOut) -ne (Get-Sha256 -Path $found[0].FullName))) {
        throw "Existing $dllOut has a different hash than the archive's DLL. Refusing to overwrite; resolve provenance first."
    }
    Copy-Item -LiteralPath $found[0].FullName -Destination $dllOut -Force
}

if (-not (Test-Path -LiteralPath $dllOut)) {
    throw "No DLL at $dllOut. Supply -ArchivePath or re-run with -Download (pinned official asset)"
}
if ($ExpectedDllSha256) {
    Assert-Sha256 -Path $dllOut -Expected $ExpectedDllSha256 -Label 'libmpv-2.dll'
}
$dllHash = Get-Sha256 -Path $dllOut
$dllSize = (Get-Item -LiteralPath $dllOut).Length
Write-Step "libmpv-2.dll: $dllSize bytes, SHA-256 $dllHash"

# Provenance record: start from the committed verified record, refresh
# acquisition fields. Build-Release.ps1 / Verify-Package.ps1 fail
# closed while required fields (incl. corresponding source) are null.
$recordSource = if (Test-Path -LiteralPath $committedProvenance) { $committedProvenance } else { $template }
$record = Get-Content -LiteralPath $recordSource -Raw | ConvertFrom-Json
$record.download_url = $Url
$record.archive_sha256 = $ExpectedArchiveSha256
$record.dll_sha256 = $dllHash
$record.dll_size_bytes = $dllSize
$record.acquired_on = (Get-Date -Format 'yyyy-MM-dd')
$record.acquired_by = $AcquiredBy
$record.asset_name = 'libmpv-v0.42.0-x86_64-w64-mingw32-lgpl.zip'
$record | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $provenanceOut -Encoding utf8
Write-Step "Wrote $provenanceOut"
Write-Warning 'Provenance distribution fields are INCOMPLETE: licence_evidence.static_component_inventory, licence_evidence.gpl_components_inside_dll, corresponding_source.bundle_url_same_host_as_binary. Distribution packaging fails closed while they are null; only an explicit -PersonalUseUnsigned stage (Alex''s PC, docs/PACKAGING.md section 0) may proceed, with DLL hash/licences/notices still enforced.'
