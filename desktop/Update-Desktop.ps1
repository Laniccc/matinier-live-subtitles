$ErrorActionPreference = 'Stop'

$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$runtime = Join-Path $PSScriptRoot 'runtime'
$sidecar = Join-Path $runtime 'sidecar'
$manifest = Join-Path $PSScriptRoot 'src-tauri/Cargo.toml'
$target = Join-Path $PSScriptRoot 'src-tauri/target'
$developmentGuard = Join-Path $target 'desktop-update.lock'

function Assert-DesktopStopped {
    if (Get-Process -Name 'matinier-desktop' -ErrorAction SilentlyContinue) {
        throw 'Stop listening and exit Matinier before updating the desktop runtime.'
    }
}

function Test-SidecarCurrent($sourceApp, $installedApp, $sourceSchema, $installedSchema) {
    if (!(Test-Path -LiteralPath $installedApp -PathType Container) -or
        !(Test-Path -LiteralPath $installedSchema -PathType Leaf)) { return $false }
    if ((Get-FileHash -LiteralPath $sourceSchema).Hash -ne (Get-FileHash -LiteralPath $installedSchema).Hash) { return $false }
    $sources = @(Get-ChildItem -LiteralPath $sourceApp -Recurse -File -Filter '*.py')
    $installed = @(Get-ChildItem -LiteralPath $installedApp -Recurse -File -Filter '*.py')
    if ($sources.Count -ne $installed.Count) { return $false }
    foreach ($file in $sources) {
        $old = Join-Path $installedApp ([IO.Path]::GetRelativePath($sourceApp, $file.FullName))
        if (!(Test-Path -LiteralPath $old -PathType Leaf) -or
            (Get-FileHash -LiteralPath $file.FullName).Hash -ne (Get-FileHash -LiteralPath $old).Hash) { return $false }
    }
    return $true
}

function Copy-TranslationDependencies($destination) {
    $source = Join-Path $project 'backend/.venv/Lib/site-packages'
    foreach ($name in 'httpx','httpcore','h11','anyio','idna','certifi') {
        $package = Join-Path $source $name
        if (!(Test-Path -LiteralPath $package -PathType Container)) {
            throw "Install the backend Python dependencies before bundling $name."
        }
        Copy-Item -LiteralPath $package -Destination $destination -Recurse -Force
        Get-ChildItem -LiteralPath $source -Directory -Filter "$name-*.dist-info" | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination $destination -Recurse -Force
        }
    }
}

if (!(Test-Path -LiteralPath (Join-Path $sidecar 'python.exe') -PathType Leaf)) {
    throw 'desktop/runtime/sidecar/python.exe is missing. Assemble the Sidecar first.'
}
Assert-DesktopStopped
New-Item -ItemType Directory -Path $target -Force | Out-Null
$guard = [IO.File]::Open($developmentGuard, 'OpenOrCreate', 'Write', 'None')
$work = Join-Path $target ('desktop-update-' + [Guid]::NewGuid().ToString('N'))
$previous = Join-Path $work 'previous'
$staged = Join-Path $work 'runtime'
$preserveForRecovery = $false

try {
    & node (Join-Path $PSScriptRoot 'ui/build.mjs')
    if ($LASTEXITCODE -ne 0) { throw 'Desktop UI build failed.' }
    & cargo build --offline --locked --manifest-path $manifest --target-dir $target `
        --release --features desktop-shell,windows-runtime --bin matinier-desktop
    if ($LASTEXITCODE -ne 0) { throw 'Desktop executable build failed.' }

    $appSource = Join-Path $project 'backend/app'
    $schemaSource = Join-Path $PSScriptRoot 'sidecar/schema-v1.sql'
    $builtExe = Join-Path $target 'release/matinier-desktop.exe'
    $mainExe = Join-Path $runtime 'matinier-desktop.exe'
    if ((Test-Path -LiteralPath $mainExe -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $sidecar 'site-packages/httpx/__init__.py') -PathType Leaf) -and
        (Test-SidecarCurrent $appSource (Join-Path $sidecar 'app') $schemaSource (Join-Path $runtime 'desktop/sidecar/schema-v1.sql'))) {
        New-Item -ItemType Directory -Path $work | Out-Null
        $stagedExe = Join-Path $work 'matinier-desktop.update'
        Copy-Item -LiteralPath $builtExe -Destination $stagedExe
        Assert-DesktopStopped
        [IO.File]::Replace($stagedExe, $mainExe, [NullString]::Value)
        Write-Output $mainExe
        return
    }

    $stagedSidecar = Join-Path $staged 'sidecar'
    $stagedApp = Join-Path $stagedSidecar 'app'
    $stagedSchema = Join-Path $staged 'desktop/sidecar'
    New-Item -ItemType Directory -Path $stagedApp,$stagedSchema -Force | Out-Null
    Get-ChildItem -LiteralPath $sidecar -Force | Where-Object Name -ne 'app' | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination $stagedSidecar -Recurse
    }
    if (!(Test-Path -LiteralPath (Join-Path $stagedSidecar 'site-packages/httpx/__init__.py') -PathType Leaf)) {
        Copy-TranslationDependencies (Join-Path $stagedSidecar 'site-packages')
    }
    Get-ChildItem -LiteralPath $appSource -Recurse -File -Filter '*.py' | ForEach-Object {
        $destination = Join-Path $stagedApp ([IO.Path]::GetRelativePath($appSource, $_.FullName))
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath $_.FullName -Destination $destination
    }
    Copy-Item -LiteralPath $schemaSource -Destination $stagedSchema
    Copy-Item -LiteralPath $builtExe -Destination $staged
    & (Join-Path $stagedSidecar 'python.exe') -I -B -c 'import httpx, app.desktop.__main__, app.desktop.ingress'
    if ($LASTEXITCODE -ne 0) { throw 'Staged Sidecar could not load.' }

    Assert-DesktopStopped
    [IO.Directory]::Move($runtime, $previous)
    $preserveForRecovery = $true
    try {
        [IO.Directory]::Move($staged, $runtime)
    } catch {
        [IO.Directory]::Move($previous, $runtime)
        $preserveForRecovery = $false
        throw
    }
    $preserveForRecovery = $false
    Write-Output (Join-Path $runtime 'matinier-desktop.exe')
} finally {
    try {
        if (!$preserveForRecovery -and (Test-Path -LiteralPath $work -PathType Container)) {
            $resolvedTarget = (Resolve-Path -LiteralPath $target).Path
            $resolvedWork = (Resolve-Path -LiteralPath $work).Path
            if ((Split-Path -Parent $resolvedWork) -eq $resolvedTarget -and (Split-Path -Leaf $resolvedWork) -like 'desktop-update-*') {
                try {
                    Remove-Item -LiteralPath $resolvedWork -Recurse -Force
                } catch {
                    Write-Warning "Temporary desktop update files remain at $resolvedWork"
                }
            }
        }
    } finally {
        $guard.Dispose()
    }
}
