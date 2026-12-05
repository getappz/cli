import predicates from "./messageIndexPredicates.json" with { type: "json" };

// SQLite's trim needs the characters JavaScript's String.prototype.trim removes spelled out.
export const JAVASCRIPT_TRIM_WHITESPACE = predicates.trimWhitespace;

/**
 * A user message that may be a slash command, whose turns defer context to the next one. The
 * partial index on it is only used when the read spells this text the same way.
 */
export const DEFERRED_COMMAND_MESSAGE_CONDITION = predicates.deferredCommand.replace(
  "{whitespace}",
  JAVASCRIPT_TRIM_WHITESPACE,
);
