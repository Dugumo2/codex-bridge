// 主动推送黑盒测试的假信箱：记录每个连接收到的全部字节。
import { randomUUID } from "node:crypto";
import { unlinkSync } from "node:fs";
import net from "node:net";
import { join } from "node:path";

export class FakeInboxConnection {
  private readonly chunks: Buffer[] = [];
  ended = false;

  constructor(socket: net.Socket) {
    socket.on("data", (chunk: Buffer) => this.chunks.push(Buffer.from(chunk)));
    socket.on("end", () => { this.ended = true; });
    socket.on("close", () => { this.ended = true; });
  }

  get bytes(): Buffer {
    return Buffer.concat(this.chunks);
  }

  get text(): string {
    return this.bytes.toString("utf8");
  }

  get lines(): string[] {
    return this.text.split("\n").filter((line) => line.length > 0);
  }
}

const unixSockets = new Set<string>();
let exitHookInstalled = false;

function unlinkSocket(endpoint: string): void {
  try { unlinkSync(endpoint); } catch { /* 套接字可能已由服务器清理 */ }
}

function cleanupSocketsAtExit(): void {
  for (const endpoint of unixSockets) unlinkSocket(endpoint);
}

function trackSocket(endpoint: string): void {
  if (process.platform === "win32") return;
  unixSockets.add(endpoint);
  if (!exitHookInstalled) {
    process.once("exit", cleanupSocketsAtExit);
    exitHookInstalled = true;
  }
}

function untrackSocket(endpoint: string): void {
  if (process.platform === "win32") return;
  unixSockets.delete(endpoint);
  unlinkSocket(endpoint);
}

export class FakeInboxServer {
  private constructor(
    readonly endpoint: string,
    private readonly server: net.Server,
    readonly connections: FakeInboxConnection[],
  ) {}

  static endpointFor(dir: string): string {
    const unique = `${process.pid}-${randomUUID()}`;
    if (process.platform === "win32") return `\\\\.\\pipe\\cxb-test-inbox-${unique}`;
    const name = `cxbi-${unique}.sock`;
    let endpoint = join(dir, name);
    if (Buffer.byteLength(endpoint) >= 104) endpoint = join("/tmp", name);
    if (Buffer.byteLength(endpoint) >= 104) throw new Error(`Unix 信箱地址过长：${endpoint}`);
    return endpoint;
  }

  static async listen(dir: string): Promise<FakeInboxServer> {
    return FakeInboxServer.listenAt(FakeInboxServer.endpointFor(dir));
  }

  static async listenAt(endpoint: string): Promise<FakeInboxServer> {
    const connections: FakeInboxConnection[] = [];
    const server = net.createServer((socket) => {
      connections.push(new FakeInboxConnection(socket));
    });
    trackSocket(endpoint);
    try {
      await new Promise<void>((resolve, reject) => {
        server.once("error", reject);
        server.listen(endpoint, () => {
          server.removeListener("error", reject);
          resolve();
        });
      });
    } catch (error) {
      server.close();
      untrackSocket(endpoint);
      throw error;
    }
    return new FakeInboxServer(endpoint, server, connections);
  }

  async close(): Promise<void> {
    await new Promise<void>((resolve) => {
      this.server.close(() => resolve());
      setTimeout(resolve, 1000);
    });
    untrackSocket(this.endpoint);
  }
}
