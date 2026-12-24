#!/usr/bin/env bash
# 在 macOS 或 Linux 上安装 cxb。
# 兼容 macOS 自带的 bash 3.2。

# 整份脚本放进一个大括号组：bash 读完整组才开始执行，经 curl 管道运行时下载中断不会只执行一半，
# 脚本里启动的程序也读不到还没执行的脚本内容。
{
set -euo pipefail

# 发布时写入本脚本所属的版本；在仓库里运行时为空，按 package.json 的版本下载。
release_version=""
release_base=${CXB_RELEASE_BASE_URL:-https://github.com/Dugumo2/codex-bridge/releases}

# 输出语言与 cxb 的判断顺序一致：cxb 的 language 设置、环境变量、系统语言；是中文用中文，其余用英文。
detect_lang() {
    local locale=""
    if command -v bun >/dev/null 2>&1; then
        locale=$(bun -e 'try { const { language } = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8")); if (["zh", "en"].includes(language)) console.log(language); } catch {}' \
            "${CXB_HOME:-${HOME:-}/.codex-bridge}/config.json" 2>/dev/null </dev/null) || true
    fi
    [[ -n $locale ]] || locale=${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}
    case $locale in
        "" | [cC] | [cC].* | [pP][oO][sS][iI][xX] | [pP][oO][sS][iI][xX].*)
            # 与 cxb 用同一个来源；没有 bun 时只能问 macOS 自己。
            locale=$(bun -e 'console.log(Intl.DateTimeFormat().resolvedOptions().locale)' 2>/dev/null </dev/null) ||
                locale=$(defaults read -g AppleLocale 2>/dev/null) || true
            ;;
    esac
    case $locale in
        [zZ][hH] | [zZ][hH][-_.]*) printf 'zh' ;;
        *) printf 'en' ;;
    esac
}
lang=$(detect_lang)

# 两种语言的文字写在一起：t "中文" "English"。
t() {
    if [[ $lang == zh ]]; then printf '%s' "$1"; else printf '%s' "$2"; fi
}

fail() {
    printf '%s%s\n' "$(t '安装失败：' 'Installation failed: ')" "$(t "$1" "$2")" >&2
    exit 1
}

show_help() {
    if [[ $lang != zh ]]; then
        cat <<'EOF'
Usage: ./install.sh [options]

Downloads the package for this version, verifies its checksum and installs it.

Options:
  --prefix <dir>            Install directory; default ~/.cxb
  --skill-dir <dir>         Skill root; if given, installs <dir>/cxb/SKILL.md
  --from-source             Build from this repository instead of downloading (needs Rust)
  --cargo-target-dir <dir>  cargo build directory; default CARGO_TARGET_DIR or broker-rs/target; only with --from-source
  --help                    Show this help

The installer does not change PATH; it prints the export command to run yourself.
EOF
        return
    fi
    cat <<'EOF'
用法：./install.sh [选项]

默认下载对应版本的安装包，核对校验和后安装。

选项：
  --prefix <目录>           安装目录，默认 ~/.cxb
  --skill-dir <目录>        技能根目录；给出时安装 <目录>/cxb/SKILL.md
  --from-source             不下载安装包，用当前仓库的源码编译（需要 Rust）
  --cargo-target-dir <目录> cargo 编译目录，默认 CARGO_TARGET_DIR 或 broker-rs/target；只用于 --from-source
  --help                    显示本帮助

安装脚本不改 PATH，结束时打印需要手动执行的 export 命令。
EOF
}

# 只做词法规范化：展开开头的 ~、补成绝对路径、去掉 . 与 ..；不解析符号链接。
normalize_path() {
    local path=$1
    case $path in
        \~) path=$HOME ;;
        \~/*) path=$HOME/${path#\~/} ;;
    esac
    case $path in
        /*) ;;
        *) path=$PWD/$path ;;
    esac

    local -a parts out
    local part count=0 i result=""
    IFS='/' read -r -a parts <<< "$path"
    out=()
    for part in "${parts[@]}"; do
        if [[ -z $part || $part == "." ]]; then
            continue
        fi
        if [[ $part == ".." ]]; then
            if ((count > 0)); then
                count=$((count - 1))
                unset "out[$count]"
            fi
            continue
        fi
        out[count]=$part
        count=$((count + 1))
    done
    for ((i = 0; i < count; i++)); do
        result=${result}/${out[$i]}
    done
    if [[ -z $result ]]; then
        result=/
    fi
    printf '%s\n' "$result"
}

escape_for_json() {
    local value=$1
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    printf '%s' "$value"
}

escape_for_double_quotes() {
    local value=$1
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    value=${value//\$/\\$}
    value=${value//\`/\\\`}
    printf '%s' "$value"
}

# 路径的实际位置：最长的已存在部分解析符号链接，还不存在的部分原样接上。
physical_path() {
    local existing=$1 rest="" real
    while [[ ! -d $existing && $existing != / ]]; do
        rest=/${existing##*/}$rest
        existing=${existing%/*}
        existing=${existing:-/}
    done
    real=$(cd -P "$existing" && pwd -P) || return 1
    real=${real%/}$rest
    printf '%s\n' "${real:-/}"
}

is_wsl() {
    if [[ ${WSL_DISTRO_NAME+x} == x ]]; then
        return 0
    fi
    grep -qi microsoft /proc/sys/kernel/osrelease 2>/dev/null
}

# WSL 里安装目录不能在 Windows 盘上，从源码编译时仓库也不能。准备期间路径的指向可能改变，所以开始前、替换前各查一次。
refuse_windows_drive() {
    local path physical_prefix
    is_wsl || return 0
    physical_prefix=$(physical_path "$prefix") || fail "无法确认安装目录 $prefix 的实际位置" "cannot determine the real location of the install directory $prefix"
    for path in "$physical_prefix" ${source_dir:+"$source_dir"}; do
        case $path in
            /mnt | /mnt/*) fail "${path} 在 /mnt/ 下，Windows 挂载盘的权限和套接字行为不符合要求；请放在 Linux 文件系统里" \
                "${path} is under /mnt/; permissions and sockets on mounted Windows drives do not behave as required. Use the Linux file system" ;;
        esac
    done
}

run_step() {
    local zh=$1 en=$2 status
    shift 2
    printf '== %s\n' "$(t "$zh" "$en")"
    if "$@"; then
        status=0
    else
        status=$?
    fi
    if ((status != 0)); then
        fail "${zh}（退出码 ${status}）" "${en} (exit code ${status})"
    fi
}

stage=""
cleanup() {
    if [[ -n $stage ]]; then
        rm -rf "$stage"
    fi
}
install_clean_exit=
trap 'rc=$?; cleanup; if (( rc == 0 )) && [[ -z $install_clean_exit ]]; then rc=1; fi; exit "$rc"' EXIT

prefix=""
prefix_set=0
skill_dir=""
from_source=0
cargo_target_dir=""

while (($# > 0)); do
    case $1 in
        --prefix)
            if (($# < 2)); then fail "--prefix 缺少目录参数" "--prefix needs a directory"; fi
            prefix=$2
            prefix_set=1
            shift 2
            ;;
        --prefix=*)
            prefix=${1#"--prefix="}
            prefix_set=1
            shift
            ;;
        --skill-dir)
            if (($# < 2)); then fail "--skill-dir 缺少目录参数" "--skill-dir needs a directory"; fi
            skill_dir=$2
            shift 2
            ;;
        --skill-dir=*)
            skill_dir=${1#"--skill-dir="}
            shift
            ;;
        --from-source)
            from_source=1
            shift
            ;;
        --cargo-target-dir)
            if (($# < 2)); then fail "--cargo-target-dir 缺少目录参数" "--cargo-target-dir needs a directory"; fi
            cargo_target_dir=$2
            shift 2
            ;;
        --cargo-target-dir=*)
            cargo_target_dir=${1#"--cargo-target-dir="}
            shift
            ;;
        --help|-h)
            show_help
            install_clean_exit=1
            exit 0
            ;;
        *)
            fail "未知参数：${1}（用 --help 查看用法）" "unknown option: ${1} (see --help)"
            ;;
    esac
done

# 经管道运行时没有脚本文件，也就没有仓库目录。
repo_dir=""
script_path=${BASH_SOURCE[0]:-}
if [[ -n $script_path && -f $script_path ]]; then
    repo_dir=$(cd -P "$(dirname "$script_path")" && pwd)
fi
source_dir=""
if ((from_source)); then
    if [[ ! -f $repo_dir/broker-rs/Cargo.toml ]]; then
        fail "--from-source 需要用克隆下来的仓库里的 install.sh" "--from-source needs the install.sh inside a clone of the repository"
    fi
    source_dir=$repo_dir
elif [[ -n $cargo_target_dir ]]; then
    fail "--cargo-target-dir 只能和 --from-source 一起用" "--cargo-target-dir only works with --from-source"
fi

if ((prefix_set == 0)); then
    if [[ -z ${HOME:-} ]]; then
        fail "HOME 未设置，无法用默认安装目录；请显式给出 --prefix" "HOME is not set, so the default install directory cannot be used; pass --prefix"
    fi
    prefix=$HOME/.cxb
elif [[ -z $prefix ]]; then
    fail "--prefix 不能为空" "--prefix must not be empty"
fi
prefix=$(normalize_path "$prefix")
# 安装会整体替换前缀里的 scripts、prompts、skill，并写入 bin 里的命令，所以只装进 cxb 专用目录：
# 有安装标记、不存在或为空的前缀可以安装；没有标记、只含这四个子目录且装着 cxb 的前缀是加标记以前的旧安装，也可以；
# 其余一律拒绝，不删除任何内容。Finder 留下的 .DS_Store（普通文件）不算外来条目。开始前查一次，替换前再查一次。
install_marker=.cxb-install

legacy_foreign() {
    local relative=$1
    fail "安装目录 $prefix 像是旧版 cxb 安装，但 ${relative} 不属于 cxb；为避免误删已停止，请移走该条目或改用 cxb 专用目录" \
        "the install directory $prefix looks like an older cxb install, but ${relative} does not belong to cxb. Stopped to avoid deleting it; move it away or use a directory just for cxb"
}

require_listable() {
    local dir=$1
    if [[ ! -r $dir || ! -x $dir ]]; then
        fail "无法列出安装目录 ${dir} 的内容（需要读取与进入权限）；为避免误删已停止安装" \
            "cannot list the install directory ${dir} (read and enter permissions are needed). Stopped to avoid deleting anything by mistake"
    fi
}

check_legacy_scripts() {
    local dir=$prefix/scripts entry name restore
    local -a items
    [[ -e $dir || -L $dir ]] || return 0
    [[ -L $dir ]] && legacy_foreign scripts
    [[ -d $dir ]] || legacy_foreign scripts
    require_listable "$dir"
    restore=$(shopt -p nullglob dotglob || true)
    shopt -s nullglob dotglob
    items=("$dir"/*)
    eval "$restore"
    for entry in ${items[@]+"${items[@]}"}; do
        name=${entry##*/}
        [[ -L $entry ]] && legacy_foreign "scripts/$name"
        case $name in
            .DS_Store)
                [[ -f $entry ]] || legacy_foreign "scripts/$name"
                ;;
            cxb.js|cxb-broker)
                [[ -f $entry ]] || legacy_foreign "scripts/$name"
                ;;
            *) legacy_foreign "scripts/$name" ;;
        esac
    done
}

check_legacy_prompts() {
    local dir=$prefix/prompts entry name restore
    local -a items
    [[ -e $dir || -L $dir ]] || return 0
    [[ -L $dir ]] && legacy_foreign prompts
    [[ -d $dir ]] || legacy_foreign prompts
    require_listable "$dir"
    restore=$(shopt -p nullglob dotglob || true)
    shopt -s nullglob dotglob
    items=("$dir"/*)
    eval "$restore"
    for entry in ${items[@]+"${items[@]}"}; do
        name=${entry##*/}
        [[ -L $entry ]] && legacy_foreign "prompts/$name"
        case $name in
            .DS_Store)
                [[ -f $entry ]] || legacy_foreign "prompts/$name"
                ;;
            # 只认历史上随 cxb 发布过的内置模板；用户自己放的其他 .md 不能随目录一起删掉。
            adversarial-review.md|collab.md|plan-review.md)
                [[ -f $entry ]] || legacy_foreign "prompts/$name"
                ;;
            *) legacy_foreign "prompts/$name" ;;
        esac
    done
}

check_legacy_skill() {
    local dir=$prefix/skill entry name inner_entry inner_name restore
    local -a items inner_items
    [[ -e $dir || -L $dir ]] || return 0
    [[ -L $dir ]] && legacy_foreign skill
    [[ -d $dir ]] || legacy_foreign skill
    require_listable "$dir"
    restore=$(shopt -p nullglob dotglob || true)
    shopt -s nullglob dotglob
    items=("$dir"/*)
    eval "$restore"
    for entry in ${items[@]+"${items[@]}"}; do
        name=${entry##*/}
        [[ -L $entry ]] && legacy_foreign "skill/$name"
        case $name in
            .DS_Store)
                [[ -f $entry ]] || legacy_foreign "skill/$name"
                ;;
            cxb)
                [[ -d $entry ]] || legacy_foreign "skill/$name"
                require_listable "$entry"
                restore=$(shopt -p nullglob dotglob || true)
                shopt -s nullglob dotglob
                inner_items=("$entry"/*)
                eval "$restore"
                for inner_entry in ${inner_items[@]+"${inner_items[@]}"}; do
                    inner_name=${inner_entry##*/}
                    [[ -L $inner_entry ]] && legacy_foreign "skill/cxb/$inner_name"
                    case $inner_name in
                        .DS_Store)
                            [[ -f $inner_entry ]] || legacy_foreign "skill/cxb/$inner_name"
                            ;;
                        SKILL.md|LICENSE.txt)
                            [[ -f $inner_entry ]] || legacy_foreign "skill/cxb/$inner_name"
                            ;;
                        *) legacy_foreign "skill/cxb/$inner_name" ;;
                    esac
                done
                ;;
            *) legacy_foreign "skill/$name" ;;
        esac
    done
}

check_legacy_bin() {
    local dir=$prefix/bin entry name restore
    local -a items
    [[ -e $dir || -L $dir ]] || return 0
    [[ -L $dir ]] && legacy_foreign bin
    [[ -d $dir ]] || legacy_foreign bin
    require_listable "$dir"
    restore=$(shopt -p nullglob dotglob || true)
    shopt -s nullglob dotglob
    items=("$dir"/*)
    eval "$restore"
    for entry in ${items[@]+"${items[@]}"}; do
        name=${entry##*/}
        [[ -L $entry ]] && legacy_foreign "bin/$name"
        case $name in
            .DS_Store)
                [[ -f $entry ]] || legacy_foreign "bin/$name"
                ;;
            cxb)
                [[ -f $entry ]] || legacy_foreign "bin/$name"
                ;;
            *) legacy_foreign "bin/$name" ;;
        esac
    done
}

check_install_prefix() {
    local restore entry name
    local -a entries
    if [[ -e $prefix && ! -d $prefix ]]; then
        fail "安装目录已存在且不是目录：$prefix" "the install directory exists but is not a directory: $prefix"
    fi
    [[ -d $prefix ]] || return 0
    [[ -f $prefix/$install_marker ]] && return 0
    require_listable "$prefix"
    restore=$(shopt -p nullglob dotglob || true)
    shopt -s nullglob dotglob
    entries=("$prefix"/*)
    eval "$restore"
    local foreign=0 owned=0
    # bash 3.2 在 set -u 下展开空数组会报 unbound variable，空目录时 entries 为空。
    for entry in ${entries[@]+"${entries[@]}"}; do
        name=${entry##*/}
        [[ -L $entry ]] && legacy_foreign "$name"
        case $name in
            .DS_Store) [[ -f $entry ]] || foreign=1 ;;
            scripts|prompts|skill|bin) owned=1 ;;
            *) foreign=1 ;;
        esac
    done
    (( foreign == 0 && owned == 0 )) && return 0
    if (( foreign == 0 )) && [[ -f $prefix/scripts/cxb.js && -f $prefix/scripts/cxb-broker && -f $prefix/skill/cxb/SKILL.md ]]; then
        check_legacy_scripts
        check_legacy_prompts
        check_legacy_skill
        check_legacy_bin
        return 0
    fi
    fail "安装目录 $prefix 已存在、非空且没有 cxb 安装标记（${install_marker}）；安装会替换其中的 scripts、prompts、skill 和 bin 里的命令，为避免误删，请改用 cxb 专用目录（默认 ~/.cxb）或空目录" \
        "the install directory $prefix exists, is not empty and has no cxb install marker (${install_marker}). Installing replaces scripts, prompts, skill and the command in bin; to avoid deleting anything by mistake, use a directory just for cxb (default ~/.cxb) or an empty one"
}
if [[ $prefix == / ]]; then
    fail "安装目录不能是文件系统根目录" "the install directory must not be the file system root"
fi
check_install_prefix
if [[ -n $skill_dir ]]; then
    skill_dir=$(normalize_path "$skill_dir")
fi

version=$release_version
if [[ -z $version && -n $repo_dir && -f $repo_dir/package.json ]]; then
    version=$(sed -n 's/^  "version": "\(.*\)",$/\1/p' "$repo_dir/package.json")
fi
if [[ -z $version ]]; then
    fail "无法确定要安装的版本；请从 https://github.com/Dugumo2/codex-bridge/releases/latest 重新下载 install.sh" \
        "cannot determine which version to install; download install.sh again from https://github.com/Dugumo2/codex-bridge/releases/latest"
fi

system=$(uname -s)
case $system in
    Darwin)
        ;;
    Linux)
        refuse_windows_drive
        ;;
    *)
        fail "不支持的操作系统：${system}；请使用 macOS 或 Linux，Windows 请运行 install.ps1" \
            "unsupported operating system: ${system}; use macOS or Linux, or run install.ps1 on Windows"
        ;;
esac

missing=""
if ((from_source)); then
    required="bun codex cargo"
else
    required="bun codex curl tar"
fi
for cmd in $required; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        if [[ -n $missing ]]; then
            missing="${missing}$(t '、' ', ')${cmd}"
        else
            missing=$cmd
        fi
    fi
done
if [[ -n $missing ]]; then
    if [[ $system == Linux ]]; then
        codex_hint=$(t 'codex：npm install -g @openai/codex 或 GitHub Release 的 musl 版；用 nvm 时请在登录 shell 里运行' \
            'codex: npm install -g @openai/codex, or the musl build from its GitHub Releases; with nvm, run this in a login shell')
    else
        codex_hint=$(t 'codex：npm install -g @openai/codex' 'codex: npm install -g @openai/codex')
    fi
    cargo_hint=""
    if ((from_source)); then
        cargo_hint=$(t '；cargo：https://rustup.rs/' '; cargo: https://rustup.rs/')
    fi
    fail "缺少 ${missing}（bun：https://bun.sh/；${codex_hint}${cargo_hint}）" "missing ${missing} (bun: https://bun.sh/; ${codex_hint}${cargo_hint})"
fi

if [[ $system == Linux ]] && is_wsl; then
    codex_path=$(command -v codex)
    # 不引入 realpath/readlink 作为新工具依赖；bun 已是安装依赖，用它取最终路径。
    codex_real=$(bun -e 'import { realpathSync } from "node:fs"; try { console.log(realpathSync(process.argv[1])); } catch { console.log(process.argv[1]); }' "$codex_path")
    case $codex_real in
        /mnt/*) fail "codex 位于 ${codex_real}：这是 Windows 侧的 Codex，WSL 2 里请安装 Linux 版" \
            "codex is at ${codex_real}, which is the Windows version; install the Linux version inside WSL 2" ;;
    esac
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/cxb-install.XXXXXX")

# 两种来源都先在临时目录里备齐 scripts、prompts、skill，全部成功后才动安装目录。
stage_from_source() {
    if [[ -z $cargo_target_dir ]]; then
        cargo_target_dir=${CARGO_TARGET_DIR:-$repo_dir/broker-rs/target}
    fi
    case $cargo_target_dir in
        /*) cargo_target_dir=$(normalize_path "$cargo_target_dir") ;;
        *) cargo_target_dir=$(normalize_path "$repo_dir/$cargo_target_dir") ;;
    esac
    cd "$repo_dir"
    run_step "安装依赖" "Installing dependencies" bun install --frozen-lockfile
    export CARGO_TARGET_DIR="$cargo_target_dir"
    run_step "构建 cxb-broker 正式版" "Building the cxb-broker release" cargo build --release --manifest-path "$repo_dir/broker-rs/Cargo.toml"
    if [[ ! -f $cargo_target_dir/release/cxb-broker ]]; then
        fail "cargo 构建完成但未找到 $cargo_target_dir/release/cxb-broker" "cargo finished, but $cargo_target_dir/release/cxb-broker was not found"
    fi
    mkdir -p "$stage/scripts" "$stage/skill"
    run_step "打包 CLI" "Bundling the CLI" bun build "$repo_dir/src/cxb/main.ts" --target bun --outfile "$stage/scripts/cxb.js"
    install -m 755 "$cargo_target_dir/release/cxb-broker" "$stage/scripts/cxb-broker"
    cp -R "$repo_dir/src/prompts" "$stage/prompts"
    cp -R "$repo_dir/plugin/skills/cxb" "$stage/skill/cxb"
    cp "$repo_dir/plugin/SKILL.zh-CN.md" "$stage/skill/cxb/SKILL.zh-CN.md"
    cp "$repo_dir/LICENSE" "$stage/skill/cxb/LICENSE.txt"
}

stage_from_release() {
    local machine asset url expected actual
    machine=$(uname -m)
    case $system/$machine in
        Darwin/arm64) asset=cxb-macos-arm64.tar.gz ;;
        Darwin/x86_64) asset=cxb-macos-x64.tar.gz ;;
        Linux/x86_64) asset=cxb-linux-x64.tar.gz ;;
        Linux/aarch64 | Linux/arm64) asset=cxb-linux-arm64.tar.gz ;;
        *) fail "没有 ${system} ${machine} 的安装包；可以克隆仓库后用 ./install.sh --from-source 编译" \
            "there is no package for ${system} ${machine}; you can clone the repository and build with ./install.sh --from-source" ;;
    esac
    url=$release_base/download/v$version
    printf '== %s\n' "$(t "下载 cxb ${version}（${asset}）" "Downloading cxb ${version} (${asset})")"
    curl -fsSL --retry 2 -o "$stage/SHA256SUMS" "$url/SHA256SUMS" || fail "下载失败：$url/SHA256SUMS" "download failed: $url/SHA256SUMS"
    curl -fSL --retry 2 --progress-bar -o "$stage/$asset" "$url/$asset" || fail "下载失败：$url/$asset" "download failed: $url/$asset"
    expected=$(awk -v name="$asset" '$2 == name { print $1 }' "$stage/SHA256SUMS")
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$stage/$asset")
    else
        actual=$(shasum -a 256 "$stage/$asset")
    fi
    if [[ -z $expected || ${actual%% *} != "$expected" ]]; then
        fail "${asset} 的校验和不对，下载可能不完整；没有改动现有安装，请重试" \
            "the checksum of ${asset} does not match; the download may be incomplete. The current install was not changed; try again"
    fi
    tar -xzf "$stage/$asset" -C "$stage" || fail "解压 ${asset} 失败" "extracting ${asset} failed"
}

if ((from_source)); then
    install_source=source
    stage_from_source
else
    install_source=release
    stage_from_release
fi

# 只清理本安装自己的子目录，Prefix 里其他内容不动；首次安装先写标记，中途失败后重装仍认得这是 cxb 专用目录。
check_install_prefix
if [[ $system == Linux ]]; then
    refuse_windows_drive
fi
# 准备期间可能又有任务开始，动文件前请空闲的 broker 退出；有任务在跑就停在这里。
if [[ -f $prefix/$install_marker || -f $prefix/scripts/cxb.js ]]; then
    bun "$stage/scripts/cxb.js" update --prepare || exit $?
fi

skill_json=null
if [[ -n $skill_dir ]]; then
    skill_json="\"$(escape_for_json "$skill_dir")\""
fi
# 标记里的内容供 cxb update、cxb uninstall 使用。
write_marker() {
    printf '{\n  "version": "%s",\n  "source": "%s",\n  "skillDir": %s\n}\n' "$version" "$install_source" "$skill_json" > "$prefix/$install_marker"
}
mkdir -p "$prefix"
if [[ ! -f $prefix/$install_marker ]]; then
    write_marker
fi
# 先全部拷到安装目录里再切换：磁盘写满时停在拷贝这一步，原来的安装还能用。
incoming=$prefix/.cxb-new
rm -rf "$incoming"
mkdir "$incoming"
if ! cp -R "$stage/scripts" "$stage/prompts" "$stage/skill" "$incoming/"; then
    rm -rf "$incoming"
    fail "无法写入 ${prefix}；没有改动现有安装" "cannot write to ${prefix}; the current install was not changed"
fi
for sub in scripts prompts skill; do
    rm -rf "${prefix:?}/$sub"
    mv "$incoming/$sub" "$prefix/$sub"
done
rmdir "$incoming"
write_marker
scripts=$prefix/scripts

bin=$prefix/bin
mkdir -p "$bin"
entry=$scripts/cxb.js
escaped_entry=$(escape_for_double_quotes "$entry")
wrapper_tmp=$bin/.cxb.tmp.$$
cat > "$wrapper_tmp" <<EOF
#!/usr/bin/env bash
exec bun "$escaped_entry" "\$@"
EOF
chmod 755 "$wrapper_tmp"
mv -f "$wrapper_tmp" "$bin/cxb"

if [[ -n $skill_dir ]]; then
    skill_target=$skill_dir/cxb
    mkdir -p "$skill_target"
    if [[ $lang == zh ]]; then
        cp "$prefix/skill/cxb/SKILL.zh-CN.md" "$skill_target/SKILL.md"
    else
        cp "$prefix/skill/cxb/SKILL.md" "$skill_target/SKILL.md"
    fi
    cp "$prefix/skill/cxb/LICENSE.txt" "$skill_target/LICENSE.txt"
    printf '%s%s/SKILL.md\n' "$(t '已注册技能：' 'Skill registered: ')" "$skill_target"
fi

# 用安装包内的绝对路径验证，不依赖 PATH，也不受开发用的 broker 覆盖变量影响。
unset CXB_BROKER_BIN
run_step "检查版本" "Checking the version" "$bin/cxb" --version
printf '== %s\n' "$(t '环境诊断（只有 FAIL 视为安装失败）' 'Checking the environment (only FAIL means the installation failed)')"
if "$bin/cxb" doctor; then
    :
else
    status=$?
    fail "cxb doctor 报告 FAIL，见上方输出（退出码 ${status}）" "cxb doctor reported FAIL; see the output above (exit code ${status})"
fi

printf '\n%s%s\n' "$(t '安装完成：' 'Installed: ')" "$prefix"
printf '%s\n' "$(t '把 cxb 加入当前 shell 的 PATH（需要时手动执行）：' 'To add cxb to PATH in the current shell, run one of these if needed:')"
escaped_bin=$(escape_for_double_quotes "$bin")
# PATH 是要打印给用户执行的命令文本，不能在安装脚本里展开。
# shellcheck disable=SC2016
printf '  export PATH="%s:$PATH"\n' "$escaped_bin"
printf '  fish_add_path "%s"\n' "$escaped_bin"
install_clean_exit=1
exit 0
}
