// MultiCoder's pi integration: the permission gate and the question tool.
// pi runs every tool unasked on its own and has no way to ask the user
// anything, so the app writes this file out and loads it with `pi -e`.
//
// The permission gate reads its mode from MULTICODER_PERMISSIONS
// ("supervised", "edits" or "full"): a tool call the mode doesn't allow
// outright asks through `ctx.ui.confirm`, which RPC mode forwards to the
// app as an `extension_ui_request`.
//
// The `ask_user` tool gives the agent a way to ask the user mid-turn: it
// opens a `ctx.ui.select` or `ctx.ui.input` dialog, forwarded the same way,
// and returns the user's answer as the tool's result.

import { Type } from "typebox";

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
    // The question tool only asks; it changes nothing, so it never waits
    // on the approval gate itself.
    if (name === "ask_user") return;
    const tool = pi.getAllTools().find((t: any) => t.name === name);
    if (tool?.annotations?.readOnlyHint === true) return;
    if (mode === "edits" && EDIT_TOOLS.has(name)) return;
    const allowed = await ctx.ui.confirm(`pi wants to use ${name}`, describe(event.input));
    if (!allowed) return { block: true, reason: "The user denied this action." };
  });

  pi.registerTool({
    name: "ask_user",
    label: "Ask User",
    description:
      "Ask the user a question and wait for their answer. Use when you need information from the user, or a decision they must make, before you can continue.",
    promptSnippet: "Ask the user a question when you need their input to continue",
    promptGuidelines: [
      "Use ask_user when the user's answer changes what you do and you cannot infer it from the conversation; the user can pick one of your options or type a free-form answer.",
    ],
    parameters: Type.Object({
      question: Type.String({ description: "The question to ask the user" }),
      options: Type.Optional(
        Type.Array(Type.String(), {
          description: "Optional choices for the user to pick from",
        }),
      ),
    }),
    async execute(_toolCallId: any, params: any, _signal: any, _onUpdate: any, ctx: any) {
      const answer =
        Array.isArray(params.options) && params.options.length > 0
          ? await ctx.ui.select(params.question, params.options)
          : await ctx.ui.input(params.question);
      if (answer === undefined) {
        return {
          content: [{ type: "text", text: "The user did not answer the question." }],
          isError: true,
        };
      }
      return { content: [{ type: "text", text: `The user answered: ${answer}` }] };
    },
  });
}