// 测试进程与它拉起的命令行一律用中文；LC_ALL 优先级更高，先去掉。
delete process.env.LC_ALL;
process.env.LC_MESSAGES = "zh_CN.UTF-8";

// 语言在第一次用到时定下；趁数据根指向不存在的目录时先定，不读开发者自己的 language 设置。
const home = process.env.CXB_HOME;
process.env.CXB_HOME = import.meta.path;
if ((await import("../i18n")).language() !== "zh") throw new Error("测试进程没有用中文");
if (home === undefined) delete process.env.CXB_HOME; else process.env.CXB_HOME = home;

export {};
