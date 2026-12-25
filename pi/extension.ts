import { StringEnum } from "@earendil-works/pi-ai";
import { isToolCallEventType, type ExecResult, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { randomBytes } from "node:crypto";
import { existsSync, realpathSync } from "node:fs";
import { basename, delimiter, dirname, isAbsolute, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Type } from "typebox";

export const toolName = "wf";

const parameters = Type.Object({
  action: StringEnum(["new", "open", "close"] as const),
  name: Type.Optional(Type.String({ description: "new: branch name. open and close: branch or folder name." })),
  repo: Type.Optional(Type.String({ description: "Absolute path inside the repository. Default: the session directory." })),
  from: Type.Optional(Type.String({ description: "new only: the ref where the new branch starts, such as origin/main. Run git fetch first. Default: the commit of the current checkout." })),
  offload: Type.Optional(Type.Boolean({ description: "close only: push the branch and delete it locally." })),
  force: Type.Optional(Type.Boolean({ description: "close only: discard uncommitted work. Closes without a question. Say in your report what you closed and why." })),
});

const binaryName = "wf";
const worktreeActions = new Set(["new", "open", "close"]);
const reservedWords = new Set(["{", "}", "!", "if", "then", "else", "elif", "do", "while", "until", "coproc"]);
const arithmeticLeaders = new Set(["for", "time", "select"]);
const commandWrappers = new Map<string, string[]>([
  ["builtin", []],
  ["command", []],
  ["env", ["-u", "-C", "-S"]],
  ["exec", ["-a"]],
  ["function", []],
  ["nice", ["-n"]],
  ["noglob", []],
  ["nohup", []],
  ["repeat", []],
  ["sudo", ["-u", "-g", "-C", "-D", "-h", "-p", "-U"]],
  ["time", []],
  ["timeout", ["-s", "-k"]],
]);
const wrappersWithOperand = new Set(["function", "repeat", "timeout"]);
const maxNesting = 200;
const subagentToolName = "subagent";

type SubagentTask = { agent?: string; label?: string; cwd?: string };
type SubagentInput = SubagentTask & { worktree?: boolean; tasks?: SubagentTask[]; workflow?: unknown; chain?: unknown; action?: unknown; options?: { machine?: unknown; baseRef?: unknown; chain?: unknown } };

type Heredoc = { delimiter: string; isTabStripped: boolean };

function isAssignment(word: string): boolean {
  return /^[A-Za-z_]\w*=/.test(word);
}

function skipHeredoc(script: string, start: number, { delimiter, isTabStripped }: Heredoc): number {
  let lineStart = start;
  while (lineStart < script.length) {
    const newline = script.indexOf("\n", lineStart);
    const lineEnd = newline === -1 ? script.length : newline;
    const line = script.slice(lineStart, lineEnd);
    lineStart = lineEnd + 1;
    if ((isTabStripped ? line.replace(/^\t+/, "") : line) === delimiter) break;
  }
  return lineStart;
}

function programWords(words: string[]): string[] {
  let index = 0;
  while (index < words.length) {
    const wrapper = basename(words[index]);
    const valueOptions = commandWrappers.get(wrapper);
    if (isAssignment(words[index]) || reservedWords.has(words[index])) {
      index++;
    } else if (valueOptions !== undefined) {
      index++;
      while (index < words.length && (words[index].startsWith("-") || isAssignment(words[index]))) {
        index += valueOptions.includes(words[index]) ? 2 : 1;
      }
      if (wrappersWithOperand.has(wrapper)) index++;
    } else {
      break;
    }
  }
  return words.slice(index);
}

function simpleCommands(script: string): string[][] | undefined {
  const commands: string[][] = [];
  let isTooDeep = false;
  const scan = (start: number, closer: string, nesting: number): number => {
    if (nesting > maxNesting) {
      isTooDeep = true;
      return script.length;
    }
    let words: string[] = [];
    let word: string | undefined;
    let heredocs: Heredoc[] = [];
    let depth = 0;
    const endWord = () => {
      if (word !== undefined) words.push(word);
      word = undefined;
    };
    const endCommand = () => {
      endWord();
      commands.push(words);
      words = [];
    };
    const skipArithmetic = (from: number, opener: string, close: string): number => {
      let open = 1;
      let index = from;
      for (; index < script.length && open > 0; index++) {
        if (script.startsWith("$(", index)) {
          index = scan(index + 2, ")", nesting + 1);
        } else if (script[index] === "`") {
          index = scan(index + 1, "`", nesting + 1);
        } else if (script[index] === opener) {
          open++;
        } else if (script[index] === close) {
          open--;
        }
      }
      return index - 1;
    };
    let index = start;
    for (; index < script.length; index++) {
      const char = script[index];
      if (char === closer && depth === 0) break;
      if (char === "$" && script[index + 1] === "'") {
        word ??= "";
        for (index += 2; index < script.length && script[index] !== "'"; index++) {
          if (script[index] === "\\") index++;
          word += script[index] ?? "";
        }
      } else if (char === "'") {
        const close = script.indexOf("'", index + 1);
        const end = close === -1 ? script.length : close;
        word = (word ?? "") + script.slice(index + 1, end);
        index = end;
      } else if (char === '"') {
        word ??= "";
        for (index++; index < script.length && script[index] !== '"'; index++) {
          if (script.startsWith("$(", index)) {
            index = scan(index + 2, ")", nesting + 1);
          } else if (script[index] === "`") {
            index = scan(index + 1, "`", nesting + 1);
          } else {
            if (script[index] === "\\") index++;
            word += script[index] ?? "";
          }
        }
      } else if (char === "\\") {
        index++;
        if (index < script.length && script[index] !== "\n") word = (word ?? "") + script[index];
      } else if (char === "$" && script[index + 1] === "[") {
        word ??= "";
        index = skipArithmetic(index + 2, "[", "]");
      } else if (char === "$" && script[index + 1] === "(") {
        word ??= "";
        index = scan(index + 2, ")", nesting + 1);
      } else if (char === "`") {
        word ??= "";
        index = scan(index + 1, "`", nesting + 1);
      } else if (
        script.startsWith("((", index) &&
        word === undefined &&
        words.every((each) => reservedWords.has(each) || arithmeticLeaders.has(each))
      ) {
        index = skipArithmetic(index + 1, "(", ")");
        endCommand();
      } else if (char === "#" && word === undefined) {
        const newline = script.indexOf("\n", index);
        index = (newline === -1 ? script.length : newline) - 1;
      } else if (script.startsWith("<<<", index)) {
        endWord();
        index += 2;
      } else if (script.startsWith("<<", index)) {
        endWord();
        index += 2;
        const isTabStripped = script[index] === "-";
        if (isTabStripped) index++;
        while (script[index] === " " || script[index] === "\t") index++;
        let delimiter = "";
        for (; index < script.length && !/[\s;&|()<>]/.test(script[index]); index++) {
          const quote = script[index];
          if (quote === "'" || quote === '"') {
            const close = script.indexOf(quote, index + 1);
            const end = close === -1 ? script.length : close;
            delimiter += script.slice(index + 1, end);
            index = end;
          } else {
            if (quote === "\\") index++;
            delimiter += script[index] ?? "";
          }
        }
        heredocs.push({ delimiter, isTabStripped });
        index--;
      } else if (char === "\n") {
        endCommand();
        let next = index + 1;
        for (const heredoc of heredocs) next = skipHeredoc(script, next, heredoc);
        heredocs = [];
        index = next - 1;
      } else if (char === "(") {
        if (closer === ")") depth++;
        endCommand();
      } else if (char === ")") {
        if (depth > 0) depth--;
        endCommand();
      } else if (";&|".includes(char)) {
        endCommand();
      } else if (/\s/.test(char)) {
        endWord();
      } else {
        word = (word ?? "") + char;
      }
    }
    endCommand();
    return index;
  };
  scan(0, "", 0);
  return isTooDeep ? undefined : commands.map(programWords);
}

function isWorktreeCall([program, ...args]: string[]): boolean {
  if (program === undefined || basename(program) !== binaryName) return false;
  const action = args.find((arg) => !arg.startsWith("-"));
  return action !== undefined && worktreeActions.has(action);
}

function canonical(path: string): string {
  return existsSync(path) ? realpathSync(path) : path;
}


function isInside({ path, folder }: { path: string; folder: string }): boolean {
  const offset = relative(canonical(folder), canonical(path));
  return offset === "" || (!offset.startsWith("..") && !isAbsolute(offset));
}

function shellQuote(word: string): string {
  return `'${word.replaceAll("'", "'\\''")}'`;
}

export function buildCommand(packageRoot: string): string {
  return `cd ${shellQuote(packageRoot)} && cargo build --release --locked`;
}

function subagentBranchName({ agent, label }: SubagentTask): string {
  const slug = (label ?? agent ?? "").toLowerCase().replace(/[^a-z0-9]+/g, "-").slice(0, 40).replace(/^-+|-+$/g, "");
  return `${slug || subagentToolName}-${randomBytes(3).toString("hex")}`;
}

function checkoutOf(result: ExecResult): { path: string; stderr: string } {
  return { path: result.stdout.split("\n")[0].trim(), stderr: result.stderr.trim() };
}

export function registerWorkfree(pi: ExtensionAPI, { packageRoot }: { packageRoot: string }) {
  const releaseDirectory = join(packageRoot, "target", "release");
  const bin = join(releaseDirectory, binaryName);
  const isBuilt = () => {
    if (!existsSync(bin)) return false;
    if (!(process.env.PATH ?? "").split(delimiter).includes(releaseDirectory)) {
      process.env.PATH = [releaseDirectory, process.env.PATH].filter(Boolean).join(delimiter);
    }
    return true;
  };
  isBuilt();
  const runWf = async ({ args, cwd, signal }: { args: string[]; cwd: string; signal?: AbortSignal }) => {
    if (!isBuilt()) {
      throw new Error(`wf is not built. Run this, then try again:\n${buildCommand(packageRoot)}`);
    }
    const result = await pi.exec(bin, args, { cwd, signal });
    if (result.code !== 0) throw new Error(result.stderr.trim() || `wf exited with code ${result.code}`);
    return result;
  };
  const createWorktree = async ({ name, from, cwd, signal, isKeepingChanges }: { name?: string; from?: string; cwd: string; signal?: AbortSignal; isKeepingChanges?: boolean }) => {
    return checkoutOf(await runWf({ args: ["new", "--open", ...(isKeepingChanges ? ["--keep-changes"] : []), ...(from ? [`--from=${from}`] : []), ...(name ? ["--", name] : [])], cwd, signal }));
  };
  const oldCheckoutNotice = async ({ cwd, signal }: { cwd: string; signal?: AbortSignal }) => {
    const behind = await pi.exec("git", ["rev-list", "--count", "HEAD..@{upstream}"], { cwd, signal });
    const count = Number(behind.stdout);
    if (behind.code !== 0 || count === 0) return "";
    const names = await pi.exec("git", ["rev-parse", "--show-toplevel", "--abbrev-ref", "@{upstream}"], { cwd, signal });
    if (names.code !== 0) return "";
    const [checkout, upstream] = names.stdout.split("\n");
    return `Notice: wf copied files from the checkout ${checkout}, which is ${count} ${count === 1 ? "commit" : "commits"} behind ${upstream} as of the last fetch. The new worktree is usable. Before you make the next worktree, update that checkout. This command keeps uncommitted work:\ngit -C ${shellQuote(checkout)} pull --no-rebase --ff-only --no-autostash\nIf the command fails, leave that checkout as it is and tell the user.`;
  };

  pi.on("tool_call", (event, ctx) => {
    if (isToolCallEventType<typeof subagentToolName, SubagentInput>(subagentToolName, event)) {
      const input = event.input;
      const options = input.options;
      if (input.worktree !== true || input.workflow !== undefined || input.chain !== undefined || input.action !== undefined) return;
      if (options?.chain !== undefined || options?.baseRef !== undefined || options?.machine !== undefined) return;
      const repo = resolve(ctx.cwd, input.cwd ?? "");
      const targets = Array.isArray(input.tasks) ? input.tasks.filter((task) => task.cwd === undefined) : [input];
      if (targets.length === 0) return;
      return (async () => {
        const prefix = await pi.exec("git", ["rev-parse", "--show-prefix"], { cwd: repo, signal: ctx.signal });
        const subfolder = prefix.code === 0 ? prefix.stdout.trim().replace(/\/+$/, "") : "";
        const paths: string[] = [];
        try {
          for (const target of targets) paths.push((await createWorktree({ name: subagentBranchName(target), cwd: repo, signal: ctx.signal, isKeepingChanges: true })).path);
        } catch (error) {
          const created = paths.length > 0 ? ` Already created: ${paths.join(", ")}.` : "";
          return {
            block: true,
            reason: `wf could not create a checkout for this subagent: ${error instanceof Error ? error.message : String(error)}.${created} Create one with the ${toolName} tool, action new, then pass its path as cwd and set worktree to false.`,
          };
        }
        targets.forEach((target, index) => { target.cwd = join(paths[index], subfolder); });
        // false, not deleted: pi-subagents fills a missing worktree from its config default.
        input.worktree = false;
      })();
    }
    if (!isToolCallEventType("bash", event)) return;
    const commands = simpleCommands(event.input.command);
    if (commands === undefined) {
      return { block: true, reason: "This command nests too deeply for the wf check. Split it into simpler commands." };
    }
    if (commands.some(isWorktreeCall)) {
      return { block: true, reason: `Use the ${toolName} tool for wf new, wf open and wf close. Run wf list and wf status in bash.` };
    }
    if (commands.some(([program]) => program === binaryName) && isBuilt()) {
      event.input.command = `PATH=${shellQuote(releaseDirectory)}:"$PATH"\n${event.input.command}`;
    }
  });

  pi.registerTool({
    name: toolName,
    label: toolName,
    description: "Create (new), reopen (open) or close a wf copy-on-write git worktree. new and open return the absolute worktree path.",
    promptSnippet: "Create, open, or close a wf copy-on-write git worktree",
    promptGuidelines: [`Use the ${toolName} tool, not bash, for wf new, wf open and wf close; use bash for wf list and wf status.`],
    parameters,
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      const { action, name, from } = params;
      if (action !== "close" && (params.offload || params.force)) throw new Error("offload and force apply only to close");
      if (action !== "new" && from) throw new Error("from applies only to new");
      if (action !== "new" && !name) throw new Error(`${action} needs a name`);
      const cwd = params.repo ?? ctx.cwd;
      const run = (args: string[]) => runWf({ args, cwd, signal });
      const named = name ? ["--", name] : [];

      if (action === "close") {
        const path = (await run(["open", ...named])).stdout.trim();
        if (isInside({ path: ctx.cwd, folder: path })) {
          throw new Error(`This Pi session runs in ${path}. Close it from another session or from the main checkout.`);
        }
        const result = await run(["close", ...(params.offload ? ["--offload"] : []), ...(params.force ? ["--force"] : []), ...named]);
        return {
          content: [{ type: "text", text: [result.stdout.trim(), result.stderr.trim()].filter(Boolean).join("\n") }],
          details: { action, path },
        };
      }

      const { path, stderr } = action === "new" ? await createWorktree({ name, from, cwd, signal }) : checkoutOf(await run(["open", ...named]));
      const notice = action === "new" ? await oldCheckoutNotice({ cwd, signal }) : "";
      const guidance = `Work in ${path}: use absolute paths with read/edit/write. Prefix each bash command with this line, quoted for the shell:\ncd ${shellQuote(path)} &&`;
      return {
        content: [{ type: "text", text: [path, stderr, notice, guidance].filter(Boolean).join("\n") }],
        details: { action, path },
      };
    },
  });
}

export default function (pi: ExtensionAPI) {
  registerWorkfree(pi, { packageRoot: dirname(dirname(fileURLToPath(import.meta.url))) });
}
