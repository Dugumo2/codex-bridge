// 测试进程与它拉起的命令行一律用中文；LC_ALL 优先级更高，先去掉。
delete process.env.LC_ALL;
process.env.LC_MESSAGES = "zh_CN.UTF-8";
