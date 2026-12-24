import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";

/**
 * 固定基线早于 Unix 套接字移植；只在导出副本中替换连接地址计算，不改基线的命令行为与输出。
 * 替换后直接调用现行 workspace.ts 的 Unix 路径算法，不另抄一份，基线 CLI 与现行 CLI 总是连同一个 broker。
 */
function patchUnixWorkspace(dir: string): void {
  const file = join(dir, "src/cxb/workspace.ts");
  const source = readFileSync(file, "utf8");
  const marker = "export const resolveWorkspace: ResolveWorkspace = (dir, env = process.env) => {";
  if (!source.includes(marker)) throw new Error("冻结 CLI 工作区入口不匹配");
  const current = resolve(import.meta.dir, "../workspace.ts");
  const helper = `import { unixBrokerSocketPath as currentUnixBrokerSocketPath } from ${JSON.stringify(current)};

/** 直接调用现行 workspace.ts 的 Unix 套接字路径算法；只用于固定基线副本。 */
function unixBaselineBrokerSocketPath(dataRoot: string, key: string): string {
  try { return currentUnixBrokerSocketPath(dataRoot, key); }
  catch (error) {
    // 现行模块的 CxbError 与基线的不是同一个类；换成基线自己的，基线的错误输出与退出码不变。
    if (error instanceof Error && "code" in error) {
      throw new CxbError((error as unknown as CxbError).code, error.message, { cause: error });
    }
    throw error;
  }
}

`;
  const originalLines = `  const pipePath = \`\\\\\\\\.\\\\pipe\\\\cxb-\${key}\`;
  return { dir: absolute, root, key, dataRoot, workspaceDir: join(dataRoot, "workspaces", key), pipePath, endpoint: \`pipe:\${pipePath}\` };`;
  const patchedLines = `  const pipePath = unixBaselineBrokerSocketPath(dataRoot, key);
  return { dir: absolute, root, key, dataRoot, workspaceDir: join(dataRoot, "workspaces", key), pipePath, endpoint: \`unix:\${pipePath}\` };`;
  if (!source.includes(originalLines)) throw new Error("冻结 CLI 管道地址片段不匹配");
  writeFileSync(file, source.replace(marker, helper + marker).replace(originalLines, patchedLines), "utf8");
}

/** 基线只认识中文事件名；读日志时用现行的代号表换回去，基线自己的筛选与显示规则不变。 */
function patchEventNames(dir: string): void {
  const file = join(dir, "src/cxb/ledger.ts");
  const source = readFileSync(file, "utf8");
  const split = 'const [ts, run, event, ...rest] = line.split(" ");';
  if (!source.includes(split)) throw new Error("冻结 CLI 日志解析片段不匹配");
  writeFileSync(file, `import { eventLabel } from ${JSON.stringify(resolve(import.meta.dir, "../log-events.ts"))};\n`
    + source.replace(split, 'const [ts, run, code, ...rest] = line.split(" ");\n    const event = code && eventLabel(code);'), "utf8");
}

/** 从固定提交导出只读 CLI，不依赖主工作树当前处于哪个版本。 */
export function upstreamBaselineCli() {
  const parent = resolve(tmpdir());
  const dir = mkdtempSync(join(parent, "cxb-baseline-"));
  const dispose = () => {
    const target = resolve(dir);
    if (!target.startsWith(parent + sep)) throw new Error("基线临时目录不在允许清理范围");
    rmSync(target, { recursive: true, force: true });
  };
  try {
    const archive = spawnSync("git", ["archive", "--format=tar", "--output", join(dir, "source.tar"), "bd14e6e", "src", "package.json"],
      { cwd: resolve(import.meta.dir, "../../.."), timeout: 30_000, windowsHide: true, encoding: "utf8" });
    if (archive.status !== 0) throw new Error(`导出冻结 CLI 失败：${archive.stderr || archive.error?.message}`);
    // 使用相对文件名，兼容把 Windows 盘符误当远端主机的 Git tar。
    const extract = spawnSync("tar", ["-xf", "source.tar", "-C", "."], { cwd: dir, timeout: 30_000, windowsHide: true, encoding: "utf8" });
    if (extract.status !== 0) throw new Error(`解包冻结 CLI 失败：${extract.stderr || extract.error?.message}`);
    if (process.platform !== "win32") patchUnixWorkspace(dir);
    patchEventNames(dir);
    return { main: join(dir, "src/cxb/main.ts"), dispose };
  } catch (error) { dispose(); throw error; }
}
