#!/usr/bin/env node
// apitape npx wrapper: downloads the native binary for this platform from
// GitHub Releases, verifies its SHA-256 against SHA256SUMS, caches it under
// ~/.cache/apitape/<version>/, then execs it with the given arguments.
// Set APITAPE_BINARY=/path/to/apitape to use a local binary instead.
"use strict";
const { spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const VERSION = require("../package.json").version;
const REPO = "ezargg64-lgtm/apitape";
const TARGETS = {
  "linux-x64": "x86_64-unknown-linux-gnu",
  "darwin-x64": "x86_64-apple-darwin",
  "darwin-arm64": "aarch64-apple-darwin",
  "win32-x64": "x86_64-pc-windows-msvc",
};

function fail(message) {
  console.error(`apitape: ${message}`);
  process.exit(2);
}

async function download(url) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) fail(`download failed (${res.status}) for ${url}`);
  return Buffer.from(await res.arrayBuffer());
}

async function ensureBinary() {
  if (process.env.APITAPE_BINARY) return process.env.APITAPE_BINARY;
  const target = TARGETS[`${process.platform}-${process.arch}`];
  if (!target) fail(`unsupported platform ${process.platform}-${process.arch}; install with cargo instead`);
  const exe = process.platform === "win32" ? "apitape.exe" : "apitape";
  const cacheDir = path.join(os.homedir(), ".cache", "apitape", VERSION);
  const binary = path.join(cacheDir, exe);
  if (fs.existsSync(binary)) return binary;

  const asset = `apitape-v${VERSION}-${target}.tar.gz`;
  const base = `https://github.com/${REPO}/releases/download/v${VERSION}`;
  const [archive, sums] = await Promise.all([
    download(`${base}/${asset}`),
    download(`${base}/SHA256SUMS`),
  ]);
  const expected = sums.toString("utf8").split("\n")
    .map((line) => line.trim().split(/\s+/))
    .find(([, name]) => name === asset)?.[0];
  if (!expected) fail(`SHA256SUMS has no entry for ${asset}`);
  const actual = crypto.createHash("sha256").update(archive).digest("hex");
  if (actual !== expected) fail(`checksum mismatch for ${asset}`);

  fs.mkdirSync(cacheDir, { recursive: true });
  const tmp = path.join(cacheDir, asset);
  fs.writeFileSync(tmp, archive);
  const untar = spawnSync("tar", ["-xzf", tmp, "--no-same-owner", "-C", cacheDir], { stdio: "inherit" });
  fs.rmSync(tmp, { force: true });
  if (untar.status !== 0 || !fs.existsSync(binary)) fail("failed to extract binary archive");
  fs.chmodSync(binary, 0o755);
  return binary;
}

ensureBinary()
  .then((binary) => {
    const run = spawnSync(binary, process.argv.slice(2), { stdio: "inherit" });
    process.exit(run.status ?? 2);
  })
  .catch((err) => fail(err.message));
