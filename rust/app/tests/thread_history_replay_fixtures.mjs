import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const require = NodeModule.createRequire(
  NodePath.resolve(import.meta.dirname, "../../../apps/server/package.json"),
);
const load = (name) => import(NodeURL.pathToFileURL(require.resolve(name)).href);
const [A, Effect, S, contracts] = await Promise.all([
  load("effect/Arbitrary"),
  load("effect/Effect"),
  load("effect/Schema"),
  import("../../../packages/contracts/src/orchestrationV2.ts"),
]);
const generated = [];
async function add(member, eventType, index) {
  const kind = eventType ?? member.fields.type.literals?.[0] ?? member.fields.type.literal;
  try {
    const [value] = await Effect.runPromise(
      A.sampleEffect(A.schema(member), { count: 1, size: 2, seed: 723 + index }),
    );
    const event = eventType
      ? { type: eventType, payload: S.encodeSync(member)(value) }
      : S.encodeSync(member)(value);
    if (
      !["thread.deleted", "thread.created", "turn-item.updated"].includes(event.type) ||
      eventType
    )
      generated.push(event);
  } catch (error) {
    console.log(kind, String(error).slice(0, 300));
  }
}
for (const [index, member] of contracts.OrchestrationV2DomainEventJson.members.entries())
  await add(member, null, index);
for (const [index, member] of contracts.OrchestrationV2TurnItemJson.members.entries())
  await add(member, "turn-item.updated", index);
const threadState = generated.find((event) => event.type === "thread.unsettled").payload;
for (const action of [
  "archived",
  "unarchived",
  "settled",
  "snoozed",
  "unsnoozed",
  "pinned",
  "auto-settle-set",
  "unpinned",
  "pin-reordered",
  "active-reordered",
  "tags-updated",
  "tool-overrides-updated",
  "visited",
  "marked-unread",
  "metadata-updated",
  "pull-request-synced",
  "issue-synced",
  "runtime-mode-updated",
  "interaction-mode-updated",
  "model-selection-updated",
  "provider-switched",
  "guest-share-updated",
])
  generated.push({ type: "thread." + action, payload: threadState });
generated.push({
  type: "provider-session.attached",
  payload: generated.find((event) => event.type === "provider-session.updated").payload,
});
export function replayFixtures() {
  return JSON.parse(
    JSON.stringify(generated, (_key, value) =>
      typeof value === "string"
        ? /^[+-]\d{6}-\d\d-\d\dT/.test(value)
          ? "2026-12-05T01:02:03.000Z"
          : value.toWellFormed()
        : value,
    ),
  );
}
