// External anchors for released suites. Extend this map; never replace an anchor.
// Also compare to a trusted checkout as described in benchmark/v1/README.md.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { lstatSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const seals = {
  v2: "d438f95bc50ceda21b53cf2e816e7590cabadcd7d2ba8141dab0a823dd540f4d",
  v1: "4414edfc992c48ba32451b7bf3b3f2f87117625fdef4748bd44d31b28a9e98e8",
};

function checkFile(path, expected) {
  assert(lstatSync(path).isFile(), path);
  const data = readFileSync(path);
  assert.equal(createHash("sha256").update(data).digest("hex"), expected, path);
  return data;
}

for (const [version, seal] of Object.entries(seals)) {
  const root = fileURLToPath(new URL("../benchmark/" + version, import.meta.url));
  assert(lstatSync(root).isDirectory(), root);
  const manifest = checkFile(join(root, "SHA256SUMS"), seal);
  const files = ["SHA256SUMS"];
  for (const line of manifest.toString().trimEnd().split("\n")) {
    const [sha, name] = line.split("  ");
    files.push(name);
    checkFile(join(root, name), sha);
  }
  assert.deepEqual(readdirSync(root).sort(), files.sort(), root);
  console.log("benchmark", version, "frozen:", seal);
}
