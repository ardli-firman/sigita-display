param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [Parameter(Mandatory = $true)]
    [string]$Repo,
    [string]$Sha256 = "",
    [long]$SizeBytes = 0,
    [string]$OutputPath = "dist/release-notes.md"
)

$ErrorActionPreference = "Stop"
try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
} catch {
    # Abaikan bila host tidak memiliki console handle
}

function Parse-SemVer([string]$TagName) {
    if ($TagName -match '^v(\d+)\.(\d+)\.(\d+)$') {
        return [version]::new([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])
    }
    return $null
}

$targetVer = Parse-SemVer $Tag
if (-not $targetVer) {
    throw "Tag harus berformat vMAJOR.MINOR.PATCH (contoh: v0.0.4). Diterima: $Tag"
}

# Tentukan ref target (tag jika sudah ada, atau HEAD jika dijalankan sebelum tag dibuat)
$existingTag = & git tag --list $Tag
if ($LASTEXITCODE -ne 0) {
    throw "Gagal mengecek tag git untuk $Tag."
}
$targetRef = if (($existingTag | Where-Object { "$($_)".Trim() -eq $Tag })) { $Tag } else { "HEAD" }

# Cari tag semver sebelumnya yang secara historis berada sebelum target
$allTags = & git tag --merged $targetRef --list "v*.*.*"
if ($LASTEXITCODE -ne 0) {
    throw "Gagal membaca daftar tag git."
}

$prevTag = $null
$prevVer = $null
foreach ($t in $allTags) {
    $tTrim = "$t".Trim()
    if (-not $tTrim -or $tTrim -eq $Tag) { continue }
    $v = Parse-SemVer $tTrim
    if ($v -and $v -lt $targetVer) {
        if (-not $prevVer -or $v -gt $prevVer) {
            $prevVer = $v
            $prevTag = $tTrim
        }
    }
}

$range = if ($prevTag) { "$prevTag..$targetRef" } else { "$targetRef" }

# Ambil commit non-merge + deteksi PR merge commit secara terpisah agar PR title maupun commit message langsung terbaca
$rawCommits = & git log $range --no-merges --pretty=format:"%H`t%h`t%s"
if ($LASTEXITCODE -ne 0) {
    throw "Gagal menjalankan git log (--no-merges) untuk range $range."
}

$rawPrMerges = & git log $range --merges --pretty=format:"%H`t%h`t%s`t%b%x1e"
if ($LASTEXITCODE -ne 0) {
    throw "Gagal menjalankan git log (--merges) untuk range $range."
}

$prItems = New-Object System.Collections.Generic.List[string]
$seenPrNums = New-Object System.Collections.Generic.HashSet[string]

$recSep = [string][char]0x1e
$mergeJoined = ($rawPrMerges -join "`n")
if ($mergeJoined) {
    foreach ($rec in ($mergeJoined -split [regex]::Escape($recSep))) {
        $trimmed = $rec.Trim()
        if (-not $trimmed) { continue }
        $parts = $trimmed -split "`t", 4
        if ($parts.Count -lt 3) { continue }
        $fullHash = $parts[0]
        $shortHash = $parts[1]
        $subject = $parts[2].Trim()
        $body = if ($parts.Count -ge 4) { $parts[3].Trim() } else { "" }

        if ($subject -match '^Merge pull request #(\d+)\s+from\s+(.+)$') {
            $prNum = $Matches[1]
            if ($seenPrNums.Add($prNum)) {
                $prTitle = ($body -split "`r?`n" | Where-Object { $_.Trim() -ne "" } | Select-Object -First 1)
                if (-not $prTitle) { $prTitle = $subject }
                $prTitle = $prTitle.Trim()
                $prItems.Add("- $prTitle ([#$prNum](https://github.com/$Repo/pull/$prNum), [``$shortHash``](https://github.com/$Repo/commit/$fullHash))")
            }
        }
    }
}

$featList = New-Object System.Collections.Generic.List[string]
$fixList = New-Object System.Collections.Generic.List[string]
$refactorList = New-Object System.Collections.Generic.List[string]
$otherList = New-Object System.Collections.Generic.List[string]

function Format-PrLinks([string]$Text, [string]$RepoName) {
    return [regex]::Replace($Text, '\(#(\d+)\)', {
        param($m)
        $n = $m.Groups[1].Value
        "([#$n](https://github.com/$RepoName/pull/$n))"
    })
}

foreach ($line in $rawCommits) {
    $l = "$line".Trim()
    if (-not $l) { continue }
    $parts = $l -split "`t", 3
    if ($parts.Count -lt 3) { continue }
    $fullHash = $parts[0]
    $shortHash = $parts[1]
    $subject = $parts[2].Trim()

    # Abaikan commit bump versi rilis agar changelog fokus ke perubahan nyata
    if ($subject -match '^chore\(release\):') { continue }

    $commitLink = "[``$shortHash``](https://github.com/$Repo/commit/$fullHash)"
    if ($subject -match '^(?<type>[a-zA-Z]+)(?:\((?<scope>[^)]+)\))?(?<breaking>!)?:\s*(?<desc>.+)$') {
        $type = $Matches['type'].ToLowerInvariant()
        $scope = $Matches['scope']
        $desc = Format-PrLinks $Matches['desc'].Trim() $Repo
        $prefix = if ($scope) { "**$scope**: " } else { "" }
        $bullet = "- $prefix$desc ($commitLink)"

        switch ($type) {
            "feat"     { $featList.Add($bullet) }
            "fix"      { $fixList.Add($bullet) }
            "refactor" { $refactorList.Add($bullet) }
            "perf"     { $refactorList.Add($bullet) }
            default    { $otherList.Add($bullet) }
        }
    } else {
        $desc = Format-PrLinks $subject $Repo
        $otherList.Add("- $desc ($commitLink)")
    }
}

$md = New-Object System.Collections.Generic.List[string]
$md.Add("## Perubahan pada $Tag")
$md.Add("")

if ($prItems.Count -gt 0) {
    $md.Add("### :twisted_rightwards_arrows: Pull Request Digabungkan")
    foreach ($item in $prItems) { $md.Add($item) }
    $md.Add("")
}

if ($featList.Count -gt 0) {
    $md.Add("### :sparkles: Fitur Baru")
    foreach ($item in $featList) { $md.Add($item) }
    $md.Add("")
}

if ($fixList.Count -gt 0) {
    $md.Add("### :bug: Perbaikan Bug")
    foreach ($item in $fixList) { $md.Add($item) }
    $md.Add("")
}

if ($refactorList.Count -gt 0) {
    $md.Add("### :recycle: Penyempurnaan & Refactor")
    foreach ($item in $refactorList) { $md.Add($item) }
    $md.Add("")
}

if ($otherList.Count -gt 0) {
    $md.Add("### :wrench: Lainnya")
    foreach ($item in $otherList) { $md.Add($item) }
    $md.Add("")
}

if ($prItems.Count -eq 0 -and $featList.Count -eq 0 -and $fixList.Count -eq 0 -and $refactorList.Count -eq 0 -and $otherList.Count -eq 0) {
    $md.Add("- Pembaruan pemeliharaan & stabilitas rilis $Tag.")
    $md.Add("")
}

if ($Sha256) {
    $md.Add("### :package: Verifikasi File")
    $sizeText = if ($SizeBytes -gt 0) { " ($([Math]::Round($SizeBytes / 1MB, 2)) MB)" } else { "" }
    $md.Add("- **File:** ``sigita-display.exe``$sizeText - Universal Single-EXE (Windows 7 SP1 / 10 / 11, Zero-UAC)")
    $md.Add("- **SHA-256:** ``$($Sha256.ToLowerInvariant())``")
    $md.Add("")
}

if ($prevTag) {
    $md.Add("**Full Changelog**: https://github.com/$Repo/compare/$prevTag...$Tag")
} else {
    $md.Add("**Full Changelog**: https://github.com/$Repo/commits/$Tag")
}

$resolvedOut = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputPath)
$parentDir = Split-Path -Parent $resolvedOut
if ($parentDir -and -not (Test-Path $parentDir)) {
    New-Item -ItemType Directory -Force -Path $parentDir | Out-Null
}
$content = ($md -join "`n") + "`n"
[System.IO.File]::WriteAllText($resolvedOut, $content, [System.Text.UTF8Encoding]::new($false))
Write-Host "Release notes berhasil dibuat di: $resolvedOut (range: $range)"
