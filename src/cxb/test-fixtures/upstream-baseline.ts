import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";

/**
 * 固定基线早于 Unix 套接字移植；只在导出副本中替换连接地址计算，不改基线的命令行为与输出。
 * 替换逻辑必须与现行 workspace.ts 的 Unix 路径逐字节一致，否则基线 CLI 找不到同一 broker。
 */
function patchUnixWorkspace(dir: string): void {
  const file = join(dir, "src/cxb/workspace.ts");
  const source = readFileSync(file, "utf8");
  const marker = "export const resolveWorkspace: ResolveWorkspace = (dir, env = process.env) => {";
  if (!source.includes(marker)) throw new Error("冻结 CLI 工作区入口不匹配");
  const helper = `/** 与现行实现一致的 Unix broker 套接字路径；只用于固定基线副本。 */
function unixBaselineBrokerSocketPath(dataRoot: string, key: string): string {
  const direct = join(dataRoot, "run", \`\${key}.sock\`);
  if (Buffer.byteLength(direct, "utf8") < 104) return direct;
  const uid = process.getuid!();
  const directory = join("/tmp", \`cxb-\${uid}\`);
  let stats: ReturnType<typeof lstatSync> | null = null;
  try { stats = lstatSync(directory); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
      throw new CxbError("LOCAL_ERROR", \`无法检查 Unix 套接字回退目录：\${directory}\`, { cause: error });
    }
  }
  if (stats && (!stats.isDirectory() || stats.uid !== uid || (stats.mode & 0o777) !== 0o700)) {
    throw new CxbError("LOCAL_ERROR", \`Unix 套接字回退目录不安全：\${directory}（必须归当前用户所有且权限为 0700）\`);
  }
  const rootHash = createHash("sha256").update(dataRoot, "utf8").digest("hex").slice(0, 8);
  return join(directory, \`\${rootHash}-\${key}.sock\`);
}

`;
  const originalLines = `  const pipePath = \`\\\\\\\\.\\\\pipe\\\\cxb-\${key}\`;
  return { dir: absolute, root, key, dataRoot, workspaceDir: join(dataRoot, "workspaces", key), pipePath, endpoint: \`pipe:\${pipePath}\` };`;
  const patchedLines = `  const pipePath = unixBaselineBrokerSocketPath(dataRoot, key);
  return { dir: absolute, root, key, dataRoot, workspaceDir: join(dataRoot, "workspaces", key), pipePath, endpoint: \`unix:\${pipePath}\` };`;
  if (!source.includes(originalLines)) throw new Error("冻结 CLI 管道地址片段不匹配");
  writeFileSync(file, source.replace(marker, helper + marker).replace(originalLines, patchedLines), "utf8");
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
    return { main: join(dir, "src/cxb/main.ts"), dispose };
  } catch (error) { dispose(); throw error; }
}
