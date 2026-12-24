import { Bash, InMemoryFs } from "just-bash/browser";

export type Files = Map<string, string>;
export interface ToolResult {
  is_error: boolean;
  content: string;
}
export interface Change {
  path: string;
  before?: string;
  after?: string;
}

export const ROOT = "/workspace";
const MAX_OUTPUT = 16_000;

/** A small project in memory. Nothing here can reach the files of your computer. */
export class Workspace {
  private readonly fs: InMemoryFs;
  private readonly shell: Bash;

  constructor(files: Record<string, string>) {
    const entries = Object.entries(files).map(([path, content]) => [
      `${ROOT}/${path}`,
      { content, mode: path.endsWith(".sh") ? 0o755 : 0o644 },
    ]);
    this.fs = new InMemoryFs(Object.fromEntries(entries));
    this.shell = new Bash({ fs: this.fs, cwd: ROOT, env: { HOME: ROOT } });
  }

  async files(): Promise<Files> {
    const files: Files = new Map();
    for (const path of this.fs.getAllPaths().sort()) {
      if (!path.startsWith(`${ROOT}/`)) continue;
      if ((await this.fs.lstat(path)).isFile) {
        files.set(path.slice(ROOT.length + 1), await this.fs.readFile(path));
      }
    }
    return files;
  }

  /** Makes the project match `next`, and leaves alone what is the same already. */
  async write(next: Files): Promise<void> {
    for (const { path, after } of compare(await this.files(), next)) {
      if (after === undefined) {
        await this.fs.rm(`${ROOT}/${path}`, { force: true });
        continue;
      }
      const full = `${ROOT}/${path}`;
      const mode = (await this.fs.exists(full)) ? (await this.fs.stat(full)).mode : undefined;
      await this.fs.writeFile(full, after);
      if (mode !== undefined) await this.fs.chmod(full, mode);
    }
  }

  async run(command: string, signal?: AbortSignal): Promise<ToolResult> {
    const { stdout, stderr, exitCode } = await this.shell.exec(command, { signal });
    const output = [stdout, stderr].map((text) => text.trimEnd()).filter(Boolean).join("\n");
    const status = exitCode === 0 ? "" : `${output ? "\n" : ""}exit code ${exitCode}`;
    return { is_error: exitCode !== 0, content: shorten(output) + status || "(no output)" };
  }
}

export function compare(before: Files, after: Files): Change[] {
  const paths = [...new Set([...before.keys(), ...after.keys()])].sort();
  return paths
    .filter((path) => before.get(path) !== after.get(path))
    .map((path) => ({ path, before: before.get(path), after: after.get(path) }));
}

export function shorten(text: string): string {
  if (text.length <= MAX_OUTPUT) return text;
  const half = MAX_OUTPUT / 2;
  return `${text.slice(0, half)}\n… ${text.length - MAX_OUTPUT} characters left out …\n${text.slice(-half)}`;
}
