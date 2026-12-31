<#
.SYNOPSIS
Builds and packages WhaleRein Hub for Windows x64 (NSIS .exe installer) with all
caches and build outputs isolated under a dedicated work root (default D:\whalerein-ota).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$OutputDir,

    [ValidateSet('preview', 'prod')]
    [string]$Channel = 'preview',

    [string]$WorkRoot = 'D:\whalerein-ota',

    [string]$BuildNumber = '',

    [switch]$SkipTests
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$DesktopDir = (Resolve-Path (Join-Path $ScriptDir '..')).Path
$Root = (Resolve-Path (Join-Path $DesktopDir '..\..')).Path

if (-not $BuildNumber) {
    $BuildNumber = (Get-Date).ToUniversalTime().ToString('yyyyMMddHHmm')
}

if ($Channel -eq 'preview') {
    $ProductName = 'WhaleRein Hub Preview'
    $BundleId = 'com.whalerein.hub.preview'
    $ArtifactPrefix = 'WhaleRein-Hub-Preview'
    $DisplayName = 'WhaleRein Hub Preview (Windows)'
    $TauriArgs = @('build', '--bundles', 'nsis', '--features', 'preview', '--config', 'tauri.windows.conf.json', '--config', 'tauri.preview.conf.json')
} else {
    $ProductName = 'WhaleRein Hub'
    $BundleId = 'com.whalerein.hub'
    $ArtifactPrefix = 'WhaleRein-Hub'
    $DisplayName = 'WhaleRein Hub (Windows)'
    $TauriArgs = @('build', '--bundles', 'nsis', '--config', 'tauri.windows.conf.json')
}

# Route all build caches and temp files onto WorkRoot (e.g. D:\whalerein-ota) so C: stays clean.
$CargoTargetDir = Join-Path $WorkRoot 'cargo-target'
$PnpmStoreDir = Join-Path $WorkRoot 'pnpm-store'
$NpmCacheDir = Join-Path $WorkRoot 'npm-cache'
$TmpDir = Join-Path $WorkRoot 'tmp'
$ProtocDir = Join-Path $WorkRoot 'protoc'

foreach ($d in @($OutputDir, $WorkRoot, $CargoTargetDir, $PnpmStoreDir, $NpmCacheDir, $TmpDir, $ProtocDir)) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
}
$OutputDir = (Resolve-Path $OutputDir).Path

$env:CARGO_TARGET_DIR = $CargoTargetDir
$env:PNPM_STORE_DIR = $PnpmStoreDir
$env:npm_config_cache = $NpmCacheDir
$env:TEMP = $TmpDir
$env:TMP = $TmpDir

function Invoke-Checked {
    param([string]$Label, [scriptblock]$Block)
    Write-Host "==> $Label"
    & $Block
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE"
    }
}

# Ensure Node.js >= 22 (required for Vite 8 and ESM JSON import attributes).
$needNode = $true
$curNode = Get-Command node -ErrorAction SilentlyContinue
if ($curNode) {
    $verStr = (& node -v 2>$null)
    if ($verStr -match '^v(\d+)\.' -and [int]$Matches[1] -ge 22) {
        $needNode = $false
    }
}
if ($needNode) {
    $nodeRoot = Join-Path $WorkRoot 'node'
    $portableNode = Get-ChildItem -Path $nodeRoot -Filter 'node.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $portableNode) {
        New-Item -ItemType Directory -Force -Path $nodeRoot | Out-Null
        $nodeVer = 'v22.14.0'
        $nodeZip = Join-Path $TmpDir "node-$nodeVer-win-x64.zip"
        Write-Host "==> Fetching portable Node.js $nodeVer into $nodeRoot"
        Invoke-WebRequest -Uri "https://nodejs.org/dist/$nodeVer/node-$nodeVer-win-x64.zip" -OutFile $nodeZip
        Expand-Archive -Path $nodeZip -DestinationPath $nodeRoot -Force
        Remove-Item -Force $nodeZip -ErrorAction SilentlyContinue
        $portableNode = Get-ChildItem -Path $nodeRoot -Filter 'node.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    }
    if (-not $portableNode) {
        throw "Failed to provision Node.js >= 22 under $nodeRoot"
    }
    $env:PATH = "$($portableNode.DirectoryName);$env:PATH"
    Write-Host "==> Using Node.js $(& node -v) ($($portableNode.FullName))"
}

# Ensure pnpm >= 12 (matching package.json packageManager) under WorkRoot\pnpm-bin.
$needPnpm = $true
$curPnpm = Get-Command pnpm -ErrorAction SilentlyContinue
if ($curPnpm) {
    $pVer = (& pnpm --version 2>$null)
    if ($pVer -match '^(\d+)\.' -and [int]$Matches[1] -ge 12) {
        $needPnpm = $false
    }
}
if ($needPnpm) {
    $pnpmPrefix = Join-Path $WorkRoot 'pnpm-bin'
    $pnpmBinDir = Join-Path $pnpmPrefix 'node_modules\.bin'
    if (-not (Test-Path (Join-Path $pnpmBinDir 'pnpm.cmd'))) {
        New-Item -ItemType Directory -Force -Path $pnpmPrefix | Out-Null
        Invoke-Checked "Installing pnpm@12.21.0 into $pnpmPrefix" {
            & npm install --no-audit --no-fund --prefix $pnpmPrefix pnpm@12.21.0
        }
    }
    $env:PATH = "$pnpmBinDir;$env:PATH"
    Write-Host "==> Using pnpm $(& pnpm --version) ($pnpmBinDir)"
}

# Ensure protoc is available (download cached binary into WorkRoot\protoc via repo helper if missing).
if (-not (Get-Command protoc -ErrorAction SilentlyContinue)) {
    $protocExe = Get-ChildItem -Path $ProtocDir -Filter 'protoc.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $protocExe) {
        Push-Location $Root
        try {
            Invoke-Checked "Fetching protoc into $ProtocDir" {
                uv run --project tools/repo python -m repo.native_ci protoc $ProtocDir
            }
        } finally {
            Pop-Location
        }
        $protocExe = Get-ChildItem -Path $ProtocDir -Filter 'protoc.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    }
    if (-not $protocExe) {
        throw "protoc.exe not found under $ProtocDir"
    }
    $env:PATH = "$($protocExe.DirectoryName);$env:PATH"
}

Push-Location $Root
try {
    if (-not $SkipTests) {
        Invoke-Checked 'Testing dsh-app-server-pipe' {
            cargo test --locked -p dsh-app-server-pipe
        }
    }

    Invoke-Checked 'Building dsh-app-server-pipe.exe (release)' {
        cargo build --locked --release -p dsh-app-server-pipe
    }

    $pipeSrc = Join-Path $CargoTargetDir 'release\dsh-app-server-pipe.exe'
    $pipeDstDir = Join-Path $Root 'host\plugins\dsh-app-server\bin\win32-x64'
    New-Item -ItemType Directory -Force -Path $pipeDstDir | Out-Null
    Copy-Item -Force $pipeSrc (Join-Path $pipeDstDir 'dsh-app-server-pipe.exe')

    if (-not $SkipTests) {
        Invoke-Checked 'Running Windows pipe plugin tests' {
            node --test host/plugins/app-server-kit/test/windows-pipe.test.js
        }
    }

    if (-not (Test-Path (Join-Path $Root 'node_modules\.modules.yaml')) -or -not (Test-Path (Join-Path $Root 'host\plugins\opencode-app-server\node_modules\esbuild'))) {
        Invoke-Checked 'Installing workspace pnpm dependencies' {
            pnpm install --frozen-lockfile
        }
    }

    Invoke-Checked 'Building host/desktop/ui' {
        pnpm --dir host/desktop/ui build
    }
    Invoke-Checked 'Building opencode-app-server plugin' {
        pnpm --filter '@whalerein/opencode-app-server' build
    }
} finally {
    Pop-Location
}

Push-Location $DesktopDir
try {
    Invoke-Checked "Building $ProductName Windows NSIS installer (channel=$Channel)" {
        & pnpm dlx '@tauri-apps/cli@2' @TauriArgs
    }
} finally {
    Pop-Location
}

$nsisDir = Join-Path $CargoTargetDir 'release\bundle\nsis'
$installer = Get-ChildItem -Path $nsisDir -Filter "${ProductName}_*-setup.exe" -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTimeUtc -Descending |
    Select-Object -First 1
if (-not $installer) {
    throw "NSIS installer matching '${ProductName}_*-setup.exe' not found in $nsisDir"
}

$tauriConf = Get-Content (Join-Path $DesktopDir 'tauri.conf.json') -Raw | ConvertFrom-Json
$version = [string]$tauriConf.version
$finalName = "$ArtifactPrefix-$version-$BuildNumber-x64-setup.exe"
$finalExe = Join-Path $OutputDir $finalName
Copy-Item -Force $installer.FullName $finalExe

$sha256 = (Get-FileHash -Path $finalExe -Algorithm SHA256).Hash.ToLowerInvariant()
$sizeBytes = (Get-Item $finalExe).Length
$gitCommit = (git -C $Root rev-parse --short=12 HEAD 2>$null)
if (-not $gitCommit) { $gitCommit = 'unknown' }
$gitBranch = (git -C $Root rev-parse --abbrev-ref HEAD 2>$null)
if (-not $gitBranch) { $gitBranch = 'unknown' }
$builtAtUtc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')

$metadata = [ordered]@{
    target              = 'hub-windows'
    channel             = $Channel
    bundle_id           = $BundleId
    display_name        = $DisplayName
    arch                = 'x64'
    marketing_version   = $version
    build_number        = $BuildNumber
    git_commit          = $gitCommit.Trim()
    git_branch          = $gitBranch.Trim()
    built_at_utc        = $builtAtUtc
    artifact_path       = $finalExe
    artifact_filename   = $finalName
    artifact_size_bytes = $sizeBytes
    artifact_sha256     = $sha256
    signed              = $false
    notarized           = $false
    icon_path           = $null
}

$metaPath = Join-Path $OutputDir 'metadata.json'
$metaJson = $metadata | ConvertTo-Json -Depth 4
[System.IO.File]::WriteAllText($metaPath, "$metaJson`n", [System.Text.UTF8Encoding]::new($false))
Write-Output $metaJson
Write-Host "==> Exported $finalExe"
