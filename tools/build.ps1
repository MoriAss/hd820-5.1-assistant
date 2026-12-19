# PowerShell 7, Windows x64. Always create a fresh staging directory.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutDir)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$out = [IO.Path]::GetFullPath($OutDir)
if (Test-Path -LiteralPath $out) { throw 'Choose a new directory for the build.' }
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location -LiteralPath $root
try {
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    if (!$env:RUSTFLAGS -and !$oldFlags) {
        $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$root=/src" + [char]31 + "--remap-path-prefix=$cargoHome=/cargo"
    }
    $meta = cargo metadata --no-deps --locked --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
    cargo build --locked --release -p hd820
    if ($LASTEXITCODE) { throw 'Release build failed' }
    $sysroot = rustc --print sysroot
    if ($LASTEXITCODE) { throw 'Cannot determine sysroot' }
    $copyright = Join-Path $sysroot 'share/doc/rust/COPYRIGHT-library.html'
    if (!(Test-Path -LiteralPath $copyright)) { throw 'Install the Rust toolchain copyright files first.' }
    New-Item -ItemType Directory -Path $out | Out-Null
    $exe = Join-Path $out 'HD820-Rust.exe'
    Copy-Item -LiteralPath (Join-Path $meta.target_directory 'release/hd820.exe') -Destination $exe
    python tools/stamp.py $exe
    if ($LASTEXITCODE) { throw 'Failed to stamp the executable' }
    Copy-Item -LiteralPath 'README.md','LICENSE','THIRD_PARTY_NOTICES.md',$copyright -Destination $out
    New-Item -ItemType Directory -Path (Join-Path $out 'docs') | Out-Null
    Copy-Item -LiteralPath 'docs/preview.png','docs/DEVELOPMENT.md' -Destination (Join-Path $out 'docs')
    Get-FileHash -Algorithm SHA256 -LiteralPath $exe
} finally {
    Pop-Location
    $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags
}
