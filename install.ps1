#Requires -Version 7.0
<#
.SYNOPSIS
    在 Windows 上安装 cxb。
.DESCRIPTION
    构建 cxb-broker 正式版与打包的 CLI，安装到 -Prefix 指定目录：
      <Prefix>\scripts\cxb.js          打包后的 CLI（用 bun 运行）
      <Prefix>\scripts\cxb-broker.exe  broker（CLI 在同目录查找）
      <Prefix>\prompts\*.md            内置模板（CLI 按 scripts 的上一级查找）
      <Prefix>\skill\cxb\SKILL.md      生成的技能文件（供审阅；给出 -SkillDir 才注册）
      <Prefix>\bin\cxb.cmd、cxb        命令包装
    不修改用户 PATH，结束时打印加入 PATH 的命令。
.PARAMETER Prefix
    安装目录，默认 %USERPROFILE%\.cxb。
.PARAMETER SkillDir
    技能根目录（例如 %USERPROFILE%\.claude\skills）。给出时把 SKILL.md 装到 <SkillDir>\cxb\SKILL.md；默认不注册。
.PARAMETER CargoTargetDir
    cargo 编译目录，默认用环境变量 CARGO_TARGET_DIR，没设时用仓库里的 broker-rs\target。
#>
param(
    [string]$Prefix = (Join-Path $env:USERPROFILE ".cxb"),
    [string]$SkillDir = "",
    [string]$CargoTargetDir = "",
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($Help) {
    Get-Help $MyInvocation.MyCommand.Path -Detailed
    exit 0
}

$RepoDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$Prefix = [System.IO.Path]::GetFullPath($Prefix)
$Utf8 = [System.Text.UTF8Encoding]::new($false)

function Fail([string]$Message) {
    Write-Host "安装失败：$Message" -ForegroundColor Red
    exit 1
}

function Invoke-Step([string]$Name, [scriptblock]$Block) {
    Write-Host "== $Name"
    & $Block
    if ($LASTEXITCODE -ne 0) { Fail "$Name（退出码 $LASTEXITCODE）" }
}

# 只取 frontmatter 的 name、description、sandbox（与 CLI 的模板解析口径一致：首行 ---，到下一个 --- 为止）。
function Read-TemplateMeta([string]$Path) {
    $lines = [System.IO.File]::ReadAllLines($Path, $Utf8)
    $meta = @{ name = [System.IO.Path]::GetFileNameWithoutExtension($Path); description = ""; sandbox = "" }
    if ($lines.Count -eq 0 -or $lines[0].Trim() -ne "---") { return $meta }
    for ($i = 1; $i -lt $lines.Count; $i++) {
        if ($lines[$i].Trim() -eq "---") { break }
        if ($lines[$i] -match '^\s*(name|description|sandbox)\s*:\s*(.*)$') { $meta[$Matches[1]] = $Matches[2].Trim() }
    }
    return $meta
}

function Write-SkillMd([string]$PromptsDir, [string]$OutPath) {
    $rows = @("| 模板 | 用途 | 建议沙箱 |", "|---|---|---|")
    foreach ($file in Get-ChildItem -LiteralPath $PromptsDir -Filter *.md | Sort-Object Name) {
        $meta = Read-TemplateMeta $file.FullName
        $sandbox = if ($meta.sandbox) { $meta.sandbox } else { "（按参数）" }
        $rows += "| ``$($meta.name)`` | $($meta.description -replace '\|', '\|') | $sandbox |"
    }
    $source = [System.IO.File]::ReadAllText((Join-Path $RepoDir "SKILL.md"), $Utf8)
    if (-not $source.Contains("<!-- TEMPLATES -->")) { Fail "SKILL.md 缺少模板表占位 <!-- TEMPLATES -->" }
    $text = $source.Replace("<!-- TEMPLATES -->", ($rows -join "`n"))
    New-Item -ItemType Directory -Path (Split-Path $OutPath) -Force | Out-Null
    [System.IO.File]::WriteAllText($OutPath, $text, $Utf8)
}

# 安装会整体替换前缀里的 scripts、prompts、skill、bin，所以只装进 cxb 专用目录：
# 有安装标记、不存在或为空的前缀可以安装；没有标记、只含这四个子目录且装着 cxb 的前缀是加标记以前的旧安装，也可以；
# 其余一律拒绝，不删除任何内容。构建前查一次，替换前再查一次。
$InstallMarker = ".cxb-install"
function Fail-LegacyForeign([string]$Relative) {
    Fail "安装目录 $Prefix 像是旧版 cxb 安装，但 $Relative 不属于 cxb；为避免误删已停止，请移走该条目或改用 cxb 专用目录"
}

# 链接会让枚举跟着目标走，Windows PowerShell 5.1 的递归删除还会沿联接点删除目标内容；旧安装识别时一律拒绝。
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
    if (Test-Path -LiteralPath $Prefix -PathType Leaf) { Fail "安装目录已存在且不是目录：$Prefix" }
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
        Fail "安装目录 $Prefix 已存在、非空且没有 cxb 安装标记（$InstallMarker）；安装会整体替换其中的 scripts、prompts、skill、bin，为避免误删，请改用 cxb 专用目录（默认 ~\.cxb）或空目录"
    }
    Test-LegacyScripts
    Test-LegacyPrompts
    Test-LegacySkill
    Test-LegacyBin
}

# 前置检查
Test-InstallPrefix
$missing = @("bun", "codex", "cargo") | Where-Object { -not (Get-Command $_ -ErrorAction SilentlyContinue) }
if ($missing) { Fail "缺少 $($missing -join '、')（bun：https://bun.sh/；codex：npm install -g @openai/codex；cargo：https://rustup.rs/）" }

$scripts = Join-Path $Prefix "scripts"
$broker = Join-Path $scripts "cxb-broker.exe"
if (Test-Path -LiteralPath $broker) {
    try { [System.IO.File]::Open($broker, "Open", "ReadWrite", "None").Dispose() }
    catch { Fail "已安装的 cxb-broker 正在运行，无法覆盖：等它空闲退出（默认 5 分钟）或停止正在进行的任务后重试" }
}

Push-Location $RepoDir
try {
    Invoke-Step "安装依赖" { bun install --frozen-lockfile }
    if (-not $CargoTargetDir) {
        $CargoTargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoDir "broker-rs\target" }
    }
    $env:CARGO_TARGET_DIR = $CargoTargetDir
    Invoke-Step "构建 cxb-broker 正式版" { cargo build --release --manifest-path (Join-Path $RepoDir "broker-rs\Cargo.toml") }

    # 只清理本安装自己的子目录，Prefix 里其他内容不动；先写标记，中途失败后重装仍认得这是 cxb 专用目录。
    Test-InstallPrefix
    New-Item -ItemType Directory -Path $Prefix -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $Prefix $InstallMarker), "codex-bridge 安装目录标记：本目录的 scripts、prompts、skill、bin 由安装脚本整体替换。`n", $Utf8)
    foreach ($sub in @("scripts", "prompts", "skill", "bin")) {
        $target = Join-Path $Prefix $sub
        if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Recurse -Force }
    }
    New-Item -ItemType Directory -Path $scripts -Force | Out-Null

    Invoke-Step "打包 CLI" { bun build (Join-Path $RepoDir "src\cxb\main.ts") --target bun --outfile (Join-Path $scripts "cxb.js") }
    Copy-Item -LiteralPath (Join-Path $CargoTargetDir "release\cxb-broker.exe") -Destination $broker
    Copy-Item -LiteralPath (Join-Path $RepoDir "src\prompts") -Destination (Join-Path $Prefix "prompts") -Recurse

    $skillOut = Join-Path $Prefix "skill\cxb\SKILL.md"
    Write-SkillMd (Join-Path $RepoDir "src\prompts") $skillOut
    Copy-Item -LiteralPath (Join-Path $RepoDir "LICENSE") -Destination (Join-Path (Split-Path $skillOut) "LICENSE.txt")
} finally {
    Pop-Location
}

$bin = Join-Path $Prefix "bin"
New-Item -ItemType Directory -Path $bin -Force | Out-Null
$entry = Join-Path $scripts "cxb.js"
[System.IO.File]::WriteAllText((Join-Path $bin "cxb.cmd"), "@bun `"$entry`" %*`r`n", $Utf8)
[System.IO.File]::WriteAllText((Join-Path $bin "cxb"), "#!/usr/bin/env bash`nexec bun `"$($entry -replace '\\', '/')`" `"`$@`"`n", $Utf8)

if ($SkillDir) {
    $skillTarget = Join-Path ([System.IO.Path]::GetFullPath($SkillDir)) "cxb"
    New-Item -ItemType Directory -Path $skillTarget -Force | Out-Null
    # -LiteralPath 不展开通配符，按文件逐个复制。
    foreach ($file in Get-ChildItem -LiteralPath (Join-Path $Prefix "skill\cxb") -File) {
        Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $skillTarget $file.Name) -Force
    }
    Write-Host "已注册技能：$skillTarget\SKILL.md"
}

# 用安装包内的绝对路径验证，不依赖 PATH，也不受开发用的 broker 覆盖变量影响。
$cxb = Join-Path $bin "cxb.cmd"
$savedBroker = $env:CXB_BROKER_BIN
Remove-Item Env:CXB_BROKER_BIN -ErrorAction SilentlyContinue
try {
    Invoke-Step "检查版本" { & $cxb --version }
    Write-Host "== 环境诊断（只有 FAIL 视为安装失败）"
    & $cxb doctor
    if ($LASTEXITCODE -ne 0) { Fail "cxb doctor 报告 FAIL，见上方输出" }
} finally {
    if ($null -ne $savedBroker) { $env:CXB_BROKER_BIN = $savedBroker }
}

Write-Host ""
Write-Host "安装完成：$Prefix"
Write-Host "把 cxb 加入当前用户 PATH（需要时手动执行）："
Write-Host "  [Environment]::SetEnvironmentVariable('Path', '$bin;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
