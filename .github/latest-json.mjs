// Prints the update manifest of a release (the format of Tauri's updater):
//   node latest-json.mjs <version> <signed installer> <owner/repo>
// The installer's signature is read from the .sig file next to it.
import { readFileSync } from "node:fs";
import { basename } from "node:path";

const [version, installer, repo] = process.argv.slice(2);
if (!version || !installer || !repo) {
  console.error("usage: node latest-json.mjs <version> <signed installer> <owner/repo>");
  process.exit(1);
}
const manifest = {
  version,
  pub_date: new Date().toISOString(),
  platforms: {
    "windows-x86_64": {
      signature: readFileSync(`${installer}.sig`, "utf8").trim(),
      url: `https://github.com/${repo}/releases/download/v${version}/${basename(installer)}`,
    },
  },
};
console.log(JSON.stringify(manifest, null, 2));
