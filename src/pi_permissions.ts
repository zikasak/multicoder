// MultiCoder's permission gate for pi, which runs every tool unasked on its
// own. The app writes this file out and loads it with `pi -e`; the mode comes
// from MULTICODER_PERMISSIONS ("supervised", "edits" or "full"). A call the
// mode doesn't allow outright asks through `ctx.ui.confirm`, which RPC mode
// forwards to the app as an `extension_ui_request`.

const READ_TOOLS = new Set(["read", "grep", "find", "ls", "tool_search"]);
const EDIT_TOOLS = new Set(["edit", "write"]);
// codemode scripts run in a QuickJS sandbox with no file system or network;
// each tool a script calls passes through this gate on its own.
const ORCHESTRATORS = new Set(["codemode"]);

function describe(input: any): string {
  for (const key of ["command", "path", "file_path", "url", "pattern"]) {
    if (typeof input?.[key] === "string") return input[key];
  }
  return JSON.stringify(input ?? {}, null, 2);
}

export default function (pi: any) {
  const mode = process.env.MULTICODER_PERMISSIONS ?? "supervised";

  pi.on("tool_call", async (event: any, ctx: any) => {
    if (mode === "full") return;
    const name: string = event.toolName;
    if (READ_TOOLS.has(name) || ORCHESTRATORS.has(name)) return;
    const tool = pi.getAllTools().find((t: any) => t.name === name);
    if (tool?.annotations?.readOnlyHint === true) return;
    if (mode === "edits" && EDIT_TOOLS.has(name)) return;
    const allowed = await ctx.ui.confirm(`pi wants to use ${name}`, describe(event.input));
    if (!allowed) return { block: true, reason: "The user denied this action." };
  });
}
