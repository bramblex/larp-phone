param(
    [string]$VodkaDir = "",
    [string]$Ref = "",
    [switch]$Fetch,
    [switch]$ApplyOnly,
    [switch]$Test,
    [string]$DxcPath = "",
    [string]$SyncToRuntimeDir = ""
)

$ErrorActionPreference = "Stop"
$PatchDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$HubRepoDir = Split-Path -Parent $PatchDir
$SrcParentDir = Split-Path -Parent $HubRepoDir

$MetaPath = Join-Path $PatchDir "upstream.json"
$HooksPatchPath = Join-Path $PatchDir "hooks.patch"
if (-not (Test-Path -LiteralPath $MetaPath -PathType Leaf)) { throw "Missing $MetaPath" }
if (-not (Test-Path -LiteralPath $HooksPatchPath -PathType Leaf)) { throw "Missing $HooksPatchPath" }

$meta = Get-Content -LiteralPath $MetaPath -Raw -Encoding UTF8 | ConvertFrom-Json
$targetRef = if ($Ref) { $Ref } elseif ($meta.ref) { $meta.ref } else { $meta.commit }

if (-not $VodkaDir) {
    $siblingVodka = Join-Path $SrcParentDir "vodka"
    if (Test-Path (Join-Path $siblingVodka ".git")) {
        $VodkaDir = $siblingVodka
    } else {
        $VodkaDir = Join-Path $HubRepoDir ".cache\vodka"
    }
}

$env:GIT_TERMINAL_PROMPT = "0"

if (-not (Test-Path (Join-Path $VodkaDir ".git"))) {
    Write-Host "[1/4] Cloning upstream VODKA ($($meta.repo_url)) -> $VodkaDir ..."
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $VodkaDir) | Out-Null
    git clone $meta.repo_url $VodkaDir
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} elseif ($Fetch) {
    Write-Host "[1/4] Fetching upstream VODKA refs and tags..."
    git -C $VodkaDir fetch origin --tags
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "[2/4] Checking out clean VODKA baseline ($targetRef) and applying Vice Phone patches..."
Push-Location $VodkaDir
try {
    git reset --hard
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    foreach ($added in @($meta.added_files)) {
        $dstRel = $added.dst -replace '/', '\'
        $dstFull = Join-Path $VodkaDir $dstRel
        if (Test-Path -LiteralPath $dstFull) { Remove-Item -Force -LiteralPath $dstFull }
    }
    git checkout --detach $targetRef
    if ($LASTEXITCODE -ne 0) {
        if (-not $Fetch) {
            Write-Host "Ref '$targetRef' not found locally; fetching from origin..."
            git fetch origin --tags
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            git checkout --detach $targetRef
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        } else {
            exit $LASTEXITCODE
        }
    }

    $resolvedBase = (git rev-parse HEAD).Trim()
    $resolvedShort = $resolvedBase.Substring(0, 8)
    Write-Host "VODKA upstream base resolved: $resolvedShort ($targetRef)"

    foreach ($added in @($meta.added_files)) {
        $srcFile = [System.IO.Path]::GetFullPath((Join-Path $PatchDir ($added.src -replace '/', '\')))
        if (-not (Test-Path -LiteralPath $srcFile -PathType Leaf)) {
            throw "Missing added file source: $srcFile"
        }
        $dstFile = Join-Path $VodkaDir ($added.dst -replace '/', '\')
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dstFile) | Out-Null
        Copy-Item -LiteralPath $srcFile -Destination $dstFile -Force
    }

    git apply --3way --whitespace=nowarn $HooksPatchPath
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to apply vodka-patch/hooks.patch onto $targetRef ($resolvedShort). Resolve conflicts in $VodkaDir and re-run vodka-patch/export-patch.ps1."
    }
    Write-Host "Applied Vice Phone patches cleanly onto VODKA $resolvedShort."

    if ($ApplyOnly) {
        return
    }

    # Resolve modern DXC compiler
    if ($DxcPath) {
        $env:DXC = $DxcPath
    } elseif (-not $env:DXC -or -not (Test-Path -LiteralPath $env:DXC)) {
        $workspaceRoot = Split-Path -Parent $SrcParentDir
        $localDxc = Join-Path $workspaceRoot "tools\dxc\bin\x64\dxc.exe"
        if (Test-Path -LiteralPath $localDxc -PathType Leaf) {
            $env:DXC = $localDxc
        }
    }
    if ($env:DXC -and (Test-Path -LiteralPath $env:DXC)) {
        $dxcDir = Split-Path -Parent $env:DXC
        $env:PATH = "$dxcDir;$env:PATH"
    }

    if ($Test) {
        Write-Host "[3/4] Running Vice Phone unit tests inside VODKA larp-gpu & larp-hle..."
        cargo test --offline -p larp-gpu --lib -- phone_stream phone_hud
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        cargo test --offline -p larp-hle --lib -- phone_clock phone_hijack
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    Write-Host "[4/4] Building release vodka.exe..."
    cargo build --offline --release -p larp --bin vodka
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $builtExe = Join-Path $VodkaDir "target\release\vodka.exe"
    Write-Host "Built patched vodka.exe (upstream $resolvedShort): $builtExe"

    if ($SyncToRuntimeDir) {
        if (Get-Process -Name "vodka" -ErrorAction SilentlyContinue) {
            throw "vodka.exe is currently running. Close the game before syncing."
        }
        $runtimeBin = Join-Path $SyncToRuntimeDir "bin"
        New-Item -ItemType Directory -Force -Path $runtimeBin | Out-Null
        $dstExe = Join-Path $runtimeBin "vodka.exe"
        if (Test-Path -LiteralPath $dstExe) {
            Copy-Item -LiteralPath $dstExe -Destination (Join-Path $runtimeBin "vodka.exe.prev.bak") -Force
        }
        Copy-Item -LiteralPath $builtExe -Destination $dstExe -Force

        $builtShaders = Join-Path $VodkaDir "target\shader-replace"
        if (Test-Path -LiteralPath $builtShaders) {
            $runtimeShaders = Join-Path $runtimeBin "shader-replace"
            New-Item -ItemType Directory -Force -Path $runtimeShaders | Out-Null
            Copy-Item -Path (Join-Path $builtShaders "*") -Destination $runtimeShaders -Recurse -Force
        }

        $hash = (Get-FileHash -LiteralPath $dstExe -Algorithm SHA256).Hash
        $commitDate = (git show -s --format='%ci' $resolvedBase).Trim()
        $hubCommit = (git -C $HubRepoDir rev-parse --short=8 HEAD 2>$null).Trim()
        @(
            "VODKA ($resolvedShort) - Windows x64 (Vice Phone patch @ $hubCommit)"
            "UpstreamRef: $targetRef"
            "BaseMain: $resolvedShort"
            "UpstreamCommit: $resolvedBase"
            "CommitDate: $commitDate"
            "vodka.exe SHA-256: $hash"
        ) | Set-Content -Encoding utf8 (Join-Path $SyncToRuntimeDir "BUILD.txt")
        Write-Host "Synced patched vodka.exe + shader-replace -> $runtimeBin"
    }
} finally {
    Pop-Location
}
