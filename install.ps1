#Requires -Version 7.0
<#
.SYNOPSIS
    Install cxb on Windows. Run with -Help for the options. 在 Windows 上安装 cxb，用 -Help 查看选项。
#>
param(
    [string]$Prefix = (Join-Path $env:USERPROFILE ".cxb"),
    [string]$SkillDir = "",
    [switch]$FromSource,
    [string]$CargoTargetDir = "",
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
# 输出接到管道或文件时（例如由 Claude Code 运行）用 UTF-8；直接显示在终端里时不改终端的设置。
if ([Console]::IsOutputRedirected) { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) }

# 输出语言与 cxb 的判断顺序一致：cxb 的 language 设置、环境变量、系统语言；是中文用中文，其余用英文。
function Get-InstallerLanguage {
    $dataRoot = if ($env:CXB_HOME) { $env:CXB_HOME } else { Join-Path $env:USERPROFILE ".codex-bridge" }
    $locale = ""
    try { $locale = [string]([System.IO.File]::ReadAllText((Join-Path $dataRoot "config.json")) | ConvertFrom-Json -AsHashtable)["language"] } catch { }
    if ($locale -cnotin @("zh", "en")) { $locale = "" }
    foreach ($candidate in @($env:LC_ALL, $env:LC_MESSAGES, $env:LANG)) { if (-not $locale) { $locale = $candidate } }
    if (-not $locale -or $locale -match '^(C|POSIX)($|\.)') {
        # 与 cxb 用同一个来源；没有 bun 时用 Windows 的显示语言。
        try { $locale = [string](bun -e 'console.log(Intl.DateTimeFormat().resolvedOptions().locale)' 2>$null) } catch { $locale = "" }
        if (-not $locale) { $locale = (Get-UICulture).Name }
    }
    if ($locale -match '^zh($|[-_.])') { "zh" } else { "en" }
}
$Lang = Get-InstallerLanguage

# 两种语言的文字写在一起：T "中文" "English"。
function T([string]$Zh, [string]$En) { if ($Lang -eq "zh") { $Zh } else { $En } }

if ($Help) {
    Write-Host (T @'
用法：install.ps1 [选项]

默认下载对应版本的安装包，核对校验和后安装。

选项：
  -Prefix <目录>          安装目录，默认 %USERPROFILE%\.cxb
  -SkillDir <目录>        技能根目录（例如 %USERPROFILE%\.claude\skills）；给出时安装 <目录>\cxb\SKILL.md
  -FromSource             不下载安装包，用当前仓库的源码编译（需要 Rust）
  -CargoTargetDir <目录>  cargo 编译目录，默认 CARGO_TARGET_DIR 或 broker-rs\target；只用于 -FromSource
  -Help                   显示本帮助

安装脚本不改用户 PATH，结束时打印加入 PATH 的命令。
'@ @'
Usage: install.ps1 [options]

Downloads the package for this version, verifies its checksum and installs it.

Options:
  -Prefix <dir>           Install directory; default %USERPROFILE%\.cxb
  -SkillDir <dir>         Skill root (for example %USERPROFILE%\.claude\skills); if given, installs <dir>\cxb\SKILL.md
  -FromSource             Build from this repository instead of downloading (needs Rust)
  -CargoTargetDir <dir>   cargo build directory; default CARGO_TARGET_DIR or broker-rs\target; only with -FromSource
  -Help                   Show this help

The installer does not change the user PATH; it prints the command to add cxb to it.
'@)
    exit 0
}

# 发布时写入本脚本所属的版本；在仓库里运行时为空，按 package.json 的版本下载。
$ReleaseVersion = ""
$ReleaseBase = if ($env:CXB_RELEASE_BASE_URL) { $env:CXB_RELEASE_BASE_URL } else { "https://github.com/Dugumo2/codex-bridge/releases" }
# 经 irm | iex 运行时没有脚本文件，$PSScriptRoot 为空。
$RepoDir = $PSScriptRoot
$Prefix = [System.IO.Path]::GetFullPath($Prefix)
$Utf8 = [System.Text.UTF8Encoding]::new($false)

function Fail([string]$Zh, [string]$En) {
    Write-Host "$(T '安装失败：' 'Installation failed: ')$(T $Zh $En)" -ForegroundColor Red
    exit 1
}

function Invoke-Step([string]$Zh, [string]$En, [scriptblock]$Block) {
    Write-Host "== $(T $Zh $En)"
    & $Block
    if ($LASTEXITCODE -ne 0) { Fail "$Zh（退出码 $LASTEXITCODE）" "$En (exit code $LASTEXITCODE)" }
}

# 安装会整体替换前缀里的 scripts、prompts、skill，并写入 bin 里的命令，所以只装进 cxb 专用目录：
# 有安装标记、不存在或为空的前缀可以安装；没有标记、只含这四个子目录且装着 cxb 的前缀是加标记以前的旧安装，也可以；
# 其余一律拒绝，不删除任何内容。开始前查一次，替换前再查一次。
$InstallMarker = ".cxb-install"
function Fail-LegacyForeign([string]$Relative) {
    Fail "安装目录 $Prefix 像是旧版 cxb 安装，但 $Relative 不属于 cxb；为避免误删已停止，请移走该条目或改用 cxb 专用目录" `
        "the install directory $Prefix looks like an older cxb install, but $Relative does not belong to cxb. Stopped to avoid deleting it; move it away or use a directory just for cxb"
}

# 链接会让枚举跟着目标走；旧安装识别时一律拒绝。
function Test-LegacyContainer([string]$Path, [string]$Relative) {
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $false }
    if ($item.LinkType -or -not $item.PSIsContainer) { Fail-LegacyForeign $Relative }
    return $true
}

function Test-LegacyEntry([System.IO.FileSystemInfo]$Item, [string]$Relative, [string[]]$AllowedFiles) {
    if ($Item.LinkType) { Fail-LegacyForeign $Relative }
    if ($Item.Name -eq ".DS_Store" -and -not $Item.PSIsContainer) { return }
    if (($AllowedFiles -notcontains $Item.Name) -or $Item.PSIsContainer) { Fail-LegacyForeign $Relative }
}

function Test-LegacyScripts {
    $relative = "scripts"
    $path = Join-Path $Prefix $relative
    if (-not (Test-LegacyContainer $path $relative)) { return }
    foreach ($item in Get-ChildItem -LiteralPath $path -Force) {
        Test-LegacyEntry $item (Join-Path $relative $item.Name) @("cxb.js", "cxb-broker.exe")
    }
}

function Test-LegacyPrompts {
    $relative = "prompts"
    $path = Join-Path $Prefix $relative
    if (-not (Test-LegacyContainer $path $relative)) { return }
    foreach ($item in Get-ChildItem -LiteralPath $path -Force) {
        $itemRelative = Join-Path $relative $item.Name
        if ($item.LinkType) { Fail-LegacyForeign $itemRelative }
        if ($item.Name -eq ".DS_Store" -and -not $item.PSIsContainer) { continue }
        # 只认历史上随 cxb 发布过的内置模板；用户自己放的其他 .md 不能随目录一起删掉。
        if ($item.PSIsContainer -or $item.Name -notin @("adversarial-review.md", "collab.md", "plan-review.md")) { Fail-LegacyForeign $itemRelative }
    }
}

function Test-LegacySkill {
    $relative = "skill"
    $path = Join-Path $Prefix $relative
    if (-not (Test-LegacyContainer $path $relative)) { return }
    foreach ($item in Get-ChildItem -LiteralPath $path -Force) {
        $itemRelative = Join-Path $relative $item.Name
        if ($item.LinkType) { Fail-LegacyForeign $itemRelative }
        if ($item.Name -eq ".DS_Store" -and -not $item.PSIsContainer) { continue }
        if ($item.Name -ne "cxb" -or -not $item.PSIsContainer) { Fail-LegacyForeign $itemRelative }
        foreach ($inner in Get-ChildItem -LiteralPath $item.FullName -Force) {
            Test-LegacyEntry $inner (Join-Path $itemRelative $inner.Name) @("SKILL.md", "LICENSE.txt")
        }
    }
}

function Test-LegacyBin {
    $relative = "bin"
    $path = Join-Path $Prefix $relative
    if (-not (Test-LegacyContainer $path $relative)) { return }
    foreach ($item in Get-ChildItem -LiteralPath $path -Force) {
        Test-LegacyEntry $item (Join-Path $relative $item.Name) @("cxb", "cxb.cmd")
    }
}

function Test-InstallPrefix {
    if (Test-Path -LiteralPath $Prefix -PathType Leaf) { Fail "安装目录已存在且不是目录：$Prefix" "the install directory exists but is not a directory: $Prefix" }
    if (-not (Test-Path -LiteralPath $Prefix -PathType Container)) { return }
    if (Test-Path -LiteralPath (Join-Path $Prefix $InstallMarker) -PathType Leaf) { return }
    $entries = @(Get-ChildItem -LiteralPath $Prefix -Force)
    if ($entries.Count -eq 0) { return }
    $owned = @("scripts", "prompts", "skill", "bin")
    $foreign = @($entries | Where-Object { $owned -notcontains $_.Name })
    $legacy = $foreign.Count -eq 0 -and
        (Test-Path -LiteralPath (Join-Path $Prefix "scripts\cxb.js") -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $Prefix "scripts\cxb-broker.exe") -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $Prefix "skill\cxb\SKILL.md") -PathType Leaf)
    if (-not $legacy) {
        Fail "安装目录 $Prefix 已存在、非空且没有 cxb 安装标记（$InstallMarker）；安装会替换其中的 scripts、prompts、skill 和 bin 里的命令，为避免误删，请改用 cxb 专用目录（默认 ~\.cxb）或空目录" `
            "the install directory $Prefix exists, is not empty and has no cxb install marker ($InstallMarker). Installing replaces scripts, prompts, skill and the commands in bin; to avoid deleting anything by mistake, use a directory just for cxb (default ~\.cxb) or an empty one"
    }
    Test-LegacyScripts
    Test-LegacyPrompts
    Test-LegacySkill
    Test-LegacyBin
}

# 前置检查
Test-InstallPrefix
if ($FromSource -and (-not $RepoDir -or -not (Test-Path -LiteralPath (Join-Path $RepoDir "broker-rs\Cargo.toml") -PathType Leaf))) {
    Fail "-FromSource 需要用克隆下来的仓库里的 install.ps1" "-FromSource needs the install.ps1 inside a clone of the repository"
}
if ($CargoTargetDir -and -not $FromSource) { Fail "-CargoTargetDir 只能和 -FromSource 一起用" "-CargoTargetDir only works with -FromSource" }
$Version = $ReleaseVersion
if (-not $Version -and $RepoDir) {
    $package = Join-Path $RepoDir "package.json"
    if (Test-Path -LiteralPath $package -PathType Leaf) { $Version = ([System.IO.File]::ReadAllText($package, $Utf8) | ConvertFrom-Json).version }
}
if (-not $Version) {
    Fail "无法确定要安装的版本；请从 https://github.com/Dugumo2/codex-bridge/releases/latest 重新下载 install.ps1" `
        "cannot determine which version to install; download install.ps1 again from https://github.com/Dugumo2/codex-bridge/releases/latest"
}

$required = @("bun", "codex") + @(if ($FromSource) { "cargo" })
$missing = @($required | Where-Object { -not (Get-Command $_ -ErrorAction SilentlyContinue) })
if ($missing) {
    $cargoHint = if ($FromSource) { T "；cargo：https://rustup.rs/" "; cargo: https://rustup.rs/" } else { "" }
    Fail "缺少 $($missing -join '、')（bun：https://bun.sh/；codex：npm install -g @openai/codex$cargoHint）" `
        "missing $($missing -join ', ') (bun: https://bun.sh/; codex: npm install -g @openai/codex$cargoHint)"
}

$scripts = Join-Path $Prefix "scripts"
$broker = Join-Path $scripts "cxb-broker.exe"
# 准备期间可能又有任务开始，动文件前请空闲的 broker 退出；有任务在跑就停在这里。正在运行的 exe 不能删除，要等它真正退出。
function Wait-BrokerExit([string]$Stage) {
    if (-not (Test-Path -LiteralPath $broker)) { return }
    bun (Join-Path $Stage "scripts\cxb.js") update --prepare
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    for ($i = 0; ; $i++) {
        try { [System.IO.File]::Open($broker, "Open", "ReadWrite", "None").Dispose(); return }
        catch { if ($i -ge 150) { Fail "$broker 仍在运行，没有改动现有安装；请稍后重试" "$broker is still running; the current install was not changed. Try again later" } }
        Start-Sleep -Milliseconds 100
    }
}

# 两种来源都先在临时目录里备齐 scripts、prompts、skill，全部成功后才动安装目录。
function Build-FromSource([string]$Stage) {
    Push-Location $RepoDir
    try {
        Invoke-Step "安装依赖" "Installing dependencies" { bun install --frozen-lockfile }
        $target = if ($CargoTargetDir) { $CargoTargetDir } elseif ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoDir "broker-rs\target" }
        $env:CARGO_TARGET_DIR = $target
        Invoke-Step "构建 cxb-broker 正式版" "Building the cxb-broker release" { cargo build --release --manifest-path (Join-Path $RepoDir "broker-rs\Cargo.toml") }
        New-Item -ItemType Directory -Path (Join-Path $Stage "scripts"), (Join-Path $Stage "skill") -Force | Out-Null
        Invoke-Step "打包 CLI" "Bundling the CLI" { bun build (Join-Path $RepoDir "src\cxb\main.ts") --target bun --outfile (Join-Path $Stage "scripts\cxb.js") }
        Copy-Item -LiteralPath (Join-Path $target "release\cxb-broker.exe") -Destination (Join-Path $Stage "scripts\cxb-broker.exe")
        Copy-Item -LiteralPath (Join-Path $RepoDir "src\prompts") -Destination (Join-Path $Stage "prompts") -Recurse
        Copy-Item -LiteralPath (Join-Path $RepoDir "plugin\skills\cxb") -Destination (Join-Path $Stage "skill\cxb") -Recurse
        Copy-Item -LiteralPath (Join-Path $RepoDir "plugin\SKILL.zh-CN.md") -Destination (Join-Path $Stage "skill\cxb\SKILL.zh-CN.md")
        Copy-Item -LiteralPath (Join-Path $RepoDir "LICENSE") -Destination (Join-Path $Stage "skill\cxb\LICENSE.txt")
    } finally {
        Pop-Location
    }
}

function Get-Release([string]$Stage) {
    $asset = "cxb-windows-x64.zip"
    $url = "$ReleaseBase/download/v$Version"
    Write-Host "== $(T "下载 cxb $Version（$asset）" "Downloading cxb $Version ($asset)")"
    foreach ($name in @("SHA256SUMS", $asset)) {
        try { Invoke-WebRequest -Uri "$url/$name" -OutFile (Join-Path $Stage $name) -MaximumRetryCount 2 -RetryIntervalSec 2 }
        catch { Fail "下载失败：$url/$name；$($_.Exception.Message)" "download failed: $url/$name; $($_.Exception.Message)" }
    }
    $expected = ""
    foreach ($line in [System.IO.File]::ReadAllLines((Join-Path $Stage "SHA256SUMS"), $Utf8)) {
        $hash, $name = $line -split '\s+', 2
        if ($name -eq $asset) { $expected = $hash }
    }
    $actual = (Get-FileHash -LiteralPath (Join-Path $Stage $asset) -Algorithm SHA256).Hash
    if (-not $expected -or $actual -ne $expected) {
        Fail "$asset 的校验和不对，下载可能不完整；没有改动现有安装，请重试" `
            "the checksum of $asset does not match; the download may be incomplete. The current install was not changed; try again"
    }
    Expand-Archive -LiteralPath (Join-Path $Stage $asset) -DestinationPath $Stage
}

$bin = Join-Path $Prefix "bin"
$stage = Join-Path ([System.IO.Path]::GetTempPath()) "cxb-install-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    if ($FromSource) { Build-FromSource $stage } else { Get-Release $stage }

    # 只清理本安装自己的子目录，Prefix 里其他内容不动；首次安装先写标记，中途失败后重装仍认得这是 cxb 专用目录。
    Test-InstallPrefix
    Wait-BrokerExit $stage
    New-Item -ItemType Directory -Path $Prefix -Force | Out-Null
    if ($SkillDir) { $SkillDir = [System.IO.Path]::GetFullPath($SkillDir) }
    # 标记里的内容供 cxb update、cxb uninstall 使用。
    $marker = [ordered]@{ version = $Version; source = $(if ($FromSource) { "source" } else { "release" }); skillDir = $(if ($SkillDir) { $SkillDir } else { $null }) }
    $markerPath = Join-Path $Prefix $InstallMarker
    $markerText = "$($marker | ConvertTo-Json)`n"
    if (-not (Test-Path -LiteralPath $markerPath)) { [System.IO.File]::WriteAllText($markerPath, $markerText, $Utf8) }
    # 先全部拷到安装目录里再切换：磁盘写满时停在拷贝这一步，原来的安装还能用。
    $incoming = Join-Path $Prefix ".cxb-new"
    if (Test-Path -LiteralPath $incoming) { Remove-Item -LiteralPath $incoming -Recurse -Force }
    New-Item -ItemType Directory -Path $incoming | Out-Null
    try { foreach ($sub in @("scripts", "prompts", "skill")) { Copy-Item -LiteralPath (Join-Path $stage $sub) -Destination (Join-Path $incoming $sub) -Recurse } }
    catch {
        Remove-Item -LiteralPath $incoming -Recurse -Force -ErrorAction SilentlyContinue
        Fail "无法写入 $Prefix；没有改动现有安装：$($_.Exception.Message)" "cannot write to $Prefix; the current install was not changed: $($_.Exception.Message)"
    }
    foreach ($sub in @("scripts", "prompts", "skill")) {
        $target = Join-Path $Prefix $sub
        if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Recurse -Force }
        Move-Item -LiteralPath (Join-Path $incoming $sub) -Destination $target
    }
    Remove-Item -LiteralPath $incoming
    [System.IO.File]::WriteAllText($markerPath, $markerText, $Utf8)
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}

# cxb update 时 cmd 正在执行 cxb.cmd，删掉它会让 cmd 报错，所以只覆盖、不删除 bin。
New-Item -ItemType Directory -Path $bin -Force | Out-Null
$entry = Join-Path $scripts "cxb.js"
# 用相对自身的位置，不写入安装路径：cmd 按系统代码页读批处理文件，路径里有中文时会读错。
[System.IO.File]::WriteAllText((Join-Path $bin "cxb.cmd"), "@bun `"%~dp0..\scripts\cxb.js`" %*`r`n", $Utf8)
[System.IO.File]::WriteAllText((Join-Path $bin "cxb"), "#!/usr/bin/env bash`nexec bun `"$($entry -replace '\\', '/')`" `"`$@`"`n", $Utf8)

if ($SkillDir) {
    $skillTarget = Join-Path $SkillDir "cxb"
    New-Item -ItemType Directory -Path $skillTarget -Force | Out-Null
    $skillFile = if ($Lang -eq "zh") { "SKILL.zh-CN.md" } else { "SKILL.md" }
    Copy-Item -LiteralPath (Join-Path $Prefix "skill\cxb\$skillFile") -Destination (Join-Path $skillTarget "SKILL.md") -Force
    Copy-Item -LiteralPath (Join-Path $Prefix "skill\cxb\LICENSE.txt") -Destination (Join-Path $skillTarget "LICENSE.txt") -Force
    Write-Host "$(T '已注册技能：' 'Skill registered: ')$skillTarget\SKILL.md"
}

# 用安装包内的绝对路径验证，不依赖 PATH，也不受开发用的 broker 覆盖变量影响。
$cxb = Join-Path $bin "cxb.cmd"
$savedBroker = $env:CXB_BROKER_BIN
Remove-Item Env:CXB_BROKER_BIN -ErrorAction SilentlyContinue
try {
    Invoke-Step "检查版本" "Checking the version" { & $cxb --version }
    Write-Host "== $(T "环境诊断（只有 FAIL 视为安装失败）" "Checking the environment (only FAIL means the installation failed)")"
    & $cxb doctor
    if ($LASTEXITCODE -ne 0) { Fail "cxb doctor 报告 FAIL，见上方输出" "cxb doctor reported FAIL; see the output above" }
} finally {
    if ($null -ne $savedBroker) { $env:CXB_BROKER_BIN = $savedBroker }
}

Write-Host ""
Write-Host "$(T '安装完成：' 'Installed: ')$Prefix"
Write-Host (T "把 cxb 加入当前用户 PATH（需要时手动执行）：" "To add cxb to the current user's PATH, run this if needed:")
Write-Host "  [Environment]::SetEnvironmentVariable('Path', '$bin;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
