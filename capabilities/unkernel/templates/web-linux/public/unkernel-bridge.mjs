// Client bridge script loaded automatically by `grapheme serve` via `client_scripts`.
// Registers `window.__graphemeCapabilities.unkernel` using `unkernel/web` from CDN
// (or swap `unkernelModuleUrl` to a local `/unkernel/web.mjs` copy for offline use).

const UNKERNEL_CDN = "https://esm.sh/unkernel@0.3.0-261211-8c60aa6/web";

let sdkPromise = null;
let vm = null;
let bootMeta = null;
let booting = null;

async function getSdk() {
  if (!sdkPromise) {
    sdkPromise = import(UNKERNEL_CDN).catch((err) => {
      sdkPromise = null;
      throw err;
    });
  }
  return sdkPromise;
}

async function ensureBooted(overrides = {}) {
  if (vm) return vm;
  if (booting) return booting;
  booting = (async () => {
    const sdk = await getSdk();
    const support = await sdk.checkSupport();
    if (!support.ok) {
      throw new Error(`Browser unkernel unsupported: ${support.problems.join("; ")}`);
    }
    const opts = {
      memoryMiB: Number(overrides.memory_mib ?? 256),
      jit: overrides.jit !== undefined ? Boolean(overrides.jit) : true,
      worker: Boolean(globalThis.crossOriginIsolated),
    };
    const t0 = performance.now();
    vm = await sdk.createKernel(opts);
    bootMeta = {
      booted: true,
      cross_origin_isolated: Boolean(globalThis.crossOriginIsolated),
      boot_ms: Math.round(performance.now() - t0),
    };
    return vm;
  })();
  try {
    return await booting;
  } finally {
    booting = null;
  }
}

if (!globalThis.__graphemeCapabilities || typeof globalThis.__graphemeCapabilities !== "object") {
  globalThis.__graphemeCapabilities = Object.create(null);
}
globalThis.__graphemeCapabilities.unkernel = Object.assign(Object.create(null), {
  async boot(args = {}) {
    await ensureBooted(args);
    return bootMeta;
  },
  async exec(args = {}) {
    const instance = await ensureBooted();
    const t0 = performance.now();
    const res = await instance.exec(
      String(args.cmd || "sh"),
      Array.isArray(args.args) ? args.args.map(String) : [],
      args.input != null ? { input: String(args.input) } : {}
    );
    return {
      ok: res.exitCode === 0,
      exit_code: res.exitCode ?? 1,
      stdout: typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout),
      stderr: typeof res.stderr === "string" ? res.stderr : new TextDecoder().decode(res.stderr),
      duration_ms: Math.round(performance.now() - t0),
    };
  },
  async read_file(args = {}) {
    const sdk = await getSdk();
    const instance = await ensureBooted();
    const guestPath = String(args.path || "");
    if (typeof sdk.readGuestFile === "function") {
      const bytes = await sdk.readGuestFile(instance, guestPath);
      return { path: guestPath, bytes: bytes.byteLength, content: new TextDecoder().decode(bytes) };
    }
    const res = await instance.exec("cat", [guestPath]);
    const content = typeof res.stdout === "string" ? res.stdout : new TextDecoder().decode(res.stdout);
    return { path: guestPath, bytes: new TextEncoder().encode(content).byteLength, content };
  },
  async write_file(args = {}) {
    const sdk = await getSdk();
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
    const sdk = await getSdk();
    return {
      browser: true,
      cross_origin_isolated: Boolean(globalThis.crossOriginIsolated),
      support: await sdk.checkSupport(),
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
