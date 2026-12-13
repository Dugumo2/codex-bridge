// 诊断程序替身：启动一个继承输出的后代（doctor-hang.ts，登记 PID 后不退出），等后代登记好 PID 再自己退出（最多 5 秒）。
// 与 doctor-orphan.ts 的区别：确保后代在本进程退出前已运行，用来证明经 diag-exec 时后代由 Job 回收，而不是来不及启动。
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";

const pidFile = process.argv[2]!;
// Unix 后代必须留在诊断进程组内；detached 会让它另成一组，无法验证 diag-exec 的整组回收。
spawn(process.execPath, [join(import.meta.dir, "doctor-hang.ts"), pidFile], { stdio: "inherit", detached: process.platform === "win32", windowsHide: true }).unref();
const deadline = Date.now() + 5000;
while (!existsSync(pidFile) && Date.now() < deadline) await Bun.sleep(20);
process.stdout.write("父程序退出\n");
process.exit(existsSync(pidFile) ? 0 : 3);
