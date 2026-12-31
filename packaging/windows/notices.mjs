// Writes THIRD_PARTY_NOTICES.md: Rust crates (cargo-about), the packages
// the interface is built from, the fonts and the playback library.
// Usage: node packaging/windows/notices.mjs
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const out = path.join(root, "THIRD_PARTY_NOTICES.md");
const draft = path.join(root, "target", "notices-draft.md");
const read = (...parts) => fs.readFileSync(path.join(root, ...parts), "utf8").replaceAll("\r\n", "\n").trim();
const fence = (text) => `\`\`\`\n${text}\n\`\`\`\n`;
/** Everything the interface may use. A new licence stops the script instead of slipping through. */
const allowed = new Set(["MIT", "ISC", "0BSD", "BSD-3-Clause", "Apache-2.0", "Apache-2.0 OR MIT"]);

fs.mkdirSync(path.dirname(draft), { recursive: true });
execFileSync("cargo", ["about", "generate", "--all-features", "--locked", "--offline", "--output-file", draft, "about.hbs"],
  { cwd: root, stdio: ["ignore", "inherit", "inherit"] });
let text = fs.readFileSync(draft, "utf8").replaceAll("\r\n", "\n");
if (text.includes("UNKNOWN")) throw new Error(`A crate has an unknown licence, see ${draft}`);

const listed = execFileSync("npm ls --omit=dev --all --parseable", { cwd: path.join(root, "ui"), encoding: "utf8", shell: true })
  .split(/\r?\n/).filter((line) => line.includes("node_modules"));
const packages = new Map();
for (const folder of listed) {
  const info = JSON.parse(fs.readFileSync(path.join(folder, "package.json"), "utf8"));
  // Type declarations are not part of the program.
  if (info.name.startsWith("@types/")) continue;
  if (!allowed.has(info.license)) throw new Error(`${info.name} uses ${info.license}, which nobody has reviewed`);
  const file = fs.readdirSync(folder).find((name) => /^licen[cs]e/i.test(name));
  const body = file ? fs.readFileSync(path.join(folder, file), "utf8").replaceAll("\r\n", "\n").trim() : `${info.license} (no licence file in the package)`;
  const users = packages.get(body) ?? { license: info.license, names: [] };
  users.names.push(`${info.name} ${info.version}`);
  packages.set(body, users);
}

text += "\n## Interface packages\n";
for (const [body, { license, names }] of packages) {
  text += `\n### ${license}\n\nUsed by:\n${names.sort().map((name) => `- ${name}`).join("\n")}\n\n${fence(body)}`;
}
text += "\n## Fonts\n";
for (const [name, file, note] of [
  ["Geist", "OFL-Geist.txt", "Interface text."],
  ["Inter", "OFL-Inter.txt", "Subtitles. Shipped as \"Lighthouse Subtitles\": static cuts of the Medium, SemiBold and Bold weights, renamed."],
  ["Noto Sans Arabic", "OFL-NotoSansArabic.txt", "Arabic subtitles. Shipped as \"Lighthouse Subtitles\": static cuts, renamed, with line spacing that matches the Latin cuts."],
]) text += `\n### ${name} (SIL Open Font License 1.1)\n\n${note}\n\n${fence(read("assets", "fonts", file))}`;
text += `
## Playback library

libmpv-2.dll is the official mpv v0.42.0 build under the GNU Lesser
General Public License 3.0, with FFmpeg and its other components. It is
unmodified, loaded at run time from the folder of the program, and may be
replaced by a compatible build. The LGPL 3.0 and GPL 3.0 texts are
installed in the licenses folder.
`;
fs.writeFileSync(out, text);
fs.rmSync(draft);
console.log(`${out}: ${listed.length} interface packages, ${text.split("\n").length} lines`);
