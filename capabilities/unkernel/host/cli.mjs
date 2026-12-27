#!/usr/bin/env node
// Grapheme `unkernel` external capability host.
//
// Modes:
//   --rpc                 Persistent NDJSON stdio worker used by `grapheme run` & `grapheme serve`
//   status                Print runtime/JSPI support, policy grants, and config
//   exec <cmd> [args...]  Boot Linux under policy grants, run command, exit with its code
//   shell                 Interactive Linux shell on the current terminal (default)
//   daemon [--bind ADDR]  Local loopback JSON-RPC HTTP bridge (requires `net.listen`)

import http from "node:http";
import path from "node:path";
import readline from "node:readline";
import {
  checkSupport,
  createKernel,
  defaultCacheDir,
  directBackend,
  fetchDistro,
  nodeFs,
  openDisk,
  policyBackend,
  serveWasiPrograms,
} from "./vendor/unkernel/dist/node.mjs";
import {
  buildPolicyMounts,
  buildPolicyNet,
  checkListenGrant,
  parseGrants,
  readMountContext,
} from "./policy.mjs";

const USAGE = `Usage: grapheme unkernel [project_dir] [command] [options]

Commands:
  shell                      Boot interactive Linux shell on this terminal (default)
  exec <cmd> [args...]       Run a command inside the policy-governed Linux VM
  status                     Show Node/JSPI support, active grants, and VM config
  daemon [--bind HOST:PORT]  Start a policy-gated loopback JSON-RPC server
  init <dir> [--template ID] Scaffold a project (templates: alpine, web-linux)

Options:
  --distro NAME|none|FILE    alpine (default), debian, none (base busybox), or image path
  --mem MiB                  Guest memory in MiB (default: config.memory_mib or 512)
  --cpus N                   Guest CPUs (default: config.cpus or 1)
  --user NAME                Guest user (default: config.user or distro default)
  --mount HOST:GUEST[:ro|rw] Mount a host directory (must match fs.read/fs.write grants)
  --data FILE                Attach persistent ext4 data disk
  --no-net                   Disable guest network even if http:/tcp: grants exist
  --no-jit                   Disable kwemu Wasm JIT (interpreter only)
  --wasi                     Enable host WASI execution for guest .wasm binaries
  --run "shell command"      Run a shell command non-interactively and exit
  --cwd GUESTDIR             Working directory inside the guest
  --timeout MS               Command timeout in ms (default: 30000)
  --help, -h                 Show this help
`;

function parseCliArgs(argv) {
  const opts = {
    mode: "shell",
    distro: undefined,
    memoryMiB: undefined,
    cpus: undefined,
    user: undefined,
    dataDisk: undefined,
    noNet: false,
    jit: undefined,
    wasi: undefined,
    cwd: undefined,
    timeoutMs: undefined,
    bind: "127.0.0.1:4199",
    mounts: [],
    runShell: undefined,
    execCmd: undefined,
    execArgs: [],
    help: false,
  };

  let i = 0;
  // Subcommand detection
  if (argv[i] === "--rpc") {
    opts.mode = "rpc";
    return opts;
  }
  if (argv[i] && !argv[i].startsWith("-")) {
    const sub = argv[i];
    if (sub === "shell" || sub === "status" || sub === "daemon" || sub === "exec") {
      opts.mode = sub;
      i += 1;
      if (sub === "exec") {
        // Consume flags before `--` or the command name.
        while (i < argv.length && argv[i].startsWith("-")) {
          if (argv[i] === "--") {
            i += 1;
            break;
          }
          i = consumeFlag(argv, i, opts);
        }
        if (i < argv.length) {
          opts.execCmd = argv[i];
          opts.execArgs = argv.slice(i + 1);
        }
        return opts;
      }
    }
  }

  while (i < argv.length) {
    const arg = argv[i];
    if (arg === "--") {
      if (!opts.execCmd && i + 1 < argv.length) {
        opts.mode = "exec";
        opts.execCmd = argv[i + 1];
        opts.execArgs = argv.slice(i + 2);
      }
      break;
    }
    if (arg.startsWith("-")) {
      i = consumeFlag(argv, i, opts);
    } else {
      throw new Error(`unexpected argument '${arg}' (run with --help for usage)`);
    }
  }

  if (opts.runShell !== undefined) {
    opts.mode = "exec";
    opts.execCmd = "sh";
    opts.execArgs = ["-c", opts.runShell];
  }
  return opts;
}

function consumeFlag(argv, i, opts) {
  const flag = argv[i];
  const needVal = () => {
    if (i + 1 >= argv.length) throw new Error(`${flag} requires a value`);
    return argv[i + 1];
  };
  switch (flag) {
    case "--help":
    case "-h":
      opts.help = true;
      return i + 1;
    case "--distro":
      opts.distro = needVal();
      return i + 2;
    case "--mem":
    case "--memory":
      opts.memoryMiB = Number(needVal());
      return i + 2;
    case "--cpus":
      opts.cpus = Number(needVal());
      return i + 2;
    case "--user":
      opts.user = needVal();
      return i + 2;
    case "--data":
      opts.dataDisk = needVal();
      return i + 2;
    case "--mount":
      opts.mounts.push(needVal());
      return i + 2;
    case "--no-net":
      opts.noNet = true;
      return i + 1;
    case "--no-jit":
      opts.jit = false;
      return i + 1;
    case "--wasi":
      opts.wasi = true;
      return i + 1;
    case "--run":
      opts.runShell = needVal();
      return i + 2;
    case "--cwd":
      opts.cwd = needVal();
      return i + 2;
    case "--timeout":
      opts.timeoutMs = Number(needVal());
      return i + 2;
    case "--bind":
    case "-b":
      opts.bind = needVal();
      return i + 2;
    default:
      throw new Error(`unknown flag '${flag}' (run with --help for usage)`);
  }
}

class ManagedVm {
  constructor(mountCtx, policy, cliOpts = {}) {
    this.mountCtx = mountCtx;
    this.policy = policy;
    this.cliOpts = cliOpts;
    this.vm = null;
    this.bootMeta = null;
    this.wasiServer = null;
    this.booting = null;
  }

  async ensureBooted(overrides = {}) {
    if (this.vm) return this.vm;
    if (this.booting) return this.booting;

    this.booting = (async () => {
      const support = await checkSupport();
      if (!support.ok) {
        throw new Error(`unkernel runtime unsupported: ${support.problems.join("; ")}`);
      }

      const cfg = this.mountCtx.config || {};
      const distroName =
        overrides.distro ?? this.cliOpts.distro ?? cfg.distro ?? "alpine";
      const memoryMiB = Number(
        overrides.memory_mib ??
          overrides.memoryMiB ??
          this.cliOpts.memoryMiB ??
          cfg.memory_mib ??
          512
      );
      const cpus = Number(
        overrides.cpus ?? this.cliOpts.cpus ?? cfg.cpus ?? 1
      );
      const jit =
        overrides.jit ?? this.cliOpts.jit ?? (cfg.jit !== undefined ? Boolean(cfg.jit) : true);
      const enableWasi =
        overrides.wasi ?? this.cliOpts.wasi ?? Boolean(cfg.wasi);
      const noNet =
        overrides.net === false || this.cliOpts.noNet || cfg.net === false;

      let distroArg;
      if (distroName && distroName !== "none") {
        if (distroName === "alpine" || distroName === "debian") {
          distroArg = await fetchDistro(distroName);
        } else {
          distroArg = path.isAbsolute(distroName)
            ? distroName
            : path.resolve(this.mountCtx.project_root, distroName);
        }
      }

      const mounts = buildPolicyMounts(
        this.mountCtx.project_root,
        cfg,
        this.policy,
        nodeFs,
        this.cliOpts.mounts || []
      );
      const net = buildPolicyNet(this.policy, {
        directBackend,
        policyBackend,
        noNet,
      });

      const disks = [];
      const dataDiskPath = this.cliOpts.dataDisk ?? cfg.data_disk;
      if (dataDiskPath) {
        const absDisk = path.isAbsolute(dataDiskPath)
          ? dataDiskPath
          : path.resolve(this.mountCtx.project_root, dataDiskPath);
        disks.push(await openDisk(absDisk));
      }

      const kernelOpts = {
        memoryMiB,
        cpus,
        jit,
        net,
        mounts,
      };
      if (distroArg !== undefined) kernelOpts.distro = distroArg;
      if (disks.length > 0) kernelOpts.disks = disks;

      const startedAt = Date.now();
      const vm = await createKernel(kernelOpts);
      if (enableWasi && vm.vsock) {
        this.wasiServer = serveWasiPrograms(vm.vsock);
      }

      this.vm = vm;
      this.bootMeta = {
        booted: true,
        distro: distroName || "none",
        memory_mib: memoryMiB,
        cpus: vm.stats?.().cpus ?? cpus,
        jit,
        net_enabled: net !== false,
        mounts: Object.keys(mounts),
        boot_ms: Date.now() - startedAt,
      };
      return vm;
    })();

    try {
      return await this.booting;
    } finally {
      this.booting = null;
    }
  }

  async exec(args = {}) {
    const cmd = String(args.cmd || "").trim();
    if (!cmd) throw new Error("unkernel.exec requires non-empty 'cmd'");
    const vm = await this.ensureBooted();
    const argv = Array.isArray(args.args) ? args.args.map(String) : [];
    const execOpts = {};
    if (args.cwd) execOpts.cwd = String(args.cwd);
    if (args.env && typeof args.env === "object") {
      execOpts.env = Object.fromEntries(
        Object.entries(args.env).map(([k, v]) => [k, String(v)])
      );
    }
    if (args.input !== undefined && args.input !== null) {
      execOpts.input = String(args.input);
    }
    const user = args.user ?? this.cliOpts.user ?? this.mountCtx.config?.user;
    if (user) execOpts.user = String(user);
    const timeout = args.timeout_ms ?? this.cliOpts.timeoutMs;
    if (timeout) execOpts.timeout = Number(timeout);

    const startedAt = Date.now();
    const res = await vm.exec(cmd, argv, execOpts);
    return {
      ok: res.exitCode === 0,
      exit_code: res.exitCode ?? (res.signal ? 128 : 1),
      signal: res.signal ?? null,
      stdout: typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout),
      stderr: typeof res.stderr === "string" ? res.stderr : new TextDecoder().decode(res.stderr),
      duration_ms: Date.now() - startedAt,
    };
  }

  async readFile(args = {}) {
    const guestPath = String(args.path || "").trim();
    if (!guestPath) throw new Error("unkernel.read_file requires 'path'");
    const vm = await this.ensureBooted();
    const execOpts = {};
    const user = args.user ?? this.cliOpts.user ?? this.mountCtx.config?.user;
    if (user) execOpts.user = String(user);
    const res = await vm.exec("cat", [guestPath], execOpts);
    if (res.exitCode !== 0) {
      const stderr = typeof res.stderr === "string" ? res.stderr : new TextDecoder().decode(res.stderr);
      throw new Error(`read_file '${guestPath}' failed (exit ${res.exitCode}): ${stderr.trim()}`);
    }
    const content = typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout);
    return {
      path: guestPath,
      bytes: Buffer.byteLength(content, "utf8"),
      content,
    };
  }

  async writeFile(args = {}) {
    const guestPath = String(args.path || "").trim();
    if (!guestPath) throw new Error("unkernel.write_file requires 'path'");
    const content = args.content !== undefined && args.content !== null ? String(args.content) : "";
    const vm = await this.ensureBooted();
    const execOpts = { input: content };
    const user = args.user ?? this.cliOpts.user ?? this.mountCtx.config?.user;
    if (user) execOpts.user = String(user);
    const res = await vm.exec("sh", ["-c", 'cat > "$1"', "_", guestPath], execOpts);
    if (res.exitCode !== 0) {
      const stderr = typeof res.stderr === "string" ? res.stderr : new TextDecoder().decode(res.stderr);
      throw new Error(`write_file '${guestPath}' failed (exit ${res.exitCode}): ${stderr.trim()}`);
    }
    return {
      ok: true,
      path: guestPath,
      bytes: Buffer.byteLength(content, "utf8"),
    };
  }

  async status() {
    const support = await checkSupport();
    return {
      node: process.version,
      support,
      cache_dir: defaultCacheDir(),
      project_root: this.mountCtx.project_root,
      grants: this.mountCtx.grants,
      config: this.mountCtx.config,
      vm: this.bootMeta || { booted: false },
    };
  }

  async stop() {
    if (this.wasiServer) {
      try {
        this.wasiServer.close?.();
      } catch {}
      this.wasiServer = null;
    }
    if (this.vm) {
      const vm = this.vm;
      this.vm = null;
      this.bootMeta = null;
      try {
        await vm.stop();
      } catch {}
    }
    return { ok: true, stopped: true };
  }

  async dispatch(op, args = {}) {
    switch (op) {
      case "boot":
        await this.ensureBooted(args);
        return this.bootMeta;
      case "exec":
        return this.exec(args);
      case "read_file":
        return this.readFile(args);
      case "write_file":
        return this.writeFile(args);
      case "status":
        return this.status();
      case "stop":
        return this.stop();
      default:
        throw new Error(`unknown unkernel capability op 'unkernel.${op}'`);
    }
  }
}

async function runRpcMode(manager) {
  const rl = readline.createInterface({
    input: process.stdin,
    crlfDelay: Infinity,
  });

  // Process requests sequentially so VM boot/ops stay serialized cleanly.
  for await (const rawLine of rl) {
    const line = rawLine.trim();
    if (!line) continue;
    let id = 0;
    try {
      const req = JSON.parse(line);
      id = req.id ?? 0;
      const op = String(req.op || "");
      const args = req.args && typeof req.args === "object" ? req.args : {};
      const data = await manager.dispatch(op, args);
      process.stdout.write(`${JSON.stringify({ id, ok: true, data, error: null })}\n`);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      process.stdout.write(`${JSON.stringify({ id, ok: false, data: null, error: message })}\n`);
    }
  }

  await manager.stop();
}

async function runShellMode(manager, opts) {
  const vm = await manager.ensureBooted();
  const isTty = Boolean(process.stdin.isTTY && process.stdout.isTTY);
  const cols = process.stdout.columns || 80;
  const rows = process.stdout.rows || 24;
  const spawnOpts = { cols, rows };
  if (opts.cwd) spawnOpts.cwd = opts.cwd;
  const user = opts.user ?? manager.mountCtx.config?.user;
  if (user) spawnOpts.user = user;

  const sh = await vm.spawn(undefined, undefined, spawnOpts);

  const writer = sh.output.pipeTo(
    new WritableStream({
      write(chunk) {
        process.stdout.write(chunk);
      },
    })
  );

  const onResize = () => {
    if (process.stdout.columns && process.stdout.rows) {
      sh.resize?.(process.stdout.columns, process.stdout.rows);
    }
  };
  if (isTty) {
    process.stdin.setRawMode(true);
    process.stdout.on("resize", onResize);
  }
  process.stdin.resume();

  const onData = (buf) => {
    // Ctrl-] (0x1d) exits cleanly like unkernel CLI
    if (isTty && buf.length === 1 && buf[0] === 0x1d) {
      sh.close?.();
      return;
    }
    sh.write(buf).catch(() => {});
  };
  process.stdin.on("data", onData);

  const ended = await sh.ended;
  process.stdin.off("data", onData);
  if (isTty) {
    process.stdout.off("resize", onResize);
    process.stdin.setRawMode(false);
  }
  process.stdin.pause();
  await writer.catch(() => {});
  await manager.stop();
  const code = ended && typeof ended.code === "number" ? ended.code : 0;
  process.exit(code);
}

async function runDaemonMode(manager, policy, bindAddr) {
  checkListenGrant(policy, bindAddr);
  const idx = bindAddr.lastIndexOf(":");
  const host = idx === -1 ? "127.0.0.1" : bindAddr.slice(0, idx);
  const port = idx === -1 ? 4199 : Number(bindAddr.slice(idx + 1));

  const server = http.createServer(async (req, res) => {
    if (req.method === "GET" && req.url === "/health") {
      const st = await manager.status();
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, status: st }));
      return;
    }
    if (req.method !== "POST" || req.url !== "/rpc") {
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: "not found (use POST /rpc or GET /health)" }));
      return;
    }

    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    try {
      const body = JSON.parse(Buffer.concat(chunks).toString("utf8") || "{}");
      const data = await manager.dispatch(String(body.op || ""), body.args || {});
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, data, error: null }));
    } catch (err) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: false,
          data: null,
          error: err instanceof Error ? err.message : String(err),
        })
      );
    }
  });

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, host, resolve);
  });
  process.stderr.write(`grapheme unkernel daemon listening on http://${host}:${port}\n`);

  const shutdown = async () => {
    server.close();
    await manager.stop();
    process.exit(0);
  };
  process.on("SIGINT", shutdown);
  process.on("SIGTERM", shutdown);
}

async function main() {
  const mountCtx = readMountContext();
  const policy = parseGrants(mountCtx.project_root, mountCtx.grants);
  const opts = parseCliArgs(process.argv.slice(2));

  if (opts.help) {
    process.stdout.write(USAGE);
    return;
  }

  const manager = new ManagedVm(mountCtx, policy, opts);

  if (opts.mode === "rpc") {
    await runRpcMode(manager);
    return;
  }

  if (opts.mode === "status") {
    const st = await manager.status();
    process.stdout.write(`${JSON.stringify(st, null, 2)}\n`);
    return;
  }

  if (opts.mode === "exec") {
    if (!opts.execCmd) {
      throw new Error("`grapheme unkernel exec` requires a command (e.g. `grapheme unkernel exec uname -a`)");
    }
    const result = await manager.exec({
      cmd: opts.execCmd,
      args: opts.execArgs,
      cwd: opts.cwd,
      user: opts.user,
      timeout_ms: opts.timeoutMs,
    });
    if (result.stdout) process.stdout.write(result.stdout);
    if (result.stderr) process.stderr.write(result.stderr);
    await manager.stop();
    process.exit(result.exit_code);
  }

  if (opts.mode === "daemon") {
    await runDaemonMode(manager, policy, opts.bind);
    return;
  }

  await runShellMode(manager, opts);
}

main().catch((err) => {
  process.stderr.write(`error: ${err instanceof Error ? err.message : String(err)}\n`);
  process.exit(1);
});
