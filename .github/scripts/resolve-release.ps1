param(
    [Parameter(Mandatory)][string]$Tag,
    [switch]$Manual,
    [switch]$AllowMissing,
    [string]$VerifyCommit
)

$ErrorActionPreference = 'Stop'
$Tag = $Tag.Trim()
if ($Tag -cnotmatch '^v([0-9]+\.[0-9]+\.[0-9]+)$') {
    throw 'Tag harus berformat vMAJOR.MINOR.PATCH.'
}
$version = $Matches[1]
$ref = "refs/tags/$Tag"
$head = git rev-parse --verify 'HEAD^{commit}'
if ($LASTEXITCODE -ne 0) { throw 'Gagal membaca HEAD.' }

if ($VerifyCommit) {
    if ($head -cne $VerifyCommit) { throw 'HEAD berubah selama build.' }
    # Annotated tags advertise both the tag object and its peeled commit.
    $remote = git ls-remote --tags origin $ref "$ref^{}"
    if ($LASTEXITCODE -ne 0) { throw "Gagal memverifikasi $Tag di origin." }
    $refs = @{}
    foreach ($line in $remote) {
        $sha, $name = $line -split "`t", 2
        if ($name) { $refs[$name] = $sha }
    }
    $commit = if ($refs["$ref^{}"]) { $refs["$ref^{}"] } else { $refs[$ref] }
    if ($commit -and $commit -cne $head) { throw "$Tag di origin berbeda dari hasil build." }
    if (-not $commit -and -not $AllowMissing) { throw "$Tag sudah tidak ada di origin." }
    return
}

$existing = git tag --list $Tag
if ($LASTEXITCODE -ne 0) { throw 'Gagal membaca tag lokal.' }
if ($existing) {
    $target = git rev-parse --verify "$ref^{commit}"
    if ($LASTEXITCODE -ne 0) { throw "Tag $Tag tidak merujuk ke commit." }
    if ($target -cne $head) {
        if (-not $Manual) { throw "HEAD tidak sesuai dengan $Tag." }
        git checkout --detach -q $target | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "Checkout $Tag gagal." }
        $head = git rev-parse --verify HEAD
        if ($LASTEXITCODE -ne 0 -or $head -cne $target) { throw "Checkout $Tag tidak sesuai." }
    }
} elseif (-not $Manual) {
    throw "Tag push $Tag tidak ditemukan."
}

[pscustomobject]@{ Tag = $Tag; Version = $version; Commit = $head; NewTag = (-not $existing) }
