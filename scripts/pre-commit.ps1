# The checks a commit has to pass: the quality script (formatting, SQL metadata, clippy and the
# structural checks) and the default tests. It sets up the ARM64 Visual Studio Developer
# environment the build needs when the shell does not have it, so it runs from any shell.
# See README.md, "Quality checks".
Set-Location (git rev-parse --show-toplevel)
$root = (Get-Location).Path
# The checks look at code, so a commit of documents alone needs none of them.
$staged = git diff --cached --name-only
if ($staged -and -not ($staged | Where-Object { $_ -notmatch '\.md$' })) {
    Write-Host "Only documents are staged: the checks are skipped."
    exit 0
}
if (-not $env:VSCMD_VER) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $install = & $vswhere -latest -property installationPath
    & "$install\Common7\Tools\Launch-VsDevShell.ps1" -Arch arm64 -HostArch arm64 | Out-Null
    Set-Location $root
}
$env:CUDAFORGE_HOME = "$env:USERPROFILE\.cudaforge" # PowerShell has no HOME; reuses the CUTLASS cache
$env:HF_HOME = "$root/models/huggingface"
bash scripts/check-quality.sh
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test
exit $LASTEXITCODE
