# gh-scout 一键质量检查脚本
# 依次执行：cargo fmt --check、cargo clippy --all-targets --all-features -- -D warnings、cargo test
# 优先使用本机隔离在 D 盘的 Rust 工具链，避免污染 C 盘用户目录；否则回退到系统 PATH 中的 cargo。
# 构建产物默认放在 D:\Temp\gh-scout-target（可通过环境变量 CARGO_TARGET_DIR 覆盖）。

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $projectRoot 'Cargo.toml'
$isoHome = 'D:\Temp\gh-scout-rust'
$isoToolchain = Join-Path $isoHome 'rustup\toolchains\stable-x86_64-pc-windows-gnu'

if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = if (Test-Path 'D:\') { 'D:\Temp\gh-scout-target' } else { Join-Path $projectRoot 'target' }
}
if (-not (Test-Path -LiteralPath $env:CARGO_TARGET_DIR)) {
    New-Item -ItemType Directory -Force -Path $env:CARGO_TARGET_DIR | Out-Null
}

# 内存与磁盘友好默认值（仅在用户未显式设置时生效，便于与已有增量缓存复用）：
# 1) 关闭 dev/test 调试符号可大幅减少测试可执行文件链接内存与磁盘占用；
# 2) 可用物理内存低于 4 GB 时单任务串行编译，避免并发 rustc/clippy-driver 触发提交配额耗尽（0xc000012d）。
if (-not $env:CARGO_PROFILE_DEV_DEBUG) { $env:CARGO_PROFILE_DEV_DEBUG = '0' }
if (-not $env:CARGO_PROFILE_TEST_DEBUG) { $env:CARGO_PROFILE_TEST_DEBUG = '0' }
if (-not $env:CARGO_PROFILE_DEV_CODEGEN_UNITS) { $env:CARGO_PROFILE_DEV_CODEGEN_UNITS = '2' }
if (-not $env:CARGO_PROFILE_TEST_CODEGEN_UNITS) { $env:CARGO_PROFILE_TEST_CODEGEN_UNITS = '2' }
if (-not $env:CARGO_BUILD_JOBS) {
    $freeMemBytes = 0L
    try { $freeMemBytes = [long]((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory) * 1KB } catch {}
    $env:CARGO_BUILD_JOBS = if ($freeMemBytes -gt 0 -and $freeMemBytes -lt 4GB) { '1' } else { '2' }
}

if (Test-Path -LiteralPath $isoToolchain) {
    $cargo = Join-Path $isoToolchain 'bin\cargo.exe'
    $cargoFmt = Join-Path $isoToolchain 'bin\cargo-fmt.exe'
    $selfContained = Join-Path $isoToolchain 'lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
    $env:RUSTUP_HOME = Join-Path $isoHome 'rustup'
    $env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-gnu'
    $env:CARGO_HOME = Join-Path $isoHome 'cargo'
    $env:PATH = "$selfContained;$($isoToolchain)\bin;$env:PATH"
    # 注意：不要手动设置 RUSTC / RUSTDOC 或 RUSTC_WORKSPACE_WRAPPER。
    # 让 cargo / cargo clippy 自行推导同目录的 rustc / clippy-driver 最稳定；
    # 显式设置 RUSTC 会使 clippy-driver 探测参数嵌套，部分 Windows 环境下探测失败。
    Remove-Item Env:RUSTC -ErrorAction SilentlyContinue
    Remove-Item Env:RUSTDOC -ErrorAction SilentlyContinue
    Remove-Item Env:RUSTC_WORKSPACE_WRAPPER -ErrorAction SilentlyContinue
    Write-Host "[gh-scout] 使用隔离工具链：$isoToolchain"
} else {
    $cargo = 'cargo'
    $cargoFmt = 'cargo'
    Write-Host '[gh-scout] 使用系统 PATH 中的 cargo'
}

Write-Host "[gh-scout] 构建产物目录：$env:CARGO_TARGET_DIR（并行任务数 CARGO_BUILD_JOBS=$env:CARGO_BUILD_JOBS）"

# 子进程可能写入当前工作目录，确保在可写目录下执行
$prevLocation = Get-Location
try {
    Set-Location -LiteralPath $env:CARGO_TARGET_DIR
    & $cargoFmt fmt --manifest-path $manifest --all -- --check
    if ($LASTEXITCODE -ne 0) { throw "cargo fmt --check 失败（退出码 $LASTEXITCODE）" }

    & $cargo clippy --manifest-path $manifest --locked --all-targets --all-features -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw "cargo clippy 失败（退出码 $LASTEXITCODE）" }

    & $cargo test --manifest-path $manifest --locked
    if ($LASTEXITCODE -ne 0) { throw "cargo test 失败（退出码 $LASTEXITCODE）" }

    Write-Host '[gh-scout] fmt、clippy、test 全部通过。'
} finally {
    Set-Location -LiteralPath $prevLocation.Path
}
