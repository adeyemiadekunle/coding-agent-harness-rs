// Measures a released kestrel program for the numbers at the top of the page, and writes release.json.
//   npm run measure -- /path/to/kestrel
import { spawnSync } from "node:child_process";
import { mkdtempSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { arch, cpus, platform, tmpdir } from "node:os";
import { join } from "node:path";

const program = realpathSync(process.argv[2] ?? "");
const folder = mkdtempSync(join(tmpdir(), "kestrel-measure-"));
const env = { PATH: process.env.PATH, HOME: folder, KESTREL_CREDENTIAL_STORE: "file" };

/** A whole session: it starts, reads its settings and skills, waits for you, and quits. */
function session(): number {
  const start = performance.now();
  const run = spawnSync(program, ["--model", "mock://demo", "repl"], { cwd: folder, env, input: "/quit\n" });
  if (run.status !== 0) throw new Error(`kestrel failed: ${run.stderr}`);
  return performance.now() - start;
}

try {
  const version = String(spawnSync(program, ["--version"], { env }).stdout).trim().split(" ").pop();
  // The first runs also wait for the disk.
  for (let i = 0; i < 5; i++) session();
  const times = Array.from({ length: 50 }, session).sort((a, b) => a - b);
  const release = {
    version,
    sizeMiB: Number((statSync(program).size / 1024 ** 2).toFixed(1)),
    startMs: Math.ceil(times[25]),
    measuredOn: `${platform() === "darwin" ? "macOS" : platform()} ${arch()}, ${cpus()[0].model}`,
  };
  writeFileSync(new URL("release.json", import.meta.url), `${JSON.stringify(release, null, 2)}\n`);
  console.log(release, `slowest ${times[49].toFixed(1)} ms, fastest ${times[0].toFixed(1)} ms`);
} finally {
  rmSync(folder, { recursive: true, force: true });
}
