const probe = "__T3_APPROVAL_PROBE__";
const autoAcceptEdits = __T3_AUTO_ACCEPT_EDITS__;
const readOnly = new Set(["read", "grep", "find", "ls"]);
const edits = new Set(["edit", "write"]);

export default function (pi) {
  pi.on("tool_call", async (event, ctx) => {
    if (readOnly.has(event.toolName) || (autoAcceptEdits && edits.has(event.toolName))) return;
    const input = event.input;
    const detail = input?.command ?? input?.path ?? input?.query ?? "";
    const confirmed = await ctx.ui.confirm(
      probe + ": Allow " + event.toolName + "?",
      String(detail).slice(0, 1200),
      { signal: ctx.signal },
    );
    if (!confirmed) return { block: true, reason: "Tool call declined in Appz Studio." };
  });
  pi.registerCommand(probe, { description: "T3 approval policy check", handler: async () => {} });
}
