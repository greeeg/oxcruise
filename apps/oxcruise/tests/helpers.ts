import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach } from "vitest";

export const root = join(dirname(fileURLToPath(import.meta.url)), "..");
export const fixtures = join(root, "tests/fixtures");

const tempDirs: string[] = [];

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    rmSync(dir, { recursive: true, force: true });
  }
});

/** Fails with an actionable message instead of an obscure loader error. */
export async function loadNative() {
  try {
    return await import("../src-js/bindings.js");
  } catch (e) {
    throw new Error(
      `the native addon is not built (${e instanceof Error ? e.message : e}); run \`pnpm build:binding:debug\` in apps/oxcruise`,
      { cause: e },
    );
  }
}

export interface CliOutput {
  code: number;
  stdout: string;
  stderr: string;
}

/** Runs the CLI in-process through the real napi addon and the real JS host. */
export async function runCli(cwd: string, args: string[]): Promise<CliOutput> {
  const { runCaptured } = await loadNative();
  const { createHost } = await import("../src-js/host.ts");
  const host = createHost();
  const argv = ["--cwd", cwd, ...args];
  const r = await runCaptured(
    argv,
    (req) => host.loadPlugin(req),
    (req) => host.runRules(req),
    (req) => host.renderReport(req),
    (path) => host.loadJsConfig(path),
  );
  const scrub = (s: string) =>
    s
      .replaceAll(cwd, "<cwd>")
      .split("\n")
      .filter((l) => !l.startsWith("finished in"))
      .join("\n");
  return { code: r.exitCode, stdout: scrub(r.stdout), stderr: scrub(r.stderr) };
}

/** A throwaway project directory, automatically cleaned up after each test. */
export function project(files: Record<string, string>): string {
  const dir = mkdtempSync(join(tmpdir(), "oxcruise-e2e-"));
  tempDirs.push(dir);
  for (const [path, content] of Object.entries(files)) {
    const full = join(dir, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, content);
  }
  return dir;
}

/** Initialize a git repository with an initial commit in `dir`. */
export function initGitRepo(dir: string): void {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "test",
    GIT_AUTHOR_EMAIL: "test@example.com",
    GIT_COMMITTER_NAME: "test",
    GIT_COMMITTER_EMAIL: "test@example.com",
  };
  execFileSync("git", ["init", "-q"], { cwd: dir, env });
  execFileSync("git", ["config", "commit.gpgsign", "false"], { cwd: dir, env });
  execFileSync("git", ["add", "."], { cwd: dir, env });
  execFileSync("git", ["commit", "-q", "-m", "init"], { cwd: dir, env });
}

export const nativeBuilt = existsSync(
  join(
    root,
    "src-js",
    `oxcruise.${process.platform === "linux" ? "linux" : process.platform}-${process.arch}-${process.platform === "linux" ? "gnu" : ""}.node`.replace(
      /-$/,
      "",
    ),
  ),
);
