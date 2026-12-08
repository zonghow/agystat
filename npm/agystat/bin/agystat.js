#!/usr/bin/env node
"use strict";

const { spawnSync } = require("child_process");
const path = require("path");

const PLATFORM_MAP = {
  "darwin-arm64": { pkg: "@zonghao/agystat-darwin-arm64", bin: "bin/agystat" },
  "darwin-x64": { pkg: "@zonghao/agystat-darwin-x64", bin: "bin/agystat" },
  "linux-x64": { pkg: "@zonghao/agystat-linux-x64", bin: "bin/agystat" },
  "linux-arm64": { pkg: "@zonghao/agystat-linux-arm64", bin: "bin/agystat" },
  "win32-x64": { pkg: "@zonghao/agystat-win32-x64", bin: "bin/agystat.exe" },
};

const key = `${process.platform}-${process.arch}`;
const target = PLATFORM_MAP[key];

if (!target) {
  console.error(
    `agystat: unsupported platform/architecture (${key}).\n` +
      `Supported targets: ${Object.keys(PLATFORM_MAP).join(", ")}.\n` +
      `You can build from source with Cargo: https://github.com/zonghow/agystat`
  );
  process.exit(1);
}

let binaryPath;
try {
  const pkgJsonPath = require.resolve(`${target.pkg}/package.json`);
  binaryPath = path.join(path.dirname(pkgJsonPath), target.bin);
} catch (err) {
  console.error(
    `agystat: native binary package "${target.pkg}" is not installed.\n` +
      `This can happen if optional dependencies were skipped (e.g. --omit=optional or --no-optional).\n` +
      `Try reinstalling without omitting optional dependencies, or download a binary from:\n` +
      `  https://github.com/zonghow/agystat/releases`
  );
  process.exit(1);
}

const result = spawnSync(binaryPath, process.argv.slice(2), {
  stdio: "inherit",
});

if (result.error) {
  console.error(`agystat: failed to launch binary at ${binaryPath}: ${result.error.message}`);
  process.exit(1);
}

if (result.signal) {
  process.kill(process.pid, result.signal);
}

process.exit(result.status === null ? 1 : result.status);
