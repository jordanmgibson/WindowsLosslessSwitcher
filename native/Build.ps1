[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($env:OS -ne 'Windows_NT' -or -not [Environment]::Is64BitProcess) {
    throw 'The native backend must be built in 64-bit PowerShell on Windows.'
}

# Import the x64 compiler environment without launching a visible helper window.
$previousEnvironment = @{}
foreach ($item in Get-ChildItem Env:) { $previousEnvironment[$item.Name] = $item.Value }
Push-Location $PSScriptRoot
try {
    if ($env:VSCMD_ARG_TGT_ARCH -ne 'x64') {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (-not (Test-Path -LiteralPath $vswhere)) { throw 'Install Visual Studio Build Tools with Desktop development with C++.' }
        $installation = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($LASTEXITCODE -ne 0 -or -not $installation) { throw 'An x64 MSVC build environment was not found.' }
        $devcmd = Join-Path $installation 'Common7\Tools\VsDevCmd.bat'
        $environmentLines = & $env:ComSpec /d /s /c "`"$devcmd`" -no_logo -arch=x64 -host_arch=x64 >nul && set"
        if ($LASTEXITCODE -ne 0) { throw 'Initializing the x64 MSVC environment failed.' }
        foreach ($line in $environmentLines) {
            if ($line -match '^([^=]+)=(.*)$') { [Environment]::SetEnvironmentVariable($matches[1], $matches[2], 'Process') }
        }
    }
    $compiler = (& rustc --version) -join ''
    if ($LASTEXITCODE -ne 0 -or $compiler -notmatch '^rustc 1\.100\.0 ') { throw 'Rust 1.100.0 is required; install the pinned native/rust-toolchain.toml toolchain.' }
    $hostLine = & rustc -vV | Select-String '^host: x86_64-pc-windows-msvc$'
    if ($LASTEXITCODE -ne 0 -or -not $hostLine) { throw 'Use the x86_64-pc-windows-msvc Rust toolchain.' }

    # Failed builds must not leave a manifest that makes an old bundle look current.
    $artifacts = Join-Path $PSScriptRoot 'artifacts'
    $manifest = Join-Path $artifacts 'manifest.json'
    if (Test-Path -LiteralPath $manifest) { Remove-Item -LiteralPath $manifest }
    & cargo test --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'Native workspace tests failed.' }
    & cargo build --release --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'Native release build failed.' }

    # Ask Cargo for its resolved target directory; respect CARGO_TARGET_DIR.
    $metadataText = & cargo metadata --format-version 1 --no-deps --locked
    if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed.' }
    $metadata = $metadataText | ConvertFrom-Json
    $release = Join-Path $metadata.target_directory 'release'
    New-Item -ItemType Directory -Path $artifacts -Force | Out-Null
    foreach ($file in @('wls-native-broker.exe', 'apple_source_bridge.dll')) {
        Copy-Item -LiteralPath (Join-Path $release $file) -Destination (Join-Path $artifacts $file) -Force
    }
    [ordered]@{
        protocol = 13
        broker_sha256 = (Get-FileHash -LiteralPath (Join-Path $artifacts 'wls-native-broker.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
        observer_sha256 = (Get-FileHash -LiteralPath (Join-Path $artifacts 'apple_source_bridge.dll') -Algorithm SHA256).Hash.ToLowerInvariant()
    } | ConvertTo-Json | Set-Content -LiteralPath $manifest -Encoding utf8
    Write-Host "Native tests and release build succeeded: $artifacts"
}
finally {
    Pop-Location
    foreach ($item in Get-ChildItem Env:) {
        if (-not $previousEnvironment.ContainsKey($item.Name)) { [Environment]::SetEnvironmentVariable($item.Name, $null, 'Process') }
    }
    foreach ($name in $previousEnvironment.Keys) { [Environment]::SetEnvironmentVariable($name, $previousEnvironment[$name], 'Process') }
}
