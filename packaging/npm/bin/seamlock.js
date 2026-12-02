#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const path = require("node:path");

const PLATFORMS = {
  "darwin-arm64": "seamlock-darwin-arm64",
  "darwin-x64": "seamlock-darwin-x64",
  "linux-arm64": "seamlock-linux-arm64",
  "linux-x64": "seamlock-linux-x64",
};

const key = `${process.platform}-${process.arch}`;
const pkg = PLATFORMS[key];

if (!pkg) {
  console.error(
    `seamlock: unsupported platform ${key}. Supported platforms: ${Object.keys(PLATFORMS).join(", ")}.\n` +
      "Install from source with: cargo install --git https://github.com/lucas-rus/seamlock seamlock-cli"
  );
  process.exit(1);
}

let binPath;
try {
  const pkgDir = path.dirname(require.resolve(`${pkg}/package.json`));
  binPath = path.join(pkgDir, "bin", "seamlock");
} catch {
  console.error(
    `seamlock: platform package "${pkg}" is not installed.\n` +
      "Try reinstalling without --omit=optional or install via Homebrew:\n" +
      "  brew install lucas-rus/tap/seamlock"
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
