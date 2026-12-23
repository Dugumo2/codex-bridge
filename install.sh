#!/usr/bin/env bash
# 在 macOS 或 Linux 上安装 cxb。
# 兼容 macOS 自带的 bash 3.2。

set -euo pipefail

fail() {
    printf '安装失败：%s\n' "$1" >&2
    exit 1
}

show_help() {
    cat <<'EOF'
用法：./install.sh [选项]

选项：
  --prefix <目录>           安装目录，默认 ~/.cxb
  --skill-dir <目录>        技能根目录；给出时安装 <目录>/cxb/SKILL.md
  --cargo-target-dir <目录> cargo 编译目录，默认 CARGO_TARGET_DIR 或 broker-rs/target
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

# WSL 里仓库和安装目录都不能在 Windows 盘上。构建期间路径的指向可能改变，所以构建前、替换前各查一次。
refuse_windows_drive() {
    local path physical_prefix
    is_wsl || return 0
    physical_prefix=$(physical_path "$prefix") || fail "无法确认安装目录 $prefix 的实际位置"
    for path in "$physical_prefix" "$repo_dir"; do
        case $path in
            /mnt | /mnt/*) fail "${path} 在 /mnt/ 下，Windows 挂载盘的权限和套接字行为不符合要求；请把仓库和安装目录都放在 Linux 文件系统里" ;;
        esac
    done
}

run_step() {
    local name=$1 status
    shift
    printf '== %s\n' "$name"
    if "$@"; then
        status=0
    else
        status=$?
    fi
    if ((status != 0)); then
        fail "${name}（退出码 ${status}）"
    fi
}

tmp_files=()
cleanup() {
    if ((${#tmp_files[@]} > 0)); then
        rm -f "${tmp_files[@]}"
    fi
}
install_clean_exit=
trap 'rc=$?; cleanup; if (( rc == 0 )) && [[ -z $install_clean_exit ]]; then rc=1; fi; exit "$rc"' EXIT

# 只取 frontmatter 的 name、description、sandbox（与 CLI 的模板解析口径一致：首行 ---，到下一个 --- 为止）。
template_row() {
    awk '
        function trim(value) {
            sub(/^[ \t\r]+/, "", value)
            sub(/[ \t\r]+$/, "", value)
            return value
        }
        NR == 1 {
            if (trim($0) == "---") in_frontmatter = 1
            next
        }
        in_frontmatter {
            if (trim($0) == "---") {
                in_frontmatter = 0
            } else {
                lower = tolower($0)
                colon = index($0, ":")
                value = colon ? substr($0, colon + 1) : ""
                if (lower ~ /^[ \t\r]*name[ \t\r]*:/) {
                    name = trim(value)
                    name_seen = 1
                } else if (lower ~ /^[ \t\r]*description[ \t\r]*:/) {
                    description = trim(value)
                } else if (lower ~ /^[ \t\r]*sandbox[ \t\r]*:/) {
                    sandbox = trim(value)
                }
            }
        }
        END {
            if (!name_seen) {
                count = split(FILENAME, pieces, "/")
                name = pieces[count]
                sub(/\.md$/, "", name)
            }
            gsub(/\|/, "\\|", description)
            if (sandbox == "") sandbox = "（按参数）"
            printf "| `%s` | %s | %s |\n", name, description, sandbox
        }
    ' "$1"
}

write_skill_md() {
    local prompts_dir=$1 out_path=$2 table_tmp skill_tmp prompt_file
    table_tmp=$(mktemp "${TMPDIR:-/tmp}/cxb-templates.XXXXXX")
    skill_tmp=$(mktemp "${TMPDIR:-/tmp}/cxb-skill.XXXXXX")
    tmp_files+=("$table_tmp" "$skill_tmp")

    {
        printf '| 模板 | 用途 | 建议沙箱 |\n'
        printf '|---|---|---|\n'
        for prompt_file in "$prompts_dir"/*.md; do
            if [[ -e $prompt_file ]]; then
                template_row "$prompt_file"
            fi
        done
    } > "$table_tmp"

    if ! grep -q '^<!-- TEMPLATES -->$' "$repo_dir/SKILL.md"; then
        fail "SKILL.md 缺少模板表占位 <!-- TEMPLATES -->"
    fi
    awk -v table="$table_tmp" '
        BEGIN {
            while ((getline row < table) > 0) rows = rows row "\n"
            close(table)
        }
        $0 == "<!-- TEMPLATES -->" { printf "%s", rows; next }
        { print $0 }
    ' "$repo_dir/SKILL.md" > "$skill_tmp"

    mkdir -p "$(dirname "$out_path")"
    cat "$skill_tmp" > "$out_path"
}

prefix=""
prefix_set=0
skill_dir=""
cargo_target_dir=""

while (($# > 0)); do
    case $1 in
        --prefix)
            if (($# < 2)); then fail "--prefix 缺少目录参数"; fi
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
            if (($# < 2)); then fail "--skill-dir 缺少目录参数"; fi
            skill_dir=$2
            shift 2
            ;;
        --skill-dir=*)
            skill_dir=${1#"--skill-dir="}
            shift
            ;;
        --cargo-target-dir)
            if (($# < 2)); then fail "--cargo-target-dir 缺少目录参数"; fi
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
            fail "未知参数：${1}（用 --help 查看用法）"
            ;;
    esac
done

script_path=${BASH_SOURCE[0]}
case $script_path in
    /*) ;;
    *) script_path=$PWD/$script_path ;;
esac
repo_dir=$(cd -P "$(dirname "$script_path")" && pwd)

if ((prefix_set == 0)); then
    if [[ -z ${HOME:-} ]]; then
        fail "HOME 未设置，无法用默认安装目录；请显式给出 --prefix"
    fi
    prefix=$HOME/.cxb
elif [[ -z $prefix ]]; then
    fail "--prefix 不能为空"
fi
prefix=$(normalize_path "$prefix")
# 安装会整体替换前缀里的 scripts、prompts、skill、bin，所以只装进 cxb 专用目录：
# 有安装标记、不存在或为空的前缀可以安装；没有标记、只含这四个子目录且装着 cxb 的前缀是加标记以前的旧安装，也可以；
# 其余一律拒绝，不删除任何内容。Finder 留下的 .DS_Store（普通文件）不算外来条目。构建前查一次，替换前再查一次。
install_marker=.cxb-install

legacy_foreign() {
    local relative=$1
    fail "安装目录 $prefix 像是旧版 cxb 安装，但 ${relative} 不属于 cxb；为避免误删已停止，请移走该条目或改用 cxb 专用目录"
}

require_listable() {
    local dir=$1
    if [[ ! -r $dir || ! -x $dir ]]; then
        fail "无法列出安装目录 ${dir} 的内容（需要读取与进入权限）；为避免误删已停止安装"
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
    local inner=$dir/cxb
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
    [[ -e $inner ]] || return 0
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
        fail "安装目录已存在且不是目录：$prefix"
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
    fail "安装目录 $prefix 已存在、非空且没有 cxb 安装标记（${install_marker}）；安装会整体替换其中的 scripts、prompts、skill、bin，为避免误删，请改用 cxb 专用目录（默认 ~/.cxb）或空目录"
}
if [[ $prefix == / ]]; then
    fail "安装目录不能是文件系统根目录"
fi
check_install_prefix
if [[ -n $skill_dir ]]; then
    skill_dir=$(normalize_path "$skill_dir")
fi

system=$(uname -s)
case $system in
    Darwin)
        ;;
    Linux)
        refuse_windows_drive
        ;;
    *)
        fail "不支持的操作系统：${system}；请使用 macOS 或 Linux，Windows 请运行 install.ps1"
        ;;
esac

missing=""
for cmd in bun codex cargo; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        if [[ -n $missing ]]; then
            missing="${missing}、${cmd}"
        else
            missing=$cmd
        fi
    fi
done
if [[ -n $missing ]]; then
    if [[ $system == Linux ]]; then
        codex_hint='codex：npm install -g @openai/codex 或 GitHub Release 的 musl 版；用 nvm 时请在登录 shell 里运行'
    else
        codex_hint='codex：npm install -g @openai/codex'
    fi
    fail "缺少 ${missing}（bun：https://bun.sh/；${codex_hint}；cargo：https://rustup.rs/）"
fi

if [[ $system == Linux ]] && is_wsl; then
    codex_path=$(command -v codex)
    # 不引入 realpath/readlink 作为新工具依赖；bun 已是安装依赖，用它取最终路径。
    codex_real=$(bun -e 'import { realpathSync } from "node:fs"; try { console.log(realpathSync(process.argv[1])); } catch { console.log(process.argv[1]); }' "$codex_path")
    case $codex_real in
        /mnt/*) fail "codex 位于 ${codex_real}：这是 Windows 侧的 Codex，WSL 2 里请安装 Linux 版" ;;
    esac
fi

if [[ -z $cargo_target_dir ]]; then
    if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
        cargo_target_dir=$CARGO_TARGET_DIR
    else
        cargo_target_dir=$repo_dir/broker-rs/target
    fi
fi
case $cargo_target_dir in
    /*) cargo_target_dir=$(normalize_path "$cargo_target_dir") ;;
    *) cargo_target_dir=$(normalize_path "$repo_dir/$cargo_target_dir") ;;
esac

cd "$repo_dir"

run_step "安装依赖" bun install --frozen-lockfile
export CARGO_TARGET_DIR="$cargo_target_dir"
run_step "构建 cxb-broker 正式版" cargo build --release --manifest-path "$repo_dir/broker-rs/Cargo.toml"

broker_source=$cargo_target_dir/release/cxb-broker
if [[ ! -f $broker_source ]]; then
    fail "cargo 构建完成但未找到 $broker_source"
fi

# 只清理本安装自己的子目录，Prefix 里其他内容不动；先写标记，中途失败后重装仍认得这是 cxb 专用目录。
check_install_prefix
if [[ $system == Linux ]]; then
    refuse_windows_drive
fi
mkdir -p "$prefix"
printf 'codex-bridge 安装目录标记：本目录的 scripts、prompts、skill、bin 由安装脚本整体替换。
' > "$prefix/$install_marker"
for sub in scripts prompts skill bin; do
    rm -rf "${prefix:?}/$sub"
done
scripts=$prefix/scripts
mkdir -p "$scripts"

run_step "打包 CLI" bun build "$repo_dir/src/cxb/main.ts" --target bun --outfile "$scripts/cxb.js"

broker_tmp=$scripts/.cxb-broker.tmp.$$
install -m 755 "$broker_source" "$broker_tmp"
mv -f "$broker_tmp" "$scripts/cxb-broker"

mkdir -p "$prefix/prompts"
cp -R "$repo_dir/src/prompts/." "$prefix/prompts/"

skill_out=$prefix/skill/cxb/SKILL.md
write_skill_md "$repo_dir/src/prompts" "$skill_out"
cp "$repo_dir/LICENSE" "$(dirname "$skill_out")/LICENSE.txt"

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
    for file in "$prefix/skill/cxb/"*; do
        cp "$file" "$skill_target/$(basename "$file")"
    done
    printf '已注册技能：%s/SKILL.md\n' "$skill_target"
fi

# 用安装包内的绝对路径验证，不依赖 PATH，也不受开发用的 broker 覆盖变量影响。
unset CXB_BROKER_BIN
run_step "检查版本" "$bin/cxb" --version
printf '== 环境诊断（只有 FAIL 视为安装失败）\n'
if "$bin/cxb" doctor; then
    :
else
    status=$?
    fail "cxb doctor 报告 FAIL，见上方输出（退出码 ${status}）"
fi

printf '\n安装完成：%s\n' "$prefix"
printf '把 cxb 加入当前 shell 的 PATH（需要时手动执行）：\n'
escaped_bin=$(escape_for_double_quotes "$bin")
# PATH 是要打印给用户执行的命令文本，不能在安装脚本里展开。
# shellcheck disable=SC2016
printf '  export PATH="%s:$PATH"\n' "$escaped_bin"
printf '  fish_add_path "%s"\n' "$escaped_bin"
install_clean_exit=1
