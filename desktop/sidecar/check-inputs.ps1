param([Parameter(Mandatory=$true)][string]$PythonBuild,
      [Parameter(Mandatory=$true)][string]$Wheelhouse)
$ErrorActionPreference = 'Stop'
$missing = @()
if (!(Test-Path -LiteralPath (Join-Path $PythonBuild 'python.exe'))) { $missing += 'python.exe' }
if (!(Test-Path -LiteralPath $Wheelhouse -PathType Container)) { $missing += 'wheelhouse' }
$lock = Join-Path $PSScriptRoot 'requirements-windows-x64.txt'
$entries = Get-Content -LiteralPath $lock | Where-Object { $_ -match '^([^=]+)==([^ ]+) --hash=sha256:([0-9a-f]{64})$' }
if ($entries.Count -ne 8) { throw 'Unexpected wheel lock contents.' }
foreach ($entry in $entries) {
    $null = $entry -match '^([^=]+)==([^ ]+) --hash=sha256:([0-9a-f]{64})$'
    $expected = $Matches[3].ToUpperInvariant()
    $found = $false
    if (Test-Path -LiteralPath $Wheelhouse -PathType Container) {
        foreach ($wheel in (Get-ChildItem -LiteralPath $Wheelhouse -Filter '*.whl' -File)) {
            if ((Get-FileHash -LiteralPath $wheel.FullName -Algorithm SHA256).Hash -eq $expected) { $found = $true; break }
        }
    }
    if (!$found) { $missing += ($Matches[1] + '==' + $Matches[2]) }
}
if ($missing.Count) { Write-Output ('Missing or unverified inputs: ' + ($missing -join ', ')); exit 2 }
Write-Output 'All eight locked wheel hashes and Python executable are present. Verify CPython build provenance and version before assembly.'
