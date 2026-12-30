# Builds the Rust core as a DLL, and the C# declarations for it.
param(
    [ValidateSet('x64', 'ARM64')] [string] $Platform = 'x64',
    [string] $Configuration = 'Debug'
)
$ErrorActionPreference = 'Stop'
# In this form, Visual Studio lists it among the errors.
function Stop-Build($message) { [Console]::Error.WriteLine("build-core : error : $message"); exit 1 }

$root = Resolve-Path "$PSScriptRoot\..\..\.."
$generated = "$PSScriptRoot\..\Generated"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Stop-Build "Starport's core needs Rust. See https://rustup.rs"
}
$target = if ($Platform -eq 'ARM64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
Set-Location $root
if (-not (Test-Path "$(rustc --print sysroot)\lib\rustlib\$target")) {
    Stop-Build "Rust cannot build for $Platform yet. Run: rustup target add $target"
}

$profileFolder = 'debug'
$flags = @()
if ($Configuration -eq 'Release') {
    $profileFolder = 'release'
    $flags = @('--release')
}
# Without this the app would need the Visual C++ runtime to be installed.
$variable = 'CARGO_TARGET_' + $target.Replace('-', '_').ToUpper() + '_RUSTFLAGS'
Set-Item "env:$variable" '-C target-feature=+crt-static'
cargo rustc --locked --quiet --package starport-ffi --lib --crate-type cdylib --target $target @flags
if ($LASTEXITCODE -ne 0) {
    if ($Platform -eq 'ARM64') {
        Stop-Build ("The core could not be built. For ARM64, Visual Studio needs the components " +
            "'MSVC Build Tools for ARM64/ARM64EC' and 'C++ Clang Compiler for Windows'.")
    }
    Stop-Build 'The core could not be built.'
}

$library = "$root\target\$target\$profileFolder\starport_ffi.dll"
$copy = "$generated\$Platform\$Configuration\starport_ffi.dll"
$declarations = "$generated\StarportCore.cs"

# Files that did not change are left alone, so that nothing is compiled again because of them.
New-Item -ItemType Directory -Force (Split-Path $copy) | Out-Null
cargo run --locked --quiet --package starport-bindgen -- csharp $library $declarations
if ($LASTEXITCODE -ne 0) { Stop-Build 'The declarations for the core could not be generated.' }
if (-not (Test-Path $copy) -or
    (Get-Item $copy).LastWriteTimeUtc -ne (Get-Item $library).LastWriteTimeUtc) {
    Copy-Item $library $copy
}
