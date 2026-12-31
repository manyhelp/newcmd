@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "OLD_CP="
for /f "tokens=2 delims=:" %%C in ('chcp') do set "OLD_CP=%%C"
chcp 65001 >nul
set "ROOT=%~dp0."
call :portable
set "RESULT=%ERRORLEVEL%"
if /i not "%~1"=="--no-pause" pause
(
    if defined OLD_CP chcp %OLD_CP% >nul
    endlocal
    exit /b %RESULT%
)

:portable
set "TRIPLE=x86_64-pc-windows-msvc"
set "EXE=%ROOT%\NewCmd.exe"
set "BUILT=%ROOT%\target\%TRIPLE%\release\newcmd.exe"
set "RUST_HOME=%CARGO_HOME%"
if not defined RUST_HOME set "RUST_HOME=%USERPROFILE%\.cargo"
if exist "%RUST_HOME%\bin\cargo.exe" set "PATH=%RUST_HOME%\bin;%PATH%"
for %%F in (Cargo.toml Cargo.lock src\main.rs app.rc app.manifest icons\icon.ico) do (
    if not exist "%ROOT%\%%F" (
        echo 缺少 %%F，请把批处理放在完整的 NewCmd 源码目录中。
        exit /b 1
    )
)
if exist "%EXE%\" (
    echo NewCmd.exe 是一个目录，无法写入程序。
    exit /b 1
)

rem Build from Cargo home to avoid an unrelated ancestor's registry mirror.
set "BUILD_DIR=%ROOT%"
if exist "%RUST_HOME%\" set "BUILD_DIR=%RUST_HOME%"
pushd "%BUILD_DIR%" || exit /b 1
cargo.exe --version
if errorlevel 1 (
    popd
    echo 请安装 Rust stable x64 MSVC、Visual Studio C++ 生成工具及 Windows SDK。
    exit /b 1
)

echo [1/3] 检查本机依赖缓存...
cargo.exe fetch --locked --offline --target "%TRIPLE%" --manifest-path "%ROOT%\Cargo.toml" >nul 2>&1
if errorlevel 1 (
    echo 本地缓存不完整，正在按 Cargo.lock 获取依赖...
    cargo.exe fetch --locked --target "%TRIPLE%" --manifest-path "%ROOT%\Cargo.toml"
    if errorlevel 1 (
        popd
        echo 获取依赖失败，请检查网络和 Cargo 配置。
        exit /b 1
    )
)
echo [2/3] 编译 NewCmd 便携版 ^(Windows x64 Release^)...
rem Keep host paths out of Rust panic locations, including dependency paths.
rem Pass argument boundaries explicitly so that directory names may contain spaces.
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -Command ^
  "$ErrorActionPreference='Stop';" ^
  "$src=[IO.Path]::GetFullPath($env:ROOT);" ^
  "$sysroot=rustc.exe --print sysroot; if ($LASTEXITCODE -ne 0 -or !$sysroot) {exit 1};" ^
  "$sep=[char]31; $flags=@();" ^
  "if ($env:CARGO_ENCODED_RUSTFLAGS) { $flags += $env:CARGO_ENCODED_RUSTFLAGS.Split($sep) } elseif ($env:RUSTFLAGS) { $flags += $env:RUSTFLAGS.Trim() -split ' +' };" ^
  "$roots=[ordered]@{home=$env:USERPROFILE; rustup=$env:RUSTUP_HOME; cargo=$env:RUST_HOME; rust=$sysroot; project=$src};" ^
  "foreach ($item in $roots.GetEnumerator()) { if ($item.Value) {" ^
  "  $path=[IO.Path]::GetFullPath($item.Value).TrimEnd('\');" ^
  "  $flags += '--remap-path-prefix='+$path+'=/'+$item.Key;" ^
  "  $flags += '--remap-path-prefix='+$path.Replace('\','/')+'=/'+$item.Key;" ^
  "} };" ^
  "$env:CARGO_ENCODED_RUSTFLAGS=$flags -join $sep;" ^
  "cargo.exe build --release --locked --bin newcmd --offline --target $env:TRIPLE --target-dir (Join-Path $src 'target') --manifest-path (Join-Path $src 'Cargo.toml'); exit $LASTEXITCODE"
if errorlevel 1 (
    popd
    echo 编译失败，原程序和配置保持不变。请检查上方错误信息。
    exit /b 1
)
popd
if not exist "%BUILT%" (
    echo 没有找到编译产物 "%BUILT%"。
    exit /b 1
)

echo [3/3] 校验并更新便携程序...
set "STAGED=%ROOT%\.NewCmd-%RANDOM%-%RANDOM%.tmp"
if exist "%STAGED%" exit /b 1
copy /b /y "%BUILT%" "%STAGED%" >nul
if not errorlevel 1 "%SystemRoot%\System32\fc.exe" /b "%BUILT%" "%STAGED%" >nul
if not errorlevel 1 move /y "%STAGED%" "%EXE%" >nul
if errorlevel 1 (
    if exist "%STAGED%" del /q "%STAGED%"
    echo 无法更新 NewCmd.exe。请在任务允许停止时完全退出旧版，检查目录写入权限后重试。
    exit /b 1
)
echo 编译成功。便携版程序位于 "%~dp0NewCmd.exe"
echo 已保留原有 workspaces.json 配置。首次运行会在程序旁创建配置。
exit /b 0
