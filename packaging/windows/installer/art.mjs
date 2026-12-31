// Draws the installer's pictures, at twice their size. The installer scales
// them to the screen. Run it again after changing the words or the drawing:
//   node packaging/windows/installer/art.mjs [path of Chrome or Edge]
// The controls that go on top are placed in look.nsh.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const browser = process.argv[2] ?? "C:/Program Files/Google/Chrome/Application/chrome.exe";
const font = pathToFileURL(path.join(here, "../../../assets/fonts/Geist-Variable.woff2"));
const work = fs.mkdtempSync(path.join(os.tmpdir(), "lighthouse-art-"));

const mark = (id) => `<g fill="#f4f6fa" stroke="#f4f6fa" stroke-width="3" stroke-linejoin="round">
  <path d="M16 27.5 25 13.5h14l9 14Z"/><path d="M23.6 54h16.8l1.8 11.5L22 71.5Z"/><path d="m21 79 21.9-6.4 2.6 12.9h-27Z"/></g>
  <path d="M25.5 34h13v12h-13z" fill="#ffc877" stroke="#ffc877" stroke-width="2" stroke-linejoin="round"/>
  ${id ? `<path fill="url(#${id})" d="M45.6 34.76 85.6 23.56A1.5 1.5 0 0 1 87.5 25v30a1.5 1.5 0 0 1-1.9 1.44l-40-11.2a1.5 1.5 0 0 1-1.1-1.44v-7.6a1.5 1.5 0 0 1 1.1-1.44Z"/>` : ""}`;

const page = (body) => `<!doctype html><meta charset="utf-8"><style>
@font-face { font-family: Geist; src: url("${font}"); font-weight: 100 900; }
* { box-sizing: border-box; margin: 0; }
html, body { width: 760px; height: 460px; overflow: hidden; background: transparent; }
body { position: relative; font-family: Geist; color: #f4f6fa; -webkit-font-smoothing: antialiased; }
.brand { position: absolute; left: 50px; top: 30px; display: flex; align-items: center; gap: 9px; font: 600 17px/1 Geist; letter-spacing: -.035em; }
.brand svg { width: 28px; }
h1 { position: absolute; left: 54px; top: 128px; font: 600 58px/1.02 Geist; letter-spacing: -.045em; white-space: pre; }
p { position: absolute; left: 57px; font: 500 16.5px/1.55 Geist; letter-spacing: -.008em; color: #c6cad4; white-space: pre; }
.pill { position: absolute; top: 302px; height: 50px; border-radius: 25px; background: #fff; }
.quiet { background: #1d1e23; box-shadow: inset 0 0 0 1px #ffffff24; }
</style><body>${body}`;

const brand = `<div class="brand"><svg viewBox="0 0 96 96"><defs><linearGradient id="b" gradientUnits="userSpaceOnUse" x1="45" y1="0" x2="88" y2="0">
  <stop offset="0" stop-color="#ffc877"/><stop offset="1" stop-color="#ffc877" stop-opacity=".3"/></linearGradient></defs>${mark("b")}</svg>Lighthouse</div>`;
// Everything left of the tower stays flat #101012: the text controls have that color.
const night = `<style>html, body { background: #101012; }</style>
<svg width="760" height="460" viewBox="0 0 760 460" style="position:absolute;inset:0"><defs>
  <linearGradient id="beam" gradientUnits="userSpaceOnUse" x1="560" y1="0" x2="760" y2="0"><stop offset="0" stop-color="#ffd596" stop-opacity=".95"/><stop offset=".35" stop-color="#ffc877" stop-opacity=".5"/><stop offset="1" stop-color="#ffc877" stop-opacity=".14"/></linearGradient>
  <radialGradient id="glow" gradientUnits="userSpaceOnUse" cx="528" cy="182" r="215"><stop offset="0" stop-color="#ffc877" stop-opacity=".34"/><stop offset=".45" stop-color="#ffb45c" stop-opacity=".1"/><stop offset="1" stop-color="#ffb45c" stop-opacity="0"/></radialGradient>
  <radialGradient id="sea" gradientUnits="userSpaceOnUse" cx="0" cy="0" r="1" gradientTransform="translate(610 392) scale(210 26)"><stop offset="0" stop-color="#ffc877" stop-opacity=".2"/><stop offset="1" stop-color="#ffc877" stop-opacity="0"/></radialGradient>
  <linearGradient id="stone" x1="0" y1="0" x2="1" y2="0"><stop offset="0" stop-color="#cfd3dc"/><stop offset=".55" stop-color="#fff"/><stop offset="1" stop-color="#ffe9c9"/></linearGradient>
  <filter id="soft" x="-20%" y="-60%" width="140%" height="220%"><feGaussianBlur stdDeviation="13"/></filter></defs>
  <rect width="760" height="460" fill="url(#glow)"/>
  <path d="M552 172 790 84V282L552 194Z" fill="url(#beam)" opacity=".5" filter="url(#soft)"/>
  <path d="M553 173.5 770 112V255L553 192.5Z" fill="url(#beam)"/>
  <ellipse cx="610" cy="392" rx="210" ry="26" fill="url(#sea)"/>
  <g transform="translate(413 41) scale(3.6)"><g fill="url(#stone)" stroke="url(#stone)" stroke-width="2.4" stroke-linejoin="round">
    <path d="M16 27.5 25 13.5h14l9 14Z"/><path d="M23.6 54h16.8l1.8 11.5L22 71.5Z"/><path d="m21 79 21.9-6.4 2.6 21.4h-27.5Z"/></g>
    <path d="M25.5 34h13v12h-13z" fill="#ffd08a" stroke="#ffd08a" stroke-width="2" stroke-linejoin="round"/></g>
</svg>`;

const heading = (title, text) => `<h1>${title}</h1><p style="top:${title.includes("\n") ? 262 - 12 : 206}px">${text}</p>`;
const pages = {
  night: night + brand,
  welcome: `${heading("Welcome.", "Movies, shows and anime,\nall in one place.")}<div class="pill" style="left:56px;width:148px"></div>`,
  installing: heading("One moment.", "Lighthouse is moving in."),
  ready: `${heading("All set.", "Dim the lights and pick something good.")}<div class="pill" style="left:56px;width:196px"></div>`,
  remove: `${heading("Leaving?", "This removes Lighthouse from your computer.")}<div class="pill" style="left:56px;width:148px"></div><div class="pill quiet" style="left:216px;width:120px"></div>`,
  removing: heading("One moment.", "Lighthouse is packing up."),
  removed: `${heading("Goodbye.", "Lighthouse was removed.")}<div class="pill" style="left:56px;width:128px"></div>`,
};
for (const [name, body] of Object.entries(pages)) {
  const file = path.join(work, `${name}.html`);
  fs.writeFileSync(file, page(body));
  const { status } = spawnSync(browser, ["--headless=new", `--user-data-dir=${path.join(work, "browser")}`, "--allow-file-access-from-files", "--hide-scrollbars",
    "--default-background-color=00000000", "--force-device-scale-factor=2", "--window-size=760,460", "--virtual-time-budget=1500",
    `--screenshot=${path.join(here, `${name}.png`)}`, pathToFileURL(file).href], { stdio: "ignore" });
  if (status) { console.error(`${name} was not drawn.`); process.exit(1); }
}
fs.rmSync(work, { recursive: true, force: true, maxRetries: 5 });
