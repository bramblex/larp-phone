param(
    [string]$LarpDir = "",
    [string]$BaseRef = "HEAD"
)

$ErrorActionPreference = "Stop"
$PatchDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$HubRepoDir = Split-Path -Parent $PatchDir
$SrcParentDir = Split-Path -Parent $HubRepoDir

if (-not $LarpDir) {
    $siblingLarp = Join-Path $SrcParentDir "larp"
    if (Test-Path (Join-Path $siblingLarp ".git")) {
        $LarpDir = $siblingLarp
    } else {
        $LarpDir = Join-Path $HubRepoDir ".cache\larp"
    }
}
if (-not (Test-Path (Join-Path $LarpDir ".git"))) {
    throw "larp git repo not found at $LarpDir"
}

$MetaPath = Join-Path $PatchDir "upstream.json"
$meta = Get-Content -LiteralPath $MetaPath -Raw -Encoding UTF8 | ConvertFrom-Json
$hookFiles = @($meta.hook_files)
$addedFiles = @($meta.added_files)

Push-Location $LarpDir
try {
    $baseFull = (git rev-parse $BaseRef).Trim()
    if (-not $baseFull) { throw "Cannot resolve BaseRef '$BaseRef'" }
    $baseShort = $baseFull.Substring(0, 8)
    $originUrl = (git remote get-url origin).Trim()
    $baseDate = (git show -s --format='%ci' $baseFull).Trim()
    $describe = (git describe --tags --abbrev=8 $baseFull 2>$null)
    if ($describe) { $describe = $describe.Trim() } else { $describe = $baseShort }
    $exactTag = (git tag --points-at $baseFull --list 'v[0-9]*' 2>$null | Select-Object -First 1)
    $refVal = if ($exactTag) { $exactTag.Trim() } else { $baseFull }

    foreach ($added in $addedFiles) {
        $srcFile = Join-Path $LarpDir ($added.dst -replace '/', '\')
        $dstFile = Join-Path $PatchDir $added.src
        if (-not (Test-Path -LiteralPath $srcFile -PathType Leaf)) {
            throw "Missing added file in larp working tree: $srcFile"
        }
        Copy-Item -LiteralPath $srcFile -Destination $dstFile -Force
    }

    # Export working-tree (or committed) diff relative to BaseRef for hook files only (raw UTF-8 bytes, no PS pipe recoding).
    $hooksOut = Join-Path $PatchDir "hooks.patch"
    $diffArgs = @("diff", "--no-color", "--binary", "--output=$hooksOut", $baseFull, "--") + $hookFiles
    git @diffArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $rawBytes = [System.IO.File]::ReadAllBytes($hooksOut)
    $lfText = [System.Text.Encoding]::UTF8.GetString($rawBytes).Replace("`r`n", "`n")
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($hooksOut, $lfText, $utf8NoBom)

    $newMeta = [ordered]@{
        repo_url     = $originUrl
        ref          = $refVal
        commit       = $baseFull
        commit_short = $baseShort
        commit_date  = $baseDate
        describe     = $describe
        hook_files   = $hookFiles
        added_files  = $addedFiles
    } | ConvertTo-Json -Depth 5
    [System.IO.File]::WriteAllText($MetaPath, "$newMeta`n", $utf8NoBom)

    Write-Host "Exported larp-patch for upstream $refVal ($baseShort, $describe)."
} finally {
    Pop-Location
}
