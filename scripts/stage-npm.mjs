#!/usr/bin/env node
// Stages multi-platform npm packages into dist/npm/ ready for `npm publish --access public`.
// Usage: node scripts/stage-npm.mjs <version> <artifacts-dir>

import fs from "fs";
import path from "path";

const version = process.argv[2]?.replace(/^v/, "");
const artifactsDir = process.argv[3];

if (!version || !artifactsDir) {
  console.error("Usage: node scripts/stage-npm.mjs <version> <artifacts-dir>");
  process.exit(1);
}

const TARGETS = [
  {
    id: "darwin-arm64",
    pkg: "@zonghao/agystat-darwin-arm64",
    os: ["darwin"],
    cpu: ["arm64"],
    binName: "agystat",
    artifactFile: "agystat-darwin-arm64/agystat",
  },
  {
    id: "darwin-x64",
    pkg: "@zonghao/agystat-darwin-x64",
    os: ["darwin"],
    cpu: ["x64"],
    binName: "agystat",
    artifactFile: "agystat-darwin-x64/agystat",
  },
  {
    id: "linux-x64",
    pkg: "@zonghao/agystat-linux-x64",
    os: ["linux"],
    cpu: ["x64"],
    binName: "agystat",
    artifactFile: "agystat-linux-x64/agystat",
  },
  {
    id: "linux-arm64",
    pkg: "@zonghao/agystat-linux-arm64",
    os: ["linux"],
    cpu: ["arm64"],
    binName: "agystat",
    artifactFile: "agystat-linux-arm64/agystat",
  },
  {
    id: "win32-x64",
    pkg: "@zonghao/agystat-win32-x64",
    os: ["win32"],
    cpu: ["x64"],
    binName: "agystat.exe",
    artifactFile: "agystat-win32-x64/agystat.exe",
  },
];

const repoRoot = process.cwd();
const outRoot = path.join(repoRoot, "dist", "npm");
fs.rmSync(outRoot, { recursive: true, force: true });
fs.mkdirSync(outRoot, { recursive: true });

const publishedOptionalDeps = {};

for (const t of TARGETS) {
  const srcBin = path.join(artifactsDir, t.artifactFile);
  if (!fs.existsSync(srcBin)) {
    console.warn(`[stage-npm] Skipping missing target ${t.id} (${srcBin})`);
    continue;
  }

  const pkgDir = path.join(outRoot, `pkg-${t.id}`);
  const binDir = path.join(pkgDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });

  const destBin = path.join(binDir, t.binName);
  fs.copyFileSync(srcBin, destBin);
  if (!t.binName.endsWith(".exe")) {
    fs.chmodSync(destBin, 0o755);
  }

  const pkgJson = {
    name: t.pkg,
    version,
    description: `Native ${t.id} binary for agystat`,
    license: "MIT",
    repository: {
      type: "git",
      url: "https://github.com/zonghow/agystat.git",
    },
    os: t.os,
    cpu: t.cpu,
    files: [`bin/${t.binName}`],
    preferUnplugged: true,
  };
  fs.writeFileSync(
    path.join(pkgDir, "package.json"),
    JSON.stringify(pkgJson, null, 2) + "\n"
  );
  publishedOptionalDeps[t.pkg] = version;
  console.log(`[stage-npm] Staged ${t.pkg}@${version}`);
}

if (Object.keys(publishedOptionalDeps).length === 0) {
  console.error("[stage-npm] No platform binaries found!");
  process.exit(1);
}

// Stage main wrapper package `agystat`
const mainSrc = path.join(repoRoot, "npm", "agystat");
const mainDest = path.join(outRoot, "agystat");
fs.mkdirSync(path.join(mainDest, "bin"), { recursive: true });

const mainPkg = JSON.parse(
  fs.readFileSync(path.join(mainSrc, "package.json"), "utf8")
);
mainPkg.version = version;
mainPkg.optionalDependencies = publishedOptionalDeps;

fs.writeFileSync(
  path.join(mainDest, "package.json"),
  JSON.stringify(mainPkg, null, 2) + "\n"
);
const mainBinDest = path.join(mainDest, "bin", "agystat.js");
fs.copyFileSync(path.join(mainSrc, "bin", "agystat.js"), mainBinDest);
fs.chmodSync(mainBinDest, 0o755);
fs.copyFileSync(path.join(repoRoot, "README.md"), path.join(mainDest, "README.md"));
fs.copyFileSync(path.join(repoRoot, "LICENSE"), path.join(mainDest, "LICENSE"));

console.log(`[stage-npm] Staged agystat@${version} with ${Object.keys(publishedOptionalDeps).length} platform packages.`);
