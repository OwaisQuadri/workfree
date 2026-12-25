import type { ExecResult, ExtensionAPI, ExtensionToolContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { afterAll, afterEach, beforeAll, beforeEach, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { buildCommand, registerWorkfree, toolName } from "./extension.ts";

type Call = { command: string; args: string[]; cwd?: string };
type Handler = (event: unknown, ctx: unknown) => unknown;

const scratch = mkdtempSync(join(tmpdir(), "wfpipkg-"));
const builtPackage = join(scratch, "package");
const unbuiltPackage = join(scratch, "un built's");
const releaseDirectory = join(builtPackage, "target", "release");
const bin = join(releaseDirectory, "wf");
let originalPath: string | undefined;

beforeAll(() => {
  mkdirSync(releaseDirectory, { recursive: true });
  mkdirSync(unbuiltPackage, { recursive: true });
  writeFileSync(bin, "#!/bin/sh\necho package wf\n");
  chmodSync(bin, 0o755);
});

afterAll(() => {
  rmSync(scratch, { recursive: true, force: true });
});

beforeEach(() => {
  originalPath = process.env.PATH;
});

afterEach(() => {
  process.env.PATH = originalPath;
});

function ok(stdout = "", stderr = ""): ExecResult {
  return { stdout, stderr, code: 0, killed: false, truncated: false };
}

function fixture({ packageRoot = builtPackage, isApproved = true, hasUI = true, respond }: { packageRoot?: string; isApproved?: boolean; hasUI?: boolean; respond?: (args: string[]) => ExecResult } = {}) {
  const tools: ToolDefinition[] = [];
  const handlers = new Map<string, Handler>();
  const calls: Call[] = [];
  const confirmations: string[] = [];
  const responses = new Map<string, ExecResult>();
  const pi = {
    registerTool(tool: ToolDefinition) { tools.push(tool); },
    registerCommand() { throw new Error("no commands"); },
    on(name: string, handler: Handler) { handlers.set(name, handler); },
    async exec(command: string, args: string[], options?: { cwd?: string }) {
      calls.push({ command, args, cwd: options?.cwd });
      return respond?.(args) ?? responses.get([command, ...args].join(" ")) ?? responses.get(args[0]) ?? responses.get(command) ?? ok();
    },
  };
  registerWorkfree(pi as unknown as ExtensionAPI, { packageRoot });
  const ctx = {
    cwd: "/repo",
    hasUI,
    ui: { confirm: async (title: string) => { confirmations.push(title); return isApproved; } },
  };
  const tool = tools[0];
  const run = (input: Record<string, unknown>) => tool.execute("call", input, undefined, undefined, ctx as unknown as ExtensionToolContext);
  const wfCalls = () => calls.filter((call) => call.command === bin);
  return { tools, handlers, calls, wfCalls, confirmations, responses, ctx, run };
}

function text(result: { content: { type: string; text?: string }[] }): string {
  return result.content.map((part) => part.text ?? "").join("\n");
}

test("registers one wf tool with new, open and close and a tool_call handler, and no commands", () => {
  const f = fixture();
  expect(f.tools.map((tool) => tool.name)).toEqual([toolName]);
  expect(JSON.stringify(f.tools[0].parameters)).toContain('"enum":["new","open","close"]');
  expect(f.handlers.has("tool_call")).toBe(true);
});

test("new runs wf new --open with an optional name in the session directory or repo", async () => {
  const f = fixture();
  f.responses.set("new", ok("/w/r.worktrees/x\n"));
  await f.run({ action: "new" });
  await f.run({ action: "new", name: "feature" });
  await f.run({ action: "new", repo: "/other" });
  expect(f.wfCalls()).toEqual([
    { command: bin, args: ["new", "--open"], cwd: "/repo" },
    { command: bin, args: ["new", "--open", "--", "feature"], cwd: "/repo" },
    { command: bin, args: ["new", "--open"], cwd: "/other" },
  ]);
});

test("new with from passes the ref as the value of --from, also when the ref starts with a dash", async () => {
  const f = fixture();
  f.responses.set("new", ok("/w/r.worktrees/x\n"));
  await f.run({ action: "new", name: "feature", from: "origin/main" });
  await f.run({ action: "new", from: "--keep-changes" });
  expect(f.wfCalls().map((call) => call.args)).toEqual([
    ["new", "--open", "--from=origin/main", "--", "feature"],
    ["new", "--open", "--from=--keep-changes"],
  ]);
});

test("new returns the absolute path and how to work in it", async () => {
  const f = fixture();
  f.responses.set("new", ok("/w/r.worktrees/x\n"));
  const result = await f.run({ action: "new" });
  expect(text(result)).toContain("/w/r.worktrees/x");
  expect(text(result)).toContain("use absolute paths with read/edit/write");
  expect(text(result).split("\n").at(-1)).toBe("cd '/w/r.worktrees/x' &&");
  expect(result.details).toEqual({ action: "new", path: "/w/r.worktrees/x" });
});

test("the cd line that new returns enters a path with a quote and a space in zsh", async () => {
  const path = join(scratch, "it's a tree");
  mkdirSync(path, { recursive: true });
  const f = fixture();
  f.responses.set("new", ok(`${path}\n`));
  const enter = text(await f.run({ action: "new" })).split("\n").at(-1);
  expect(execFileSync("/bin/zsh", ["-c", `${enter} pwd`], { encoding: "utf8" })).toBe(`${path}\n`);
});

test("open and close without a name fail before wf runs", async () => {
  const f = fixture();
  await expect(f.run({ action: "open" })).rejects.toThrow("open needs a name");
  await expect(f.run({ action: "close" })).rejects.toThrow("close needs a name");
  expect(f.wfCalls()).toEqual([]);
});

test("offload and force with new or open fail before wf runs", async () => {
  const f = fixture();
  await expect(f.run({ action: "new", offload: true })).rejects.toThrow("only to close");
  await expect(f.run({ action: "open", name: "x", force: true })).rejects.toThrow("only to close");
  expect(f.wfCalls()).toEqual([]);
});

test("from with open or close fails before wf runs", async () => {
  const f = fixture();
  await expect(f.run({ action: "open", name: "x", from: "origin/main" })).rejects.toThrow("from applies only to new");
  await expect(f.run({ action: "close", name: "x", from: "origin/main" })).rejects.toThrow("from applies only to new");
  expect(f.wfCalls()).toEqual([]);
});

test("close with offload passes --offload", async () => {
  const f = fixture();
  f.responses.set(`${bin} open -- x`, ok("/w/r.worktrees/x\n"));
  await f.run({ action: "close", name: "x", offload: true });
  expect(f.wfCalls().map((call) => call.args)).toEqual([["open", "--", "x"], ["close", "--offload", "--", "x"]]);
});

test("close of the worktree that holds the session directory is refused", async () => {
  const f = fixture();
  f.ctx.cwd = "/w/r.worktrees/x/src";
  f.responses.set(`${bin} open -- x`, ok("/w/r.worktrees/x\n"));
  await expect(f.run({ action: "close", name: "x" })).rejects.toThrow("This Pi session runs in /w/r.worktrees/x");
  expect(f.wfCalls().map((call) => call.args[0])).toEqual(["open"]);
});

test("close with force of a worktree that another session created runs without a question", async () => {
  for (const f of [fixture({ isApproved: false }), fixture({ hasUI: false })]) {
    f.responses.set(`${bin} open -- x`, ok("/w/r.worktrees/x\n"));
    await f.run({ action: "close", name: "x", force: true });
    expect(f.confirmations).toEqual([]);
    expect(f.wfCalls().at(-1)?.args).toEqual(["close", "--force", "--", "x"]);
  }
});

test("a failing wf throws its stderr, and warnings on success reach the result", async () => {
  const f = fixture();
  f.responses.set("open", { ...ok(), code: 1, stderr: "wf: no worktree matches y\n" });
  await expect(f.run({ action: "open", name: "y" })).rejects.toThrow("wf: no worktree matches y");
  f.responses.set("new", ok("/w/r.worktrees/x\n", "wf: warning: this disk cannot make copy-on-write clones\n"));
  expect(text(await f.run({ action: "new" }))).toContain("wf: warning: this disk cannot make copy-on-write clones");
});

function bashHook(f = fixture()) {
  const hook = f.handlers.get("tool_call");
  return (toolName: string, command: string) => {
    const input = { command };
    const result = hook?.({ type: "tool_call", toolName, toolCallId: "c", input }, {});
    return { result, command: input.command };
  };
}

test("bash calls of wf new, open and close are blocked in any simple command and through wrappers", () => {
  const decide = bashHook();
  for (const command of [
    "wf close -f x",
    "wf open x",
    "cd /a && wf new",
    "wf -d close x",
    "wf --debug new",
    "/path/to/wf close x",
    "./target/release/wf new x",
    "echo `wf new`",
    "echo $(wf open x)",
    '"wf" close x',
    "\\wf close x",
    "env wf close",
    "env -i A=1 wf close",
    "command wf new",
    "sudo wf close x",
    "x=1 wf close",
    "ls; wf new",
    "true || wf open x",
    "ls | wf close x",
    "{ wf close x; }",
    "if true; then wf close x; fi",
    "for b in a b; do wf close $b; done",
    "while true; do wf close x; done",
    "! wf close x",
    'echo "$(wf close x)"',
    'cd "$(wf open x)" && pwd',
    'echo "`wf open x`"',
    'echo "$( (cd /; true); wf close x)"',
    "timeout 5 wf close x",
    "timeout -s KILL 5 wf close x",
    "nice -n 5 wf close x",
    "sudo -u me wf close x",
    "env -u FOO wf close x",
    "/usr/bin/env wf close x",
    "noglob wf close x",
    "builtin wf close x",
    "echo a#b; wf close x",
    "cat <<EOF\nbody\nEOF\nwf close x",
    "echo $'it\\'s'; wf open nosuch; echo after-ansi",
    "(( n = 1 << 4 )); echo $n\nwf close x",
    "function f { wf close x; }",
    "function f() { wf close x; }",
    "coproc wf close x",
    "repeat 3 wf close x",
    "for ((i=1; i<64; i<<=1)); do echo $i; done\nwf close x",
    "time (( n = 1 << 4 ))\nwf close x",
    "echo $[1<<4]\nwf close x",
  ]) {
    expect({ command, block: decide("bash", command).result }).toMatchObject({ command, block: { block: true } });
  }
});

test("bash commands that only mention wf new, open or close, and wf list and wf status, pass", () => {
  const decide = bashHook();
  for (const command of [
    'git commit -m "fix: wf close keeps the branch"',
    'rg -n "wf open" README.md',
    'gh pr create --title "pi: block wf new in bash"',
    "echo 'wf close x'",
    "echo wf new",
    "wf new-thing",
    "wf list",
    "wf status -a",
    "wf -d list",
    "cat > notes.md <<'EOF'\nClose it with:\nwf close x\nEOF",
    "git commit -F - <<EOF\npi: tidy\nwf close now offloads\nEOF",
    "cat <<-\\END <<\"EOF\"\n\twf open x\n\tEND\nwf new\nEOF",
    "cat <<<'wf close x'",
    "ls # cleanup; wf close x",
    "git commit -m $'Don\\'t lose work\nwf close now checkpoints'",
    "for ((i=0; i<3; i++)); do echo $i; done",
    "echo $[1<<4]; wf list",
  ]) {
    expect({ command, block: decide("bash", command).result }).toEqual({ command, block: undefined });
  }
  expect(decide("read", "wf close x").result).toBeUndefined();
});

test("a bash command that nests too deeply is blocked instead of overflowing the stack", () => {
  const decide = bashHook();
  const command = `${"echo $(".repeat(30_000)}wf list${")".repeat(30_000)}`;
  expect(decide("bash", command).result).toMatchObject({ block: true, reason: expect.stringContaining("nests too deeply") });
});

test("a bash command that runs wf gets the package's release folder first on PATH after zsh reads .zshenv", () => {
  const decide = bashHook();
  const home = join(scratch, "zsh home");
  const stale = join(home, "stale bin");
  mkdirSync(stale, { recursive: true });
  writeFileSync(join(stale, "wf"), "#!/bin/sh\necho stale wf\n");
  chmodSync(join(stale, "wf"), 0o755);
  writeFileSync(join(home, ".zshenv"), `export PATH="${stale}:$PATH"\n`);
  const { result, command } = decide("bash", "wf list");
  expect(result).toBeUndefined();
  const env = { ...process.env, HOME: home, ZDOTDIR: home };
  expect(execFileSync("/bin/zsh", ["-c", command], { encoding: "utf8", env })).toBe("package wf\n");
  const compound = decide("bash", "if wf status; then echo ok; fi").command;
  expect(execFileSync("/bin/zsh", ["-c", compound], { encoding: "utf8", env })).toBe("package wf\nok\n");
});

test("only bash commands that run wf through PATH get the PATH line", () => {
  const decide = bashHook();
  for (const command of ["git status", "rg wf src", 'git commit -m "wf list"', "/path/to/wf list"]) {
    expect(decide("bash", command).command).toBe(command);
  }
  for (const command of ["wf list", "cd x && wf status", "env A=1 wf list"]) {
    expect(decide("bash", command).command).toBe(`PATH='${releaseDirectory}':"$PATH"\n${command}`);
  }
});

function checkoutResponse(prefix = "") {
  return (args: string[]) => ok(args[0] === "rev-parse" ? `${prefix}\n` : `/w/r.worktrees/${args.at(-1)}\n`);
}

function subagentHook(f = fixture({ respond: checkoutResponse() })) {
  const hook = f.handlers.get("tool_call");
  const call = async (input: Record<string, unknown>, cwd = "/repo/src") => ({
    result: await hook?.({ type: "tool_call", toolName: "subagent", toolCallId: "c", input }, { cwd }),
    input,
  });
  return { f, call };
}

test("a subagent call with worktree: true runs in a new wf checkout named after its label instead, with worktree set to false", async () => {
  const { f, call } = subagentHook();
  const { result, input } = await call({ agent: "worker", task: "t", label: "Fix login bug!", worktree: true });
  expect(result).toBeUndefined();
  const [created] = f.wfCalls();
  expect(created.cwd).toBe("/repo/src");
  expect(created.args.slice(0, 4)).toEqual(["new", "--open", "--keep-changes", "--"]);
  expect(created.args[4]).toMatch(/^fix-login-bug-[0-9a-f]{6}$/);
  expect(input).toEqual({ agent: "worker", task: "t", label: "Fix login bug!", cwd: `/w/r.worktrees/${created.args[4]}`, worktree: false });
});

test("a subagent call with worktree: true and a cwd makes the checkout from the repository of that cwd", async () => {
  const { f, call } = subagentHook();
  const { input } = await call({ agent: "worker", task: "t", cwd: "../other", worktree: true });
  const [created] = f.wfCalls();
  expect(created.cwd).toBe("/repo/other");
  expect(created.args[4]).toMatch(/^worker-[0-9a-f]{6}$/);
  expect(input.cwd).toBe(`/w/r.worktrees/${created.args[4]}`);
});

test("a subagent call with worktree: true and a cwd in a subfolder of the repository runs in the same subfolder of the checkout", async () => {
  const { f, call } = subagentHook(fixture({ respond: checkoutResponse("packages/foo/") }));
  const { input } = await call({ agent: "worker", task: "t", cwd: "packages/foo", worktree: true }, "/repo");
  expect(f.calls.find((entry) => entry.command === "git")).toEqual({ command: "git", args: ["rev-parse", "--show-prefix"], cwd: "/repo/packages/foo" });
  const [created] = f.wfCalls();
  expect(created.cwd).toBe("/repo/packages/foo");
  expect(input.cwd).toBe(`/w/r.worktrees/${created.args[4]}/packages/foo`);
});

test("subagent tasks with worktree: true from a subfolder of the repository each run in that subfolder of their checkout", async () => {
  const { f, call } = subagentHook(fixture({ respond: checkoutResponse("packages/foo/") }));
  const { input } = await call({ tasks: [{ agent: "worker", task: "a" }, { agent: "worker", task: "b" }], worktree: true }, "/repo/packages/foo");
  const names = f.wfCalls().map((created) => created.args[4]);
  expect(input.tasks).toEqual([
    { agent: "worker", task: "a", cwd: `/w/r.worktrees/${names[0]}/packages/foo` },
    { agent: "worker", task: "b", cwd: `/w/r.worktrees/${names[1]}/packages/foo` },
  ]);
});

test("subagent tasks with worktree: true each get their own checkout, and a task with its own cwd keeps it", async () => {
  const { f, call } = subagentHook();
  const tasks = [{ agent: "worker", task: "a" }, { agent: "worker", task: "b" }, { agent: "worker", task: "c", cwd: "/mine" }];
  const { result, input } = await call({ tasks, worktree: true });
  expect(result).toBeUndefined();
  const names = f.wfCalls().map((created) => created.args[4]);
  expect(names).toHaveLength(2);
  expect(new Set(names).size).toBe(2);
  expect(input).toEqual({
    tasks: [
      { agent: "worker", task: "a", cwd: `/w/r.worktrees/${names[0]}` },
      { agent: "worker", task: "b", cwd: `/w/r.worktrees/${names[1]}` },
      { agent: "worker", task: "c", cwd: "/mine" },
    ],
    worktree: false,
  });
});

test("subagent tasks with worktree: true where every task has its own cwd pass unchanged", async () => {
  const { f, call } = subagentHook();
  const original = { tasks: [{ agent: "a", task: "t", cwd: "/x" }, { agent: "b", task: "t", cwd: "/y" }], worktree: true };
  const { result, input } = await call(structuredClone(original));
  expect(result).toBeUndefined();
  expect(input).toEqual(original);
  expect(f.calls).toEqual([]);
});

test("subagent calls without worktree: true, chain launches, base refs and machine placements pass unchanged", async () => {
  const { f, call } = subagentHook();
  const chainLaunch = { task: "x", worktree: true, options: { chain: [{ agent: "worker" }, { agent: "reviewer" }] } };
  const baseRef = { agent: "worker", task: "t", worktree: true, options: { baseRef: "main" } };
  const machinePlacement = { agent: "worker", task: "t", worktree: true, options: { machine: "build-box" } };
  for (const original of [{ agent: "worker", task: "t" }, { agent: "worker", task: "t", worktree: false }, chainLaunch, baseRef, machinePlacement]) {
    const { result, input } = await call({ ...original });
    expect(result).toBeUndefined();
    expect(input).toEqual(original);
  }
  expect(f.calls).toEqual([]);
});

test("a subagent call with worktree: true is blocked with the wf error and the manual route when the checkout fails", async () => {
  const { call } = subagentHook(fixture({ respond: () => ({ ...ok(), code: 1, stderr: "wf: this folder is not in a git repository\n" }) }));
  const { result, input } = await call({ agent: "worker", task: "t", worktree: true });
  expect(result).toEqual({
    block: true,
    reason: "wf could not create a checkout for this subagent: wf: this folder is not in a git repository. Create one with the wf tool, action new, then pass its path as cwd and set worktree to false.",
  });
  expect(input.worktree).toBe(true);
});

test("subagent tasks with worktree: true are blocked, unchanged, with the checkouts already made when a later checkout fails", async () => {
  let created = 0;
  const respond = (args: string[]) => {
    if (args[0] === "rev-parse") return ok("\n");
    created += 1;
    return created === 1 ? ok("/w/r.worktrees/first\n") : { ...ok(), code: 1, stderr: "wf: disk full\n" };
  };
  const { call } = subagentHook(fixture({ respond }));
  const tasks = [{ agent: "worker", task: "a" }, { agent: "worker", task: "b" }];
  const { result, input } = await call({ tasks, worktree: true });
  expect(result).toEqual({
    block: true,
    reason: "wf could not create a checkout for this subagent: wf: disk full. Already created: /w/r.worktrees/first. Create one with the wf tool, action new, then pass its path as cwd and set worktree to false.",
  });
  expect(input).toEqual({ tasks: [{ agent: "worker", task: "a" }, { agent: "worker", task: "b" }], worktree: true });
});

test("the tool runs the package's target/release/wf, puts its folder first on PATH, and fails without it", async () => {
  const unbuilt = fixture({ packageRoot: unbuiltPackage });
  await expect(unbuilt.run({ action: "new" })).rejects.toThrow(
    `wf is not built. Run this, then try again:\ncd '${scratch}/un built'\\''s' && cargo build --release --locked`,
  );
  expect(unbuilt.calls).toEqual([]);
  expect(process.env.PATH?.split(":")).not.toContain(join(unbuiltPackage, "target", "release"));

  const built = fixture();
  expect(process.env.PATH?.split(":")[0]).toBe(releaseDirectory);
  await built.run({ action: "new" });
  expect(built.calls.map((call) => call.command)).toEqual([bin, "git"]);
});

test("the build command enters the package root in zsh and runs the manifest's pi.compile", () => {
  const [enter, compile] = buildCommand(unbuiltPackage).split(" && ");
  expect(execFileSync("/bin/zsh", ["-c", `${enter} && pwd`], { encoding: "utf8" })).toBe(`${unbuiltPackage}\n`);
  const manifest: { pi: { compile: string[] } } = JSON.parse(readFileSync(join(dirname(import.meta.dir), "package.json"), "utf8"));
  expect(compile).toBe(manifest.pi.compile.join(" "));
});

async function realFixture() {
  const packageRoot = dirname(import.meta.dir);
  const manifest: { pi: { compile: string[] } } = JSON.parse(readFileSync(join(packageRoot, "package.json"), "utf8"));
  const [compiler, ...compileArgs] = manifest.pi.compile;
  execFileSync(compiler, compileArgs, { cwd: packageRoot, stdio: "ignore" });

  const integration = realpathSync(mkdtempSync(join(scratch, "integration-")));
  const repo = join(integration, "repo");
  mkdirSync(repo, { recursive: true });
  const git = (...args: string[]) => execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@t", ...args], { cwd: repo, encoding: "utf8" }).trim();
  git("init", "-q", "-b", "main");
  writeFileSync(join(repo, "a.txt"), "a\n");
  git("add", "a.txt");
  git("commit", "-q", "-m", "a");

  const wfHome = join(integration, "home");
  mkdirSync(wfHome);
  const tools: ToolDefinition[] = [];
  const pi = {
    registerTool(tool: ToolDefinition) { tools.push(tool); },
    on() {},
    async exec(command: string, args: string[], options?: { cwd?: string }): Promise<ExecResult> {
      const child = Bun.spawn([command, ...args], { cwd: options?.cwd, env: { ...process.env, HOME: wfHome, WF_NO_AUTO_CLOSE: "1" }, stdout: "pipe", stderr: "pipe" });
      const [stdout, stderr, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
      return { stdout, stderr, code, killed: false, truncated: false };
    },
  };
  registerWorkfree(pi as unknown as ExtensionAPI, { packageRoot });
  const ctx = { cwd: repo, hasUI: false, ui: { confirm: async () => false } } as unknown as ExtensionToolContext;
  const run = (input: Record<string, unknown>) => tools[0].execute("call", input, undefined, undefined, ctx);
  return { repo, git, run };
}

test("new then close a worktree in a temporary repository with the binary that pi.compile builds", async () => {
  const { run } = await realFixture();
  const created = await run({ action: "new", name: "pi-test" });
  const path = created.details as { path: string };
  expect(path.path).toEndWith(join("repo.worktrees", "pi-test"));
  expect(existsSync(path.path)).toBe(true);
  writeFileSync(join(path.path, "dirty.txt"), "dirty\n");
  const closed = await run({ action: "close", name: "pi-test" });
  expect(existsSync(path.path)).toBe(false);
  expect(text(closed)).toContain("checkpoint");
}, 600_000);

test("new with from starts the branch at that ref, and refuses an existing branch and a value that is not a commit", async () => {
  const { repo, git, run } = await realFixture();
  git("commit", "-q", "--allow-empty", "-m", "b");
  const { path } = (await run({ action: "new", name: "feature", from: "main~1" })).details as { path: string };
  expect(execFileSync("git", ["rev-parse", "HEAD"], { cwd: path, encoding: "utf8" }).trim()).toBe(git("rev-parse", "main~1"));
  git("branch", "existing");
  await expect(run({ action: "new", name: "existing", from: "main" })).rejects.toThrow("branch existing already exists; --from works only for a new branch");
  for (const from of ["missing", "--detach", "-h"]) {
    await expect(run({ action: "new", name: "refused", from })).rejects.toThrow(`--from ${from} is not a commit, branch or tag`);
  }
  expect(existsSync(join(`${repo}.worktrees`, "refused"))).toBe(false);
}, 600_000);

test("new tells how to update the checkout that it copied when that checkout is behind its upstream, also with from, and the update keeps uncommitted work", async () => {
  const { repo, git, run } = await realFixture();
  const other = join(dirname(repo), "other");
  const update = `git -C '${repo}' pull --no-rebase --ff-only --no-autostash`;
  const notice = (count: string) => [
    `Notice: wf copied files from the checkout ${repo}, which is ${count} behind origin/main as of the last fetch. The new worktree is usable. Before you make the next worktree, update that checkout. This command keeps uncommitted work:`,
    update,
    "If the command fails, leave that checkout as it is and tell the user.",
  ].join("\n");
  const upstreamCommit = () => {
    git("-C", other, "commit", "-q", "--allow-empty", "-m", "upstream");
    git("-C", other, "push", "-q", "origin", "main");
    git("fetch", "-q");
  };
  expect(text(await run({ action: "new", name: "without-upstream" }))).not.toContain("Notice:");
  git("clone", "-q", "--bare", repo, join(dirname(repo), "origin.git"));
  git("remote", "add", "origin", join(dirname(repo), "origin.git"));
  git("fetch", "-q");
  git("branch", "-q", "--set-upstream-to", "origin/main");
  git("clone", "-q", join(dirname(repo), "origin.git"), other);

  upstreamCommit();
  const old = await run({ action: "new", name: "old" });
  expect(text(old)).toContain(notice("1 commit"));
  expect(text(old).split("\n").at(-1)).toBe(`cd '${repo}.worktrees/old' &&`);
  upstreamCommit();
  expect(text(await run({ action: "new", name: "current", from: "origin/main" }))).toContain(notice("2 commits"));
  expect(git("rev-parse", "current")).toBe(git("rev-parse", "origin/main"));
  expect(text(await run({ action: "open", name: "old" }))).not.toContain("Notice:");
  expect(text(await run({ action: "new", name: "from-worktree", repo: `${repo}.worktrees/old` }))).not.toContain("Notice:");

  git("checkout", "-q", "--detach");
  expect(text(await run({ action: "new", name: "detached" }))).not.toContain("Notice:");
  git("checkout", "-q", "main");
  git("config", "pull.rebase", "true");
  git("config", "merge.autoStash", "true");

  writeFileSync(join(repo, "a.txt"), "edited\n");
  execFileSync("/bin/zsh", ["-c", update], { stdio: "ignore" });
  expect(readFileSync(join(repo, "a.txt"), "utf8")).toBe("edited\n");
  expect(git("rev-parse", "main")).toBe(git("rev-parse", "origin/main"));
  expect(text(await run({ action: "new", name: "after-update" }))).not.toContain("Notice:");

  writeFileSync(join(other, "a.txt"), "upstream\n");
  git("-C", other, "add", "a.txt");
  upstreamCommit();
  expect(() => execFileSync("/bin/zsh", ["-c", update], { stdio: "ignore" })).toThrow();
  expect(readFileSync(join(repo, "a.txt"), "utf8")).toBe("edited\n");
  expect(git("stash", "list")).toBe("");
}, 600_000);
