// Fail-closed translation of Grapheme `grapheme.toml` grants into unkernel
// mounts (9p), network policy (policyBackend), and daemon listen checks.

import fs from "node:fs";
import path from "node:path";

/**
 * Parse `GRAPHEME_MOUNT_CONTEXT` from the environment (or return defaults).
 */
export function readMountContext() {
  const raw = process.env.GRAPHEME_MOUNT_CONTEXT;
  if (!raw || !raw.trim()) {
    return {
      mode: "cli",
      capability_id: "unkernel",
      capability_dir: path.resolve(path.dirname(new URL(import.meta.url).pathname), ".."),
      project_root: process.cwd(),
      config: {},
      grants: [],
      cli_args: [],
    };
  }
  const parsed = JSON.parse(raw);
  return {
    mode: parsed.mode || "cli",
    capability_id: parsed.capability_id || "unkernel",
    capability_dir: parsed.capability_dir || process.cwd(),
    project_root: parsed.project_root || process.cwd(),
    config: parsed.config && typeof parsed.config === "object" ? parsed.config : {},
    grants: Array.isArray(parsed.grants) ? parsed.grants : [],
    cli_args: Array.isArray(parsed.cli_args) ? parsed.cli_args : [],
  };
}

/**
 * Parse Grapheme grant strings (`fs.read:...`, `fs.write:...`, `http:...`,
 * `tcp:...`, `net.listen:...`, `exec.native`) into structured allowlists.
 */
export function parseGrants(projectRoot, rawGrants) {
  const root = path.resolve(projectRoot || process.cwd());
  const policy = {
    execNative: false,
    fsReadRoots: [],
    fsWriteRoots: [],
    httpDomains: [],
    tcpTargets: [],
    listenAddrs: [],
  };

  for (const raw of rawGrants || []) {
    const trimmed = String(raw || "").trim();
    if (!trimmed) continue;

    if (trimmed === "exec.native" || trimmed.startsWith("exec.native:")) {
      policy.execNative = true;
    } else if (trimmed === "fs.read" || trimmed === "io.read") {
      policy.fsReadRoots.push(root);
    } else if (trimmed.startsWith("fs.read:") || trimmed.startsWith("io.read:")) {
      const rel = trimmed.slice(trimmed.indexOf(":") + 1).trim();
      if (rel) policy.fsReadRoots.push(resolveWithin(root, rel));
    } else if (trimmed === "fs.write" || trimmed === "io.write") {
      policy.fsWriteRoots.push(root);
    } else if (trimmed.startsWith("fs.write:") || trimmed.startsWith("io.write:")) {
      const rel = trimmed.slice(trimmed.indexOf(":") + 1).trim();
      if (rel) policy.fsWriteRoots.push(resolveWithin(root, rel));
    } else if (trimmed.startsWith("http:")) {
      const domain = trimmed.slice("http:".length).trim().toLowerCase();
      if (domain) policy.httpDomains.push(domain);
    } else if (trimmed.startsWith("tcp:")) {
      const target = trimmed.slice("tcp:".length).trim().toLowerCase();
      if (target) policy.tcpTargets.push(target);
    } else if (trimmed === "net.listen") {
      policy.listenAddrs.push("127.0.0.1:*", "localhost:*");
    } else if (trimmed.startsWith("net.listen:")) {
      const pat = trimmed.slice("net.listen:".length).trim();
      if (pat) policy.listenAddrs.push(pat);
    }
  }

  return policy;
}

function resolveWithin(projectRoot, rawTarget) {
  return path.isAbsolute(rawTarget)
    ? path.resolve(rawTarget)
    : path.resolve(projectRoot, rawTarget);
}

function isPathInside(candidate, root) {
  const rel = path.relative(root, candidate);
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

/**
 * Check whether a requested host directory is covered by `fs.read` or `fs.write` grants.
 */
export function checkMountPermission(policy, hostDir, wantWrite) {
  const resolved = path.resolve(hostDir);
  if (wantWrite) {
    return policy.fsWriteRoots.some((r) => isPathInside(resolved, r));
  }
  return (
    policy.fsReadRoots.some((r) => isPathInside(resolved, r)) ||
    policy.fsWriteRoots.some((r) => isPathInside(resolved, r))
  );
}

/**
 * Build unkernel `mounts` map from `[capabilities.unkernel.config].mounts` and
 * `fs.read:*` / `fs.write:*` grants. Every mount is fail-closed against `policy`.
 */
export function buildPolicyMounts(projectRoot, config, policy, nodeFs, cliMounts = []) {
  const mounts = {};

  // 1. Explicit `config.mounts` entries: { "/workspace": "./src" } or { "/workspace": { host: "./src", read_only: true } }
  const cfgMounts = config.mounts && typeof config.mounts === "object" ? config.mounts : {};
  for (const [guestPath, spec] of Object.entries(cfgMounts)) {
    const hostRel = typeof spec === "string" ? spec : spec?.host;
    if (!hostRel) continue;
    const readOnly = typeof spec === "object" && spec !== null && spec.read_only === false ? false : true;
    const hostAbs = resolveWithin(projectRoot, hostRel);
    if (!checkMountPermission(policy, hostAbs, !readOnly)) {
      throw new Error(
        `policy refused mount '${hostRel}' -> '${guestPath}' (${readOnly ? "read-only" : "read-write"}): add "${readOnly ? "fs.read" : "fs.write"}:${hostRel}" under [capabilities.unkernel].allow`
      );
    }
    if (fs.existsSync(hostAbs)) {
      mounts[guestPath] = { fs: nodeFs(hostAbs), readOnly };
    }
  }

  // 2. CLI `--mount HOSTDIR:GUESTPATH[:ro|:rw]`
  for (const raw of cliMounts) {
    const parts = raw.split(":");
    if (parts.length < 2) {
      throw new Error(`invalid --mount '${raw}' (expected HOSTDIR:GUESTPATH[:ro|:rw])`);
    }
    const hostAbs = resolveWithin(projectRoot, parts[0]);
    const guestPath = parts[1];
    const mode = (parts[2] || "ro").toLowerCase();
    const readOnly = mode !== "rw";
    if (!checkMountPermission(policy, hostAbs, !readOnly)) {
      throw new Error(
        `policy refused CLI mount '${parts[0]}' -> '${guestPath}' (${readOnly ? "ro" : "rw"}): not covered by fs.${readOnly ? "read" : "write"} grants`
      );
    }
    if (!fs.existsSync(hostAbs)) {
      throw new Error(`mount host path does not exist: ${hostAbs}`);
    }
    mounts[guestPath] = { fs: nodeFs(hostAbs), readOnly };
  }

  // 3. Auto-mount granted roots under `/workspace` when no explicit mounts were configured.
  if (Object.keys(mounts).length === 0) {
    const seen = new Set();
    for (const dir of policy.fsWriteRoots) {
      if (!fs.existsSync(dir) || seen.has(dir)) continue;
      seen.add(dir);
      const guestPath = defaultGuestMountPath(projectRoot, dir);
      mounts[guestPath] = { fs: nodeFs(dir), readOnly: false };
    }
    for (const dir of policy.fsReadRoots) {
      if (!fs.existsSync(dir) || seen.has(dir)) continue;
      seen.add(dir);
      const guestPath = defaultGuestMountPath(projectRoot, dir);
      mounts[guestPath] = { fs: nodeFs(dir), readOnly: true };
    }
  }

  return mounts;
}

function defaultGuestMountPath(projectRoot, dir) {
  const rel = path.relative(projectRoot, dir).replace(/\\/g, "/");
  if (!rel || rel === "." || rel === "workspace") return "/workspace";
  if (rel.startsWith("workspace/")) return `/${rel}`;
  if (!rel.startsWith("..") && !path.isAbsolute(rel)) {
    return `/workspace/${rel}`;
  }
  return `/mnt/${path.basename(dir)}`;
}

/**
 * Match a hostname against a Grapheme `http:` pattern (`example.com`, `*.example.com`, `*`).
 */
export function matchDomain(hostname, pattern) {
  const host = String(hostname || "").toLowerCase().replace(/\.$/, "");
  const pat = String(pattern || "").toLowerCase().replace(/\.$/, "");
  if (!host || !pat) return false;
  if (pat === "*") return true;
  if (pat.startsWith("*.")) {
    const suffix = pat.slice(1); // ".example.com"
    return host.endsWith(suffix) && host.length > suffix.length;
  }
  return host === pat;
}

/**
 * Match a `(host, dnsName, name, port)` tuple against a Grapheme `tcp:` pattern (`host:port`, `host:*`, `*:*`).
 */
export function matchTcpTarget(req, pattern) {
  const pat = String(pattern || "").toLowerCase();
  const colonIdx = pat.lastIndexOf(":");
  if (colonIdx === -1) return false;
  const hostPat = pat.slice(0, colonIdx);
  const portPat = pat.slice(colonIdx + 1);
  if (portPat !== "*" && String(req.port) !== portPat) {
    return false;
  }
  if (hostPat === "*") return true;
  const candidates = [req.name, req.dnsName, req.host].filter(Boolean);
  return candidates.some((c) => matchDomain(c, hostPat) || String(c).toLowerCase() === hostPat);
}

/**
 * Build an unkernel network backend governed strictly by Grapheme grants.
 * Returns `false` (no network device) if neither `http:` nor `tcp:` is granted.
 */
export function buildPolicyNet(policy, { directBackend, policyBackend, noNet = false }) {
  if (noNet) return false;
  if (policy.httpDomains.length === 0 && policy.tcpTargets.length === 0) {
    return false;
  }

  const inner = directBackend();
  return policyBackend(
    inner,
    (req) => {
      if (req.transport !== "tcp") {
        return false;
      }
      // Check explicit `tcp:<host>:<port>` grants first
      if (policy.tcpTargets.some((pat) => matchTcpTarget(req, pat))) {
        return true;
      }
      // Check `http:<domain>` grants on ports 80/443 using sniffed SNI/Host or DNS name
      if (req.port === 80 || req.port === 443) {
        const hostName = req.name || req.dnsName;
        if (hostName && policy.httpDomains.some((pat) => matchDomain(hostName, pat))) {
          return true;
        }
      }
      return false;
    },
    { connectByName: true }
  );
}

/**
 * Enforce `net.listen:<addr>` for `grapheme unkernel daemon --bind <host:port>`.
 */
export function checkListenGrant(policy, bindAddr) {
  const [reqHost, reqPort] = splitHostPort(bindAddr);
  const allowed = policy.listenAddrs.some((pat) => {
    const [patHost, patPort] = splitHostPort(pat);
    const hostOk = patHost === "*" || patHost === reqHost;
    const portOk = patPort === "*" || patPort === reqPort;
    return hostOk && portOk;
  });
  if (!allowed) {
    throw new Error(
      `policy refused daemon bind '${bindAddr}': add "net.listen:${bindAddr}" under [capabilities.unkernel].allow`
    );
  }
}

function splitHostPort(addr) {
  const idx = addr.lastIndexOf(":");
  if (idx === -1) return [addr.toLowerCase(), "*"];
  return [addr.slice(0, idx).toLowerCase(), addr.slice(idx + 1)];
}
