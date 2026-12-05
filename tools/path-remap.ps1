# Official builds: keep local paths (user name, checkout folder) out of the binaries.
# Rust embeds source paths in panic locations; --remap-path-prefix rewrites them at build time.
# Dot-source before `cargo build`:  . (Join-Path $PSScriptRoot 'path-remap.ps1')
# The real paths are read here at build time; nothing machine-specific is stored in the repo.
# The per-target variables replace the rustflags of .cargo/config.toml, so crt-static is repeated.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$remapPairs = @(@($cargoHome, 'cargo'), @($rustupHome, 'rustup'), @($repoRoot, 'archdesk'))
if ($remapPairs | Where-Object { $_[0] -match '\s' }) {
    Write-Warning 'path remap skipped: a build path contains spaces (RUSTFLAGS are space-separated)'
} else {
    $remap = ($remapPairs | ForEach-Object { "--remap-path-prefix=$($_[0])=$($_[1])" }) -join ' '
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = "-C target-feature=+crt-static $remap"
    $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=+crt-static $remap"
    Write-Host '==> local paths remapped in this build' -ForegroundColor Cyan
}
