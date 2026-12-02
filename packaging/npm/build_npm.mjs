#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

function parseArgs(argv) {
  const out = {};
  for (let i = 2; i < argv.length; i += 2) {
    out[argv[i].replace(/^--/, "")] = argv[i + 1];
  }
  return out;
}

const args = parseArgs(process.argv);
const version = args.version;
const distDir = path.resolve(args.dist || "dist");
const outDir = path.resolve(args.out || "build/npm");
const repoRoot = path.resolve(args.root || ".");

if (!version) {
  console.error("Usage: build_npm.mjs --version <semver> --dist <dist-dir> --out <out-dir>");
  process.exit(1);
}

const TARGETS = [
  {
    rustTarget: "aarch64-apple-darwin",
    pkgName: "seamlock-darwin-arm64",
    os: ["darwin"],
    cpu: ["arm64"],
  },
  {
    rustTarget: "x86_64-apple-darwin",
    pkgName: "seamlock-darwin-x64",
    os: ["darwin"],
    cpu: ["x64"],
  },
  {
    rustTarget: "aarch64-unknown-linux-gnu",
    pkgName: "seamlock-linux-arm64",
    os: ["linux"],
    cpu: ["arm64"],
    libc: ["glibc"],
  },
  {
    rustTarget: "x86_64-unknown-linux-gnu",
    pkgName: "seamlock-linux-x64",
    os: ["linux"],
    cpu: ["x64"],
    libc: ["glibc"],
    binName: "seamlock",
    archiveExt: ".tar.gz",
  },
  {
    rustTarget: "x86_64-pc-windows-msvc",
    pkgName: "seamlock-windows-x64",
    os: ["win32"],
    cpu: ["x64"],
    binName: "seamlock.exe",
    archiveExt: ".zip",
  },
];

const commonMeta = {
  version,
  license: "MIT OR Apache-2.0",
  homepage: "https://github.com/lucas-rus/seamlock",
  repository: {
    type: "git",
    url: "https://github.com/lucas-rus/seamlock.git",
  },
  bugs: {
    url: "https://github.com/lucas-rus/seamlock/issues",
  },
  keywords: ["ai", "agents", "git", "mcp", "merge", "parallel", "coherence"],
};

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });

const optionalDependencies = {};

for (const t of TARGETS) {
  const ext = t.archiveExt || ".tar.gz";
  const binName = t.binName || "seamlock";
  const archive = path.join(distDir, `seamlock-v${version}-${t.rustTarget}${ext}`);
  if (!fs.existsSync(archive)) {
    throw new Error(`Missing release archive: ${archive}`);
  }

  const pkgDir = path.join(outDir, t.pkgName);
  const binDir = path.join(pkgDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });

  const extractDir = path.join(outDir, `_extract_${t.rustTarget}`);
  fs.mkdirSync(extractDir, { recursive: true });
  if (ext === ".zip") {
    execFileSync("unzip", ["-q", archive, "-d", extractDir]);
  } else {
    execFileSync("tar", ["-xzf", archive, "-C", extractDir]);
  }

  const srcBin = path.join(extractDir, `seamlock-v${version}-${t.rustTarget}`, binName);
  const dstBin = path.join(binDir, binName);
  fs.copyFileSync(srcBin, dstBin);
  fs.chmodSync(dstBin, 0o755);
  fs.rmSync(extractDir, { recursive: true, force: true });

  const pkgJson = {
    name: t.pkgName,
    description: `Prebuilt Seamlock binary for ${t.rustTarget}`,
    ...commonMeta,
    os: t.os,
    cpu: t.cpu,
    ...(t.libc ? { libc: t.libc } : {}),
    files: [`bin/${binName}`],
  };
  fs.writeFileSync(path.join(pkgDir, "package.json"), JSON.stringify(pkgJson, null, 2) + "\n");
  optionalDependencies[t.pkgName] = version;
}

const rootDir = path.join(outDir, "seamlock");
fs.mkdirSync(path.join(rootDir, "bin"), { recursive: true });
fs.copyFileSync(
  path.join(repoRoot, "packaging/npm/bin/seamlock.js"),
  path.join(rootDir, "bin/seamlock.js")
);
fs.chmodSync(path.join(rootDir, "bin/seamlock.js"), 0o755);

for (const file of ["README.md", "LICENSE-MIT", "LICENSE-APACHE"]) {
  const src = path.join(repoRoot, file);
  if (fs.existsSync(src)) {
    fs.copyFileSync(src, path.join(rootDir, file));
  }
}

const rootPkgJson = {
  name: "seamlock",
  description: "Contract-level coherence and smart merging for parallel AI coding agents",
  ...commonMeta,
  bin: {
    seamlock: "bin/seamlock.js",
  },
  files: ["bin/seamlock.js", "README.md", "LICENSE-MIT", "LICENSE-APACHE"],
  engines: {
    node: ">=18",
  },
  optionalDependencies,
};
fs.writeFileSync(path.join(rootDir, "package.json"), JSON.stringify(rootPkgJson, null, 2) + "\n");

console.log(`Built ${TARGETS.length + 1} npm packages in ${outDir}`);
