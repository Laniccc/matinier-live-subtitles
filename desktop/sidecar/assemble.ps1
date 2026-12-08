param(
    [Parameter(Mandatory=$true)][string]$PythonBuild,
    [Parameter(Mandatory=$true)][string]$Wheelhouse,
    [Parameter(Mandatory=$true)][string]$OutputRoot
)
$ErrorActionPreference = 'Stop'
$project = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$runtime = (Resolve-Path -LiteralPath $PythonBuild).Path
$wheels = (Resolve-Path -LiteralPath $Wheelhouse).Path
if (Test-Path -LiteralPath $OutputRoot) { throw 'Output must be a new directory.' }
if (!(Test-Path -LiteralPath (Join-Path $runtime 'python.exe'))) { throw 'CPython build missing.' }
$python = Join-Path $runtime 'python.exe'
$version = & $python -I -B -c 'import sys,struct; print("%d.%d.%d-%d" % (*sys.version_info[:3],struct.calcsize("P")*8))'
if ($LASTEXITCODE -ne 0 -or $version -ne '3.12.16-64') { throw 'CPython version mismatch.' }
New-Item -ItemType Directory -Path $OutputRoot | Out-Null
$output = (Resolve-Path -LiteralPath $OutputRoot).Path
$target = Join-Path $output 'sidecar'
Copy-Item -LiteralPath $runtime -Destination $target -Recurse
$python = Join-Path $target 'python.exe'
& $python -I -B -m ensurepip --default-pip
if ($LASTEXITCODE -ne 0) { throw 'The bundled offline ensurepip wheels are missing.' }
$packages = Join-Path $target 'site-packages'
& $python -I -B -m pip install --no-index --find-links $wheels --only-binary=:all: --require-hashes --no-compile --target $packages -r (Join-Path $PSScriptRoot 'requirements-windows-x64.txt')
if ($LASTEXITCODE -ne 0) { throw 'Offline wheel installation failed.' }
$source = Join-Path $project 'backend/app'
Get-ChildItem -LiteralPath $source -Filter '*.py' -File -Recurse | Where-Object { $_.FullName -notmatch '[\\/]__pycache__[\\/]' } | ForEach-Object {
    $relative = $_.FullName.Substring($source.Length).TrimStart([char[]]'\/')
    $destination = Join-Path (Join-Path $target 'app') $relative
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
    Copy-Item -LiteralPath $_.FullName -Destination $destination
}
$schemaTarget = Join-Path $output 'desktop/sidecar'
New-Item -ItemType Directory -Force -Path $schemaTarget | Out-Null
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'schema-v1.sql') -Destination $schemaTarget
@('.', 'python312.zip', 'Lib', 'DLLs', 'site-packages') | Set-Content -LiteralPath (Join-Path $target 'python312._pth') -Encoding ascii
Write-Output 'Offline sidecar layout assembled. Verify import graph and package contents before release.'
