#!/usr/bin/env node

/**
 * Builds a platform-specific npm package (e.g. lintp-darwin-arm64) around a
 * compiled binary, ready for `npm publish`. Run from CI once per build
 * matrix target:
 *
 *   tsx scripts/prepare-platform-package.ts --target aarch64-apple-darwin
 *
 * The package is written to npm/<package-name>/ and contains only the
 * binary plus a minimal package.json with os/cpu constraints, so npm
 * installs exactly one of these through the main package's
 * optionalDependencies.
 */

import fs from "fs";
import path from "path";

interface PlatformInfo {
  packageName: string;
  os: string;
  cpu: string;
  binaryName: string;
  // npm's arborist consults this field (alongside os/cpu) when deciding
  // which optionalDependency to install; without it, glibc and musl Linux
  // packages are indistinguishable to npm and either one could "win".
  libc?: string[];
}

const TARGETS: Record<string, PlatformInfo> = {
  "x86_64-apple-darwin": {
    packageName: "lintp-darwin-x64",
    os: "darwin",
    cpu: "x64",
    binaryName: "lintp",
  },
  "aarch64-apple-darwin": {
    packageName: "lintp-darwin-arm64",
    os: "darwin",
    cpu: "arm64",
    binaryName: "lintp",
  },
  "x86_64-unknown-linux-gnu": {
    packageName: "lintp-linux-x64",
    os: "linux",
    cpu: "x64",
    binaryName: "lintp",
    libc: ["glibc"],
  },
  "aarch64-unknown-linux-gnu": {
    packageName: "lintp-linux-arm64",
    os: "linux",
    cpu: "arm64",
    binaryName: "lintp",
    libc: ["glibc"],
  },
  "x86_64-unknown-linux-musl": {
    packageName: "lintp-linux-x64-musl",
    os: "linux",
    cpu: "x64",
    binaryName: "lintp",
    libc: ["musl"],
  },
  "aarch64-unknown-linux-musl": {
    packageName: "lintp-linux-arm64-musl",
    os: "linux",
    cpu: "arm64",
    binaryName: "lintp",
    libc: ["musl"],
  },
  "x86_64-pc-windows-msvc": {
    packageName: "lintp-win32-x64",
    os: "win32",
    cpu: "x64",
    binaryName: "lintp.exe",
  },
};

/**
 * Build the platform package for `target` and return its directory.
 *
 * `rootDir` defaults to the repo root and exists so tests can drive this
 * against a temporary directory instead of writing into the real npm/ tree.
 */
export function preparePlatformPackage(
  target: string,
  rootDir: string = path.join(__dirname, "..")
): string {
  const info = TARGETS[target];
  if (!info) {
    throw new Error(
      `Unknown target: ${target}. Known targets: ${Object.keys(TARGETS).join(
        ", "
      )}`
    );
  }

  const mainPackage = JSON.parse(
    fs.readFileSync(path.join(rootDir, "package.json"), "utf8")
  ) as { version: string; license: string; repository: object };

  const builtBinary = path.join(
    rootDir,
    "target",
    target,
    "release",
    info.binaryName
  );
  if (!fs.existsSync(builtBinary)) {
    throw new Error(`Built binary not found: ${builtBinary}`);
  }

  const packageDir = path.join(rootDir, "npm", info.packageName);
  const binDir = path.join(packageDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });

  fs.copyFileSync(builtBinary, path.join(binDir, info.binaryName));
  if (info.os !== "win32") {
    fs.chmodSync(path.join(binDir, info.binaryName), 0o755);
  }

  const manifest = {
    name: info.packageName,
    version: mainPackage.version,
    description: `lintp binary for ${info.os}-${info.cpu}`,
    license: mainPackage.license,
    repository: mainPackage.repository,
    os: [info.os],
    cpu: [info.cpu],
    ...(info.libc ? { libc: info.libc } : {}),
    files: ["bin"],
  };

  fs.writeFileSync(
    path.join(packageDir, "package.json"),
    `${JSON.stringify(manifest, null, 2)}\n`
  );

  return packageDir;
}

export function getKnownTargets(): string[] {
  return Object.keys(TARGETS);
}

/** Platform npm package names derived from TARGETS (single source of truth). */
export function getPlatformPackageNames(): string[] {
  return Object.values(TARGETS)
    .map((info) => info.packageName)
    .sort();
}

/* v8 ignore start -- CLI entry point: runs on every real invocation,
   but `require.main === module` is never true under the test runner. */
if (require.main === module) {
  const targetIndex = process.argv.indexOf("--target");
  const target = targetIndex >= 0 ? process.argv[targetIndex + 1] : undefined;

  if (!target) {
    console.error(
      "Usage: tsx scripts/prepare-platform-package.ts --target <rust-target-triple>"
    );
    process.exit(1);
  }

  const packageDir = preparePlatformPackage(target);
  console.log(`Platform package ready: ${packageDir}`);
}

/* v8 ignore stop */
