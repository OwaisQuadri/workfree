import { StringEnum } from "@earendil-works/pi-ai";
import { isToolCallEventType, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { existsSync, realpathSync } from "node:fs";
import { delimiter, dirname, isAbsolute, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { Type } from "typebox";

export const toolName = "wf";

const parameters = Type.Object({
  action: StringEnum(["new", "open", "close"] as const),
  name: Type.Optional(Type.String({ description: "new: branch name. open and close: branch or folder name." })),
  repo: Type.Optional(Type.String({ description: "Absolute path inside the repository. Default: the session directory." })),
  offload: Type.Optional(Type.Boolean({ description: "close only: push the branch, delete it locally and free its objects." })),
  force: Type.Optional(Type.Boolean({ description: "close only: discard uncommitted work. The user must approve." })),
});

const bashWorktreeCommand = /(^|[;&|(]\s*|\s)wf\s+(new|open|close)\b/;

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

export function registerWorkfree(pi: ExtensionAPI, { packageRoot }: { packageRoot: string }) {
  const releaseDirectory = join(packageRoot, "target", "release");
  const bin = join(releaseDirectory, "wf");
  const isBuilt = () => {
    if (!existsSync(bin)) return false;
    if (!(process.env.PATH ?? "").split(delimiter).includes(releaseDirectory)) {
      process.env.PATH = [releaseDirectory, process.env.PATH].filter(Boolean).join(delimiter);
    }
    return true;
  };
  isBuilt();

  pi.on("tool_call", (event) => {
    if (!isToolCallEventType("bash", event) || !bashWorktreeCommand.test(event.input.command)) return;
    return { block: true, reason: `Use the ${toolName} tool for wf new, wf open and wf close. Run wf list and wf status in bash.` };
  });

  pi.registerTool({
    name: toolName,
    label: toolName,
    description: "Create (new), reopen (open) or close a wf copy-on-write git worktree. new and open return the absolute worktree path.",
    promptSnippet: "Create, open, or close a wf copy-on-write git worktree",
    promptGuidelines: [`Use the ${toolName} tool, not bash, for wf new, wf open and wf close; use bash for wf list and wf status.`],
    parameters,
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      const { action, name } = params;
      if (action !== "close" && (params.offload || params.force)) throw new Error("offload and force apply only to close");
      if (action !== "new" && !name) throw new Error(`${action} needs a name`);
      const cwd = params.repo ?? ctx.cwd;
      if (!isBuilt()) {
        throw new Error(`wf is not built. Run this, then try again:\n${buildCommand(packageRoot)}`);
      }
      const run = async (args: string[]) => {
        const result = await pi.exec(bin, args, { cwd, signal });
        if (result.code !== 0) throw new Error(result.stderr.trim() || `wf exited with code ${result.code}`);
        return result;
      };
      const named = name ? ["--", name] : [];

      if (action === "close") {
        const path = (await run(["open", ...named])).stdout.trim();
        if (isInside({ path: ctx.cwd, folder: path })) {
          throw new Error(`This Pi session runs in ${path}. Close it from another session or from the main checkout.`);
        }
        if (params.force && !(ctx.hasUI && (await ctx.ui.confirm("Discard uncommitted work?", path)))) {
          throw new Error("force needs the user to approve");
        }
        const result = await run(["close", ...(params.offload ? ["--offload"] : []), ...(params.force ? ["--force"] : []), ...named]);
        return {
          content: [{ type: "text", text: [result.stdout.trim(), result.stderr.trim()].filter(Boolean).join("\n") }],
          details: { action, path },
        };
      }

      const result = await run(action === "new" ? ["new", "--open", ...named] : ["open", ...named]);
      const path = result.stdout.split("\n")[0].trim();
      const guidance = `Work in ${path}: use absolute paths with read/edit/write and prefix bash commands with cd '${path}' &&.`;
      return {
        content: [{ type: "text", text: [path, result.stderr.trim(), guidance].filter(Boolean).join("\n") }],
        details: { action, path },
      };
    },
  });
}

export default function (pi: ExtensionAPI) {
  registerWorkfree(pi, { packageRoot: dirname(dirname(fileURLToPath(import.meta.url))) });
}
