// Prints the update manifest of a release (the format of Tauri's updater):
//   node latest-json.mjs <version> <owner/repo> <platform>=<signed file>...
// e.g. windows-x86_64=dist/AiUsage_1.0.0_x64-setup.exe. Each file's signature is read from
// the .sig file next to it.
import { readFileSync } from "node:fs";
import { basename } from "node:path";

const [version, repo, ...files] = process.argv.slice(2);
if (!version || !repo || !files.length || files.some((f) => !f.includes("="))) {
  console.error("usage: node latest-json.mjs <version> <owner/repo> <platform>=<signed file>...");
  process.exit(1);
}
const platforms = {};
for (const f of files) {
  const [platform, file] = [f.slice(0, f.indexOf("=")), f.slice(f.indexOf("=") + 1)];
  platforms[platform] = {
    signature: readFileSync(`${file}.sig`, "utf8").trim(),
    url: `https://github.com/${repo}/releases/download/v${version}/${basename(file)}`,
  };
}
console.log(JSON.stringify({ version, pub_date: new Date().toISOString(), platforms }, null, 2));
