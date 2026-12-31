# _Common.ps1 - shared helpers for the packaging scripts.
# Dot-sourced by the other scripts in this folder; not run directly.
# Plan-only contract: callers print intentions via Write-Plan and only
# mutate state when their -Execute switch is present. See
# docs/PACKAGING.md. Nothing here has been run on Windows yet.

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Captured at dot-source time: $PSScriptRoot here is this file's folder
# (packaging/windows), regardless of which script dot-sourced us.
$script:PackagingWindowsDir = $PSScriptRoot

function Get-RepoRoot {
    # packaging/windows/_Common.ps1 -> repo root is two levels up.
    return (Resolve-Path (Join-Path $script:PackagingWindowsDir '..\..')).Path
}

function Assert-WindowsHost {
    param([switch]$Execute)
    $isWindows = ($env:OS -eq 'Windows_NT')
    if (-not $isWindows) {
        if ($Execute) {
            throw 'This script must run on Windows with -Execute. Re-run without -Execute for a plan.'
        }
        Write-Warning 'Not a Windows host: plan output only, nothing will be executed.'
    }
}

function Write-Plan {
    param([Parameter(Mandatory)][string]$Message)
    Write-Host "[plan] $Message"
}

function Write-Step {
    param([Parameter(Mandatory)][string]$Message)
    Write-Host "[step] $Message"
}

function Assert-VersionMatchesCargoToml {
    param(
        [Parameter(Mandatory)][string]$Version,
        [Parameter(Mandatory)][string]$RepoRoot
    )
    if ($Version -notmatch '^\d+\.\d+\.\d+([-.+][0-9A-Za-z.-]+)?$') {
        throw "Version '$Version' is not a plain semver version (expected e.g. 0.1.0)."
    }
    $cargoToml = Join-Path $RepoRoot 'Cargo.toml'
    $match = Select-String -Path $cargoToml -Pattern '^\s*version\s*=\s*"([^"]+)"' |
        Select-Object -First 1
    if (-not $match) {
        throw "Could not find workspace version in $cargoToml."
    }
    $workspaceVersion = $match.Matches[0].Groups[1].Value
    if ($workspaceVersion -ne $Version) {
        throw "Version mismatch: -Version $Version but Cargo.toml workspace version is $workspaceVersion. Bump one deliberately; never ship a mistyped tag."
    }
}

function Get-Sha256 {
    param([Parameter(Mandatory)][string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-Sha256 {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Expected,
        [Parameter(Mandatory)][string]$Label
    )
    $actual = Get-Sha256 -Path $Path
    if ($actual -ne $Expected.ToLowerInvariant()) {
        throw "$Label SHA-256 mismatch for $Path`n  expected: $Expected`n  actual:   $actual`nRefusing to continue. Do not 'fix' the expected hash without re-verifying provenance (docs/PACKAGING.md section 5)."
    }
    Write-Step "$Label SHA-256 verified: $actual"
}

# Dotted-path lookup into a ConvertFrom-Json provenance record.
# Returns $null when any segment is missing/null, so completeness
# gates fail closed instead of throwing under Set-StrictMode.
function Get-ProvenanceField {
    param(
        [Parameter(Mandatory)]$Record,
        [Parameter(Mandatory)][string]$Path
    )
    $current = $Record
    foreach ($segment in ($Path -split '\.')) {
        if ($null -eq $current) { return $null }
        $prop = $current.PSObject.Properties[$segment]
        if ($null -eq $prop) { return $null }
        $current = $prop.Value
    }
    return $current
}

# Provenance fields, split by what they gate (docs/PACKAGING.md
# sections 0 and 5):
#   * Identity fields (asset, URL, archive + DLL SHA-256, size,
#     acquisition) prove the DLL is the pinned official build.
#     They are required in EVERY mode, personal use included -
#     a missing/mismatched DLL hash always fails closed.
#   * Distribution fields (per-component licence audit,
#     corresponding-source bundle) are duties owed when the DLL
#     is given to someone else. They block any distribution and
#     fail closed by default; only an explicit
#     -PersonalUseUnsigned build (the developer's own PC, never handed
#     out) may proceed while they are still null, and its
#     BUILD_INFO.txt is stamped so no later step can mistake it
#     for a releasable payload.
function Get-RequiredProvenanceFields {
    param([switch]$PersonalUseUnsigned)
    $fields = @(
        'asset_name',
        'download_url',
        'archive_sha256',
        'dll_sha256',
        'dll_size_bytes',
        'acquired_by',
        'acquired_on'
    )
    if (-not $PersonalUseUnsigned) {
        $fields += @(
            'licence_evidence.gpl_components_inside_dll',
            'licence_evidence.static_component_inventory',
            'corresponding_source.bundle_url_same_host_as_binary'
        )
    }
    return $fields
}

# True when a staged payload was built -PersonalUseUnsigned.
# Package/verify steps require the flag and the stamp to agree,
# so a personal payload cannot be packaged or verified as a
# release (or vice versa) by forgetting a switch.
function Test-PersonalUseStage {
    param([Parameter(Mandatory)][string]$StageDir)
    $buildInfo = Join-Path $StageDir 'LICENSES\BUILD_INFO.txt'
    return ((Test-Path -LiteralPath $buildInfo) -and
        [bool](Select-String -LiteralPath $buildInfo `
            -Pattern '^distribution:\s*personal-use-unsigned' -Quiet))
}

function Get-Sha1 {
    param([Parameter(Mandatory)][string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA1).Hash.ToLowerInvariant()
}

# Pinned Velopack CLI (docs/PACKAGING.md section 2.1). The Rust
# `velopack` crate, when it lands, must be pinned to the same version:
# crate and vpk are lockstep-versioned and the feed format is theirs.
$script:PinnedVpkVersion = '1.2.161'
function Get-PinnedVpkVersion { return $script:PinnedVpkVersion }

# Pinned libmpv DLL hash (official mpv v0.42.0 LGPLv3 x86_64).
# Single source for scripts that must prove the DLL was not modified
# (stripped/re-signed) by any packaging step. Bump only together with
# Get-Libmpv.ps1 + libmpv-provenance.json after re-verification.
$script:PinnedLibmpvDllSha256 = '94fb87247732c59915cd59808bc582e843a71c22214b7b6c1e5563aa8149cef4'
function Get-PinnedLibmpvDllSha256 { return $script:PinnedLibmpvDllSha256 }

# signtool parameters must carry a SHA-256 file digest AND an RFC 3161
# timestamp, or signatures die with the certificate (460-day cap).
# Fail closed here so a hand-typed -SignParams cannot silently omit
# either. Absolute paths: vpk does not guarantee signtool's cwd.
function Assert-SignParams {
    param([Parameter(Mandatory)][string]$SignParams)
    if ($SignParams -notmatch '(?i)/fd\s+sha256') {
        throw 'SignParams must contain "/fd sha256" (SHA-256 file digest). Refusing to sign with a weaker/default digest.'
    }
    if ($SignParams -notmatch '(?i)/tr\s+\S+') {
        throw 'SignParams must contain "/tr <timestamp-url>" (RFC 3161 timestamp) so signatures outlive certificate expiry.'
    }
    if ($SignParams -notmatch '(?i)/td\s+sha256') {
        throw 'SignParams must contain "/td sha256" (SHA-256 timestamp digest).'
    }
    if ($SignParams -match '(?i)/f\s+\S*\.pfx') {
        Write-Warning 'SignParams references a .pfx file. Since June 2023 publicly-trusted code-signing keys must live on an HSM/token/cloud HSM; a .pfx route is dev/self-signed only and must never hold a release key in CI.'
    }
}

# Azure Artifact Signing metadata.json: exactly the three required
# fields, no embedded access token (a token in a file on disk is a
# leaked credential waiting to happen; authenticate via az login /
# OIDC / DefaultAzureCredential instead).
function Assert-AzureTrustedSignFile {
    param([Parameter(Mandatory)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) {
        throw "Azure signing metadata file not found: $Path"
    }
    $meta = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json
    foreach ($field in @('Endpoint', 'CodeSigningAccountName', 'CertificateProfileName')) {
        $prop = $meta.PSObject.Properties[$field]
        if (($null -eq $prop) -or (-not $prop.Value)) {
            throw "Azure signing metadata $Path is missing required field '$field' (docs/PACKAGING.md section 9)."
        }
    }
    if ($meta.PSObject.Properties['AccessToken']) {
        throw "Azure signing metadata $Path contains an AccessToken. Remove it; authenticate via az login / OIDC, never a token stored in a file."
    }
}

function Assert-CommandAvailable {
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$Hint
    )
    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        throw "Required command '$Name' not found on PATH. $Hint"
    }
}
