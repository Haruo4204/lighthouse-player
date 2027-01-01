// Builds the Windows installer and, for a release, its signature and the
// update manifest. See docs/UPDATES.md and docs/DISTRIBUTION.md.
//
//   node packaging/windows/installer.mjs               for yourself, no updates
//   node packaging/windows/installer.mjs --empty       for everyone, without any extension
//   node packaging/windows/installer.mjs --release     signed, for an update channel
//   node packaging/windows/installer.mjs --release --public   for everyone
//
// A release reads:
//   LIGHTHOUSE_UPDATE_ENDPOINT   https address of latest.json
//   LIGHTHOUSE_UPDATE_KEY        public half of the signing key
//   LIGHTHOUSE_DOWNLOAD_BASE     https folder the installer will be in
//   TAURI_SIGNING_PRIVATE_KEY_PATH, TAURI_SIGNING_PRIVATE_KEY_PASSWORD
//   LIGHTHOUSE_RELEASE_NOTES     optional text file
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../..");
const release = process.argv.includes("--release");
const everyone = process.argv.includes("--public");
const upstreamEngine = process.argv.includes("--upstream-engine");
if (upstreamEngine && !everyone) throw new Error("--upstream-engine requires --public");
// Nothing is set up on the first start, and nothing of Stremio's is offered.
const empty = process.argv.includes("--empty");
const env = { ...process.env };
const stop = (message) => { console.error(`Stopped: ${message}`); process.exit(1); };
const need = (name) => env[name]?.trim() || stop(`${name} is not set.`);
const https = (name) => { const value = need(name); if (!/^https:\/\//.test(value)) stop(`${name} must start with https://`); return value; };
const run = (command, args, options = {}) => {
  const { status } = spawnSync(command, args, { cwd: root, stdio: "inherit", env, ...options });
  if (status) stop(`${command} failed.`);
};

const { version } = JSON.parse(fs.readFileSync(path.join(root, "src-tauri/tauri.conf.json"), "utf8"));
const cargoVersion = /^version = "([^"]+)"/m.exec(fs.readFileSync(path.join(root, "src-tauri/Cargo.toml"), "utf8"))?.[1];
if (version !== cargoVersion) stop(`tauri.conf.json says ${version}, src-tauri/Cargo.toml says ${cargoVersion}.`);

const provenance = JSON.parse(fs.readFileSync(path.join(here, "libmpv-provenance.json"), "utf8").replace(/^\uFEFF/, ""));
const library = path.join(here, "out/libmpv/libmpv-2.dll");
if (!upstreamEngine) {
  if (!fs.existsSync(library)) stop("libmpv-2.dll is missing. Run Get-Libmpv.ps1 first.");
  const digest = crypto.createHash("sha256").update(fs.readFileSync(library)).digest("hex");
  if (digest !== provenance.dll_sha256) stop("libmpv-2.dll is not the reviewed build.");
}

let downloads;
if (release) {
  https("LIGHTHOUSE_UPDATE_ENDPOINT");
  need("LIGHTHOUSE_UPDATE_KEY");
  downloads = https("LIGHTHOUSE_DOWNLOAD_BASE").replace(/\/+$/, "");
  const key = path.resolve(need("TAURI_SIGNING_PRIVATE_KEY_PATH"));
  if (!fs.existsSync(key)) stop("The private signing key was not found.");
  if (!path.relative(root, key).startsWith("..") && !path.isAbsolute(path.relative(root, key))) stop("The private signing key must be kept outside this repository.");
  env.TAURI_SIGNING_PRIVATE_KEY = fs.readFileSync(key, "utf8").trim();
} else {
  // Never by accident: without a full release setup there is no update channel.
  for (const name of ["LIGHTHOUSE_UPDATE_ENDPOINT", "LIGHTHOUSE_UPDATE_KEY"]) delete env[name];
}
if (everyone) {
  if (!release) stop("--public needs --release.");
  for (const gateway of ["LIGHTHOUSE_TMDB_GATEWAY", "LIGHTHOUSE_OPENSUBTITLES_GATEWAY"]) {
    if (env[gateway] || !upstreamEngine) https(gateway);
  }
  if (!upstreamEngine && !provenance.corresponding_source?.bundle_url_same_host_as_binary) {
    stop("The source code that belongs to libmpv-2.dll has no address in libmpv-provenance.json yet. The LGPL requires it.");
  }
  env.LIGHTHOUSE_PUBLIC_RELEASE = "1";
} else if (empty) {
  env.LIGHTHOUSE_PUBLIC_RELEASE = "1";
} else {
  delete env.LIGHTHOUSE_PUBLIC_RELEASE;
}

// Panic messages carry source paths. These would name this computer's user.
env.CARGO_TARGET_DIR = path.join(root, "target", "installer");
env.CARGO_ENCODED_RUSTFLAGS = [[path.join(os.homedir(), ".cargo", "registry", "src"), "crates"], [os.homedir(), "home"], [root, "lighthouse"]]
  .map(([from, to]) => `--remap-path-prefix=${from}=${to}`).join("\x1f");
// The same for the C code in crates, which keeps the names of its files, some
// with their short (8.3) form.
const short = spawnSync("cmd.exe", ["/d", "/c", `for %A in ("${os.homedir()}") do @echo %~sA`], { encoding: "utf8", windowsVerbatimArguments: true }).stdout?.trim();
const homes = [...new Set([os.homedir(), short].filter(Boolean))].map((home) => `${home}\\`);
if (!homes.some((home) => home.includes(" "))) {
  for (const name of ["CFLAGS", "CXXFLAGS"]) env[name] = [env[name], `/d1trimfile:${homes.join(";")}`].filter(Boolean).join(" ");
}

run("npm.cmd", ["--prefix", "ui", "run", "build"], { shell: true });
let config = path.join(here, "installer.conf.json");
if (release) {
  const bundleConfig = JSON.parse(fs.readFileSync(config, "utf8"));
  bundleConfig.plugins = { updater: { pubkey: env.LIGHTHOUSE_UPDATE_KEY } };
  if (upstreamEngine) {
    delete bundleConfig.bundle.resources["../packaging/windows/out/libmpv/libmpv-2.dll"];
    bundleConfig.bundle.windows.nsis.installerHooks = "../packaging/windows/installer/upstream.nsh";
  }
  config = path.join(here, "out", "installer-release.conf.json");
  fs.mkdirSync(path.dirname(config), { recursive: true });
  fs.writeFileSync(config, JSON.stringify(bundleConfig));
}
const signing = JSON.stringify({ bundle: { createUpdaterArtifacts: release } });
run("npx", ["--yes", "@tauri-apps/cli@2.13.1", "build", "--ci", "--features", "custom-protocol", "--config", config,
  "--config", `"${signing.replaceAll('"', '\\"')}"`, "--", "--locked"], { shell: true });

const program = fs.readFileSync(path.join(env.CARGO_TARGET_DIR, "release/lighthouse.exe"));
for (const [what, text] of [["your user folder", os.homedir()], ["the project folder", root], ["a private key", "rsign encrypted secret key"]]) {
  if (program.includes(Buffer.from(text)) || program.includes(Buffer.from(text, "utf16le"))) stop(`lighthouse.exe contains ${what}.`);
}

const made = path.join(env.CARGO_TARGET_DIR, "release/bundle/nsis");
const name = fs.readdirSync(made).find((file) => file.includes(`_${version}_`) && file.endsWith("-setup.exe")) ?? stop("No installer was made.");
const out = path.join(here, "out", `installer-${version}${empty ? "-empty" : ""}`);
fs.mkdirSync(out, { recursive: true });
fs.copyFileSync(path.join(made, name), path.join(out, name));
if (release) {
  const signaturePath = path.join(made, `${name}.sig`);
  fs.copyFileSync(signaturePath, path.join(out, `${name}.sig`));
  const signature = fs.readFileSync(signaturePath, "utf8").trim();
  const notes = env.LIGHTHOUSE_RELEASE_NOTES ? fs.readFileSync(env.LIGHTHOUSE_RELEASE_NOTES, "utf8").trim() : "";
  fs.writeFileSync(path.join(out, "latest.json"), `${JSON.stringify({ version, notes, pub_date: new Date().toISOString(),
    platforms: { "windows-x86_64": { signature, url: `${downloads}/${encodeURIComponent(name)}` } } }, null, 2)}\n`);
}
console.log(`\nReady: ${out}`);
