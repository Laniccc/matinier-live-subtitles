$ErrorActionPreference = 'Stop'

$desktop = $PSScriptRoot
$project = (Resolve-Path -LiteralPath (Join-Path $desktop '..')).Path
$runtime = Join-Path $desktop 'runtime'
$target = Join-Path $desktop 'src-tauri/target'
$dist = Join-Path $desktop 'dist'
$source = Join-Path $desktop 'installer/Setup.cs'
$icon = Join-Path $desktop 'src-tauri/icons/icon.ico'
$csc = Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'
$config = Get-Content -LiteralPath (Join-Path $desktop 'src-tauri/tauri.conf.json') -Raw | ConvertFrom-Json
$version = $config.version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected a three-part application version.' }
foreach ($required in $csc, (Join-Path $runtime 'sidecar/python.exe'), (Join-Path $runtime 'sidecar/site-packages/httpx/__init__.py')) {
    if (!(Test-Path -LiteralPath $required -PathType Leaf)) { throw "Missing build input: $required" }
}

New-Item -ItemType Directory -Path $target, $dist -Force | Out-Null
$work = Join-Path $target ('setup-build-' + [Guid]::NewGuid().ToString('N'))
$payload = Join-Path $work 'payload'
$zip = Join-Path $work 'runtime.zip'
$exe = Join-Path $work 'Setup.exe'
$versionSource = Join-Path $work 'Version.cs'
$installer = Join-Path $dist "Matinier-$version-x64-Setup.exe"
$guard = [IO.File]::Open((Join-Path $target 'desktop-update.lock'), 'OpenOrCreate', 'Write', 'None')
try {
    New-Item -ItemType Directory -Path $payload -Force | Out-Null
    & node (Join-Path $desktop 'ui/build.mjs') --distribution
    if ($LASTEXITCODE -ne 0) { throw 'Distribution UI build failed.' }
    & cargo build --offline --locked --manifest-path (Join-Path $desktop 'src-tauri/Cargo.toml') `
        --target-dir $target --release --features desktop-shell,windows-runtime --bin matinier-desktop
    if ($LASTEXITCODE -ne 0) { throw 'Distribution program build failed.' }
    Copy-Item -LiteralPath (Join-Path $target 'release/matinier-desktop.exe') -Destination $payload

    $sidecar = Join-Path $runtime 'sidecar'
    $packageSidecar = Join-Path $payload 'sidecar'
    New-Item -ItemType Directory -Path $packageSidecar -Force | Out-Null
    Get-ChildItem -LiteralPath $sidecar -Recurse -File | Where-Object {
        $_.FullName -notmatch '[\\/](__pycache__|app)([\\/]|$)' -and
        $_.Name -notlike '.env*' -and
        ($_.Extension -notin '.pyc', '.pyo', '.sqlite3', '.db', '.key', '.pem', '.p12', '.pfx' -or
         $_.FullName -eq (Join-Path $sidecar 'site-packages/certifi/cacert.pem'))
    } | ForEach-Object {
        $relative = [IO.Path]::GetRelativePath($sidecar, $_.FullName)
        $destination = Join-Path $packageSidecar $relative
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath $_.FullName -Destination $destination
    }
    $appSource = Join-Path $project 'backend/app'
    $desktopModules = Get-ChildItem -LiteralPath (Join-Path $appSource 'desktop') -File -Filter '*.py' |
        ForEach-Object { "desktop/$($_.Name)" }
    $modules = @('__init__.py','audio_memory.py','errors.py','languages.py','provider_events.py',
        'captions/__init__.py','captions/events.py','captions/models.py','captions/publisher.py',
        'captions/recent.py','captions/reconciler.py','sessions/__init__.py','sessions/state.py',
        'transcription/__init__.py','transcription/bailian.py','transcription/chunker.py',
        'transcription/errors.py','transcription/models.py','transcription/provider.py','transcription/session.py',
        'translation/__init__.py','translation/errors.py','translation/models.py',
        'translation/provider.py','translation/reconciler.py') + @($desktopModules)
    foreach ($relative in $modules) {
        $destination = Join-Path $packageSidecar "app/$relative"
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath (Join-Path $appSource $relative) -Destination $destination
    }
    $schema = Join-Path $payload 'desktop/sidecar'
    New-Item -ItemType Directory -Path $schema -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $desktop 'sidecar/schema-v1.sql') -Destination $schema

    Set-Content -LiteralPath $versionSource -Encoding ascii -Value "[assembly: System.Reflection.AssemblyVersion(`"$version.0`")]"
    $common = @('/nologo', '/target:winexe', '/platform:x64', '/optimize+', '/codepage:65001', "/win32icon:$icon",
        '/reference:System.Windows.Forms.dll', '/reference:System.IO.Compression.dll',
        '/reference:System.IO.Compression.FileSystem.dll', '/reference:Microsoft.CSharp.dll')
    & $csc @common '/define:UNINSTALL' "/out:$(Join-Path $payload 'Uninstall.exe')" $source $versionSource
    if ($LASTEXITCODE -ne 0) { throw 'Uninstaller build failed.' }
    [IO.Compression.ZipFile]::CreateFromDirectory($payload, $zip, [IO.Compression.CompressionLevel]::Optimal, $false)
    & $csc @common "/resource:$zip,Matinier.Runtime" "/out:$exe" $source $versionSource
    if ($LASTEXITCODE -ne 0) { throw 'Installer build failed.' }
    $verification = Start-Process -FilePath $exe -ArgumentList '--verify' -WindowStyle Hidden -Wait -PassThru
    if ($verification.ExitCode -ne 0) { throw "Packaged runtime verification failed ($($verification.ExitCode))." }
    Copy-Item -LiteralPath $exe -Destination $installer -Force
    Get-FileHash -LiteralPath $installer
} finally {
    try {
        if (Test-Path -LiteralPath $work) {
            $resolved = (Resolve-Path -LiteralPath $work).Path
            if ((Split-Path -Parent $resolved) -ne (Resolve-Path -LiteralPath $target).Path) {
                throw 'Unexpected setup staging path.'
            }
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    } finally { $guard.Dispose() }
}
