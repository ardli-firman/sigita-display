# Use real Git history and a local stand-in for the remote tag listing.
$ErrorActionPreference = 'Stop'
$resolve = Join-Path $PSScriptRoot 'resolve-release.ps1'
$generate = Join-Path $PSScriptRoot 'generate-release-notes.ps1'
$temp = Join-Path ([IO.Path]::GetTempPath()) ("sigita-ci-" + [guid]::NewGuid())
function Invoke-TestGit {
    & git.exe @args
    if ($LASTEXITCODE -ne 0) { throw "git $args failed" }
}
function Assert-Rejected([scriptblock]$Action, [string]$Message) {
    try { & $Action } catch {
        if ($_.Exception.Message -like "*$Message*") { return }
        throw
    }
    throw "Expected rejection containing $Message"
}

New-Item -ItemType Directory -Path $temp | Out-Null
Push-Location -LiteralPath $temp
try {
    Invoke-TestGit init -q -b main
    Invoke-TestGit config user.name 'Release Test'
    Invoke-TestGit config user.email 'ci@example.invalid'
    Invoke-TestGit config commit.gpgSign false
    Invoke-TestGit config tag.gpgSign false
    Invoke-TestGit commit --allow-empty -qm 'feat: outside range'
    Invoke-TestGit tag v1.0.0
    Invoke-TestGit commit --allow-empty -qm 'feat(api)!: remove v1 (#42)'
    Invoke-TestGit commit --allow-empty -qm 'fix: migrate settings' -m "BREAKING CHANGE: reset config`n  before restart"
    Invoke-TestGit commit --allow-empty -qm 'refactor: drop legacy flag' -m 'BREAKING-CHANGE: remove --old-flag'
    Invoke-TestGit commit --allow-empty -qm 'chore(release): update installer packaging'
    Invoke-TestGit branch feature
    Invoke-TestGit commit --allow-empty -qm 'chore(release): bump version to 1.0.1'
    Invoke-TestGit checkout -q feature
    Invoke-TestGit commit --allow-empty -qm 'docs: update guide'
    Invoke-TestGit checkout -q main
    Invoke-TestGit merge --no-ff -q feature -m 'Merge pull request #12 from demo/feature' -m 'feat!: new schema' -m 'BREAKING CHANGE: migrate database'
    Invoke-TestGit tag -a v1.0.1 -m 'annotated'
    $old = Invoke-TestGit rev-parse HEAD
    Invoke-TestGit commit --allow-empty -qm 'feat: later change'
    $new = Invoke-TestGit rev-parse HEAD
    Assert-Rejected { & $resolve -Tag 'v1.0.1-extra' -Manual } 'format'
    Assert-Rejected { & $resolve -Tag v1.0.1 } 'HEAD tidak sesuai'
    Assert-Rejected { & $resolve -Tag v1.0.2 } 'tidak ditemukan'
    $meta = & $resolve -Tag v1.0.2 -Manual
    if (-not $meta.NewTag -or $meta.Commit -ne $new -or $meta.Version -ne '1.0.2') { throw 'New tag mismatch' }
    $meta = & $resolve -Tag v1.0.1 -Manual
    if ($meta.NewTag -or $meta.Commit -ne $old -or (Invoke-TestGit rev-parse HEAD) -ne $old) { throw 'Tag checkout mismatch' }
    $push = & $resolve -Tag v1.0.1
    if ($push.Commit -ne $old) { throw 'Push SHA mismatch' }
    $params = @{ Tag = 'v1.0.1'; Repo = 'test/repo'; OutputPath = 'notes.md' }
    Assert-Rejected { & $generate @params -ExpectedCommit $new } 'berbeda'
    & $generate @params -ExpectedCommit $old
    $notes = Get-Content notes.md -Raw -Encoding UTF8
    foreach ($text in @('Perubahan yang Memerlukan Perhatian','remove v1','pull/42','pull/12','migrate database','migrate settings','reset config before restart','drop legacy flag','remove --old-flag','update installer packaging','v1.0.0...v1.0.1')) {
        if (-not $notes.Contains($text)) { throw "Missing $text" }
    }
    if ($notes -match 'later change|outside range|bump version|Fitur Baru|Perbaikan Bug') { throw "Unexpected section in $notes" }

    & {
        function git {
            if ($args[0] -eq 'ls-remote') {
                $wanted = $args | Select-Object -Skip 3
                $lines = Invoke-TestGit show-ref --tags -d
                foreach ($line in $lines) {
                    $sha, $refName = $line -split ' ', 2
                    if ($wanted -contains $refName) { "$sha`t$refName" }
                }
            } else { Invoke-TestGit @args }
        }
        & $resolve -Tag v1.0.1 -VerifyCommit $old
        & $resolve -Tag v1.0.2 -VerifyCommit $old -AllowMissing
        Assert-Rejected { & $resolve -Tag v1.0.2 -VerifyCommit $old } 'tidak ada'
        Assert-Rejected { & $resolve -Tag v1.0.0 -VerifyCommit $old } 'berbeda'
        Assert-Rejected { & $resolve -Tag v1.0.1 -VerifyCommit $new } 'HEAD berubah'
    }
    Write-Host 'Release regression tests passed.'
} finally {
    Pop-Location
    if ((Split-Path -Leaf $temp) -match '^sigita-ci-[0-9a-f-]{36}$' -and
        [IO.Path]::GetFullPath((Resolve-Path -LiteralPath $temp).Path) -eq [IO.Path]::GetFullPath($temp)) {
        Remove-Item -LiteralPath $temp -Recurse -Force
    }
}
