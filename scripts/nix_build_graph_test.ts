// Cache boundaries of the Nix build: edits to the browser lab, docs and SQL tests
// must leave the native extension's derivation alone; Rust edits must change it.
import { $ } from "bun";
import { appendFile, cp, mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const copy = await mkdtemp(join(tmpdir(), "nix-build-graph-"));

async function drvPath(): Promise<string> {
  return (await $`nix eval --raw ${`path:${copy}#default.drvPath`}`.quiet().text()).trim();
}

async function drvAfterEditing(file: string, text: string): Promise<string> {
  const path = join(copy, file);
  const original = await Bun.file(path).text();
  await appendFile(path, text);
  const result = await drvPath();
  await Bun.write(path, original);
  return result;
}

try {
  // Tracked and new files, without ignored build output.
  const files = (await $`git -C ${root} ls-files -z --cached --others --exclude-standard`.text())
    .split("\0")
    .filter((file) => file && file !== "extension-ci-tools");
  for (const file of files) {
    await mkdir(dirname(join(copy, file)), { recursive: true });
    await cp(join(root, file), join(copy, file));
  }

  const before = await drvPath();
  for (const [file, text] of [
    ["web/src/main.ts", "\n// edit\n"],
    ["README.md", "\nedit\n"],
    ["tests/integration.sh", "\n# edit\n"],
  ]) {
    if ((await drvAfterEditing(file, text)) !== before) {
      throw new Error(`editing ${file} rebuilds the native extension`);
    }
  }
  if ((await drvAfterEditing("crates/duckdb-motorsport-telemetry/src/lib.rs", "\n// edit\n")) === before) {
    throw new Error("editing the Rust source does not rebuild the native extension");
  }
  console.log("Nix cache boundaries hold");
} finally {
  await rm(copy, { recursive: true, force: true });
}
