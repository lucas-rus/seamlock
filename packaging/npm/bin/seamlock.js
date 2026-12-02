#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const path = require("node:path");

const PLATFORMS = {
  "darwin-arm64": { pkg: "seamlock-darwin-arm64", bin: "seamlock" },
  "darwin-x64": { pkg: "seamlock-darwin-x64", bin: "seamlock" },
  "linux-arm64": { pkg: "seamlock-linux-arm64", bin: "seamlock" },
  "linux-x64": { pkg: "seamlock-linux-x64", bin: "seamlock" },
  "win32-x64": { pkg: "seamlock-windows-x64", bin: "seamlock.exe" },
};

const key = `${process.platform}-${process.arch}`;
const entry = PLATFORMS[key];

if (!entry) {
  console.error(
    `seamlock: unsupported platform ${key}. Supported platforms: ${Object.keys(PLATFORMS).join(", ")}.\n` +
      "Install from source with: cargo install seamlock-cli"
  );
  process.exit(1);
}

let binPath;
try {
  const pkgDir = path.dirname(require.resolve(`${entry.pkg}/package.json`));
  binPath = path.join(pkgDir, "bin", entry.bin);
} catch {
  console.error(
    `seamlock: platform package "${entry.pkg}" is not installed.\n` +
      "Try reinstalling without --omit=optional, or install from crates.io:\n" +
      "  cargo binstall seamlock-cli"
  );
  process.exit(1);
}

const result = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
if (result.error) {
  console.error(`seamlock: failed to execute ${binPath}: ${result.error.message}`);
  process.exit(1);
}
if (result.signal) {
  process.kill(process.pid, result.signal);
}
process.exit(result.status ?? 0);
