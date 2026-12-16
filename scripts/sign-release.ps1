param(
    [string]$Path = "target\dist\Perch-Setup-1.3.6-x64.exe",
    [string]$Thumbprint = $env:PERCH_CERT_THUMBPRINT,
    [string]$TimestampUrl = "http://timestamp.digicert.com"
)

$ErrorActionPreference = "Stop"

if (-not $Thumbprint) {
    throw "Set PERCH_CERT_THUMBPRINT to the code-signing certificate SHA1 thumbprint."
}

$signtool = Get-Command signtool.exe -ErrorAction SilentlyContinue
if (-not $signtool) {
    $candidates = @(
        "$env:ProgramFiles(x86)\Windows Kits\10\bin\*\x64\signtool.exe",
        "$env:ProgramFiles\Windows Kits\10\bin\*\x64\signtool.exe"
    )
    $signtool = Get-ChildItem $candidates -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending |
        Select-Object -First 1
}
if (-not $signtool) {
    throw "signtool.exe not found. Install the Windows SDK signing tools."
}

& $signtool sign /sha1 $Thumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $Path
if ($LASTEXITCODE -ne 0) {
    throw "signtool failed with exit code $LASTEXITCODE"
}
Get-AuthenticodeSignature $Path | Format-List
