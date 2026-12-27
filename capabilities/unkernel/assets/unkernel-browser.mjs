// Browser client capability bridge for Grapheme `serve` + `hydrate_slim`.
//
// Registers `window.__graphemeCapabilities.unkernel` backed by `unkernel/web`
// so Grapheme UI `task` blocks can call:
//   unkernel.boot(distro?, memory_mib?, cpus?, jit?)
//   unkernel.exec(cmd, args?, cwd?, input?)
//   unkernel.read_file(path)
//   unkernel.write_file(path, content)
//   unkernel.status()
//   unkernel.stop()
// directly in the user's browser with zero server round-trips.

/**
 * Install the `unkernel` client capability bridge on `window.__graphemeCapabilities`.
 *
 * @param {object} [options]
 * @param {string} [options.unkernelModuleUrl] ESM URL for `unkernel/web` (defaults to bundled `./unkernel/web.mjs` or esm.sh fallback)
 * @param {string} [options.kernelUrl] URL to `unkernel.wasm`
 * @param {string} [options.distroUrl] Optional default distro EROFS URL (e.g. `/alpine.erofs`)
 * @param {string} [options.wispUrl] Optional Wisp WebSocket proxy URL for browser guest networking
 * @param {number} [options.memoryMiB] Default guest memory in MiB (default: 256)
 */
export async function installUnkernelBrowserBridge(options = {}) {
  const modUrl = options.unkernelModuleUrl || "/_gr/unkernel/web.mjs";
  const sdk = await import(modUrl);

  let vm = null;
  let bootMeta = null;
  let booting = null;

  async function ensureBooted(overrides = {}) {
    if (vm) return vm;
    if (booting) return booting;

    booting = (async () => {
      const support = await sdk.checkSupport();
      if (!support.ok) {
        throw new Error(`Browser cannot run unkernel: ${support.problems.join("; ")}`);
      }
      const kernelOpts = {
        memoryMiB: Number(overrides.memory_mib ?? options.memoryMiB ?? 256),
        jit: overrides.jit !== undefined ? Boolean(overrides.jit) : true,
        worker: Boolean(globalThis.crossOriginIsolated),
      };
      if (options.kernelUrl) kernelOpts.kernel = options.kernelUrl;
      if (overrides.distro && overrides.distro !== "none") {
        kernelOpts.distro = overrides.distro;
      } else if (options.distroUrl) {
        kernelOpts.distro = options.distroUrl;
      }
      if (options.wispUrl) {
        kernelOpts.net = sdk.wispBackend(options.wispUrl);
      }
      if (overrides.cpus && globalThis.crossOriginIsolated) {
        kernelOpts.cpus = Number(overrides.cpus);
      }

      const started = performance.now();
      vm = await sdk.createKernel(kernelOpts);
      bootMeta = {
        booted: true,
        cross_origin_isolated: Boolean(globalThis.crossOriginIsolated),
        memory_mib: kernelOpts.memoryMiB,
        distro: kernelOpts.distro || "base",
        boot_ms: Math.round(performance.now() - started),
      };
      return vm;
    })();

    try {
      return await booting;
    } finally {
      booting = null;
    }
  }

  const handlers = {
    async boot(args = {}) {
      await ensureBooted(args);
      return bootMeta;
    },

    async exec(args = {}) {
      const cmd = String(args.cmd || "").trim();
      if (!cmd) return { ok: false, exit_code: 1, stdout: "", stderr: "missing cmd" };
      const instance = await ensureBooted();
      const argv = Array.isArray(args.args) ? args.args.map(String) : [];
      const execOpts = {};
      if (args.cwd) execOpts.cwd = String(args.cwd);
      if (args.input !== undefined && args.input !== null) execOpts.input = String(args.input);
      if (args.user) execOpts.user = String(args.user);
      if (args.timeout_ms) execOpts.timeout = Number(args.timeout_ms);

      const started = performance.now();
      const res = await instance.exec(cmd, argv, execOpts);
      return {
        ok: res.exitCode === 0,
        exit_code: res.exitCode ?? 1,
        signal: res.signal ?? null,
        stdout: typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout),
        stderr: typeof res.stderr === "string" ? res.stderr : new TextDecoder().decode(res.stderr),
        duration_ms: Math.round(performance.now() - started),
      };
    },

    async read_file(args = {}) {
      const instance = await ensureBooted();
      const guestPath = String(args.path || "");
      if (typeof sdk.readGuestFile === "function") {
        const bytes = await sdk.readGuestFile(instance, guestPath);
        return {
          path: guestPath,
          bytes: bytes.byteLength,
          content: new TextDecoder().decode(bytes),
        };
      }
      const res = await instance.exec("cat", [guestPath]);
      const content = typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout);
      return { path: guestPath, bytes: new TextEncoder().encode(content).byteLength, content };
    },

    async write_file(args = {}) {
      const instance = await ensureBooted();
      const guestPath = String(args.path || "");
      const content = String(args.content ?? "");
      const bytes = new TextEncoder().encode(content);
      if (typeof sdk.writeGuestFile === "function") {
        await sdk.writeGuestFile(instance, guestPath, bytes);
        return { ok: true, path: guestPath, bytes: bytes.byteLength };
      }
      const res = await instance.exec("sh", ["-c", 'cat > "$1"', "_", guestPath], { input: content });
      return { ok: res.exitCode === 0, path: guestPath, bytes: bytes.byteLength };
    },

    async status() {
      const support = await sdk.checkSupport();
      return {
        browser: true,
        cross_origin_isolated: Boolean(globalThis.crossOriginIsolated),
        support,
        vm: bootMeta || { booted: false },
      };
    },

    async stop() {
      if (vm) {
        const cur = vm;
        vm = null;
        bootMeta = null;
        await cur.stop();
      }
      return { ok: true, stopped: true };
    },
  };

  globalThis.__graphemeCapabilities = globalThis.__graphemeCapabilities || {};
  globalThis.__graphemeCapabilities.unkernel = handlers;
  return handlers;
}
