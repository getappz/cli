import * as NodeTimersPromises from "node:timers/promises";
import { isListedThreadLineage } from "../../packages/contracts/src/orchestrationV2.ts";
import { THREAD_SEARCH_QUERY_MAX_LENGTH } from "../../packages/contracts/src/threadSearch.ts";
import { getThreadSortTimestamp } from "../../packages/client-runtime/src/state/threadSort.ts";
import { threadSearchPullRequests } from "../../packages/shared/src/threadPullRequests.ts";
import {
  findSearchTokenRanges,
  foldSearchQuery,
  messagePhrase,
  messageSearchTokens,
  rankMessageMatches,
  rankSearchItems,
  scoreThreadSearch,
} from "../../packages/shared/src/paletteSearch.ts";

// Sidebar message hits open find at the spelling actually present in the snippet.
function findQuery(snippet, query) {
  if (messageSearchTokens(query).exact) {
    const range = findSearchTokenRanges(snippet, query)[0];
    if (range) return snippet.slice(range.start, range.end);
  }
  const phrase = messagePhrase(query)?.exec(snippet.replace(/[‘’]/g, "'"));
  if (phrase) return snippet.slice(phrase.index, phrase.index + phrase[0].length);
  const word =
    messageSearchTokens(query).long.reduce(
      (best, token) => (token.length > best.length ? token : best),
      "",
    ) || query;
  const ranges = findSearchTokenRanges(snippet, word);
  const hit = ranges.find(({ end }) => !/[\p{L}\p{N}]/u.test(snippet[end] ?? "")) ?? ranges[0];
  return hit ? snippet.slice(hit.start, hit.end) : word;
}

export function createThreadSearch(rpc, publish, debounceMs = 120) {
  let current, previous;
  const subjects = new WeakMap();
  function subject(t) {
    if (!subjects.has(t)) {
      const activity = getThreadSortTimestamp(t, "updated_at");
      subjects.set(t, {
        id: t.id,
        title: t.title,
        branch: t.branch ?? null,
        projectTitle: null,
        environmentLabel: null,
        pullRequests: threadSearchPullRequests(t),
        activityAt: Number.isFinite(activity) ? activity : null,
        opens: t.opens ?? null,
      });
    }
    return subjects.get(t);
  }
  return async (value, shell) => {
    current?.abort();
    current = new AbortController();
    const { signal } = current;
    const { requestId, query: raw, projectIds } = value;
    const query = raw.trim().slice(0, THREAD_SEARCH_QUERY_MAX_LENGTH).trim();
    const folded = foldSearchQuery(raw);
    const projects = new Set(
      shell.projects
        .filter((p) => !p.archivedAt && (!projectIds?.length || projectIds.includes(p.id)))
        .map((p) => p.id),
    );
    const scope = JSON.stringify([...projects].sort());
    const threads = shell.threads.filter(
      (t) => projects.has(t.projectId) && !t.archivedAt && isListedThreadLineage(t.lineage ?? {}),
    );
    const now = Date.now();
    const titles = folded
      ? rankSearchItems(threads, (t, options) =>
          scoreThreadSearch(folded, subject(t), now, { ...options, picks: false }),
        ).map((x) => x.item)
      : [];
    const byId = new Map(threads.map((t) => [t.id, t]));
    const titlesOnly = titles.map((t) => ({ threadId: t.id, title: t.title }));
    const emit = (matches, matchedQuery, pending, error) => {
      if (signal.aborted) return;
      const rows = [...titlesOnly];
      const used = new Set(rows.map((r) => r.threadId));
      const ranked = rankMessageMatches(
        matches,
        (m) => {
          const t = byId.get(m.threadId);
          return t && subject(t);
        },
        folded,
        now,
        { picks: false },
      );
      for (const m of ranked) {
        if (used.has(m.threadId)) continue;
        used.add(m.threadId);
        rows.push({
          threadId: m.threadId,
          title: byId.get(m.threadId).title,
          snippet: m.snippet,
          messageId: m.messageId,
          findQuery: findQuery(m.snippet, matchedQuery),
        });
      }
      publish({ requestId, rows, pending, ...(error ? { error } : {}) });
    };
    if (!projects.size || !messageSearchTokens(query).long.length) return emit([], "", false);
    const old =
      previous?.scope === scope &&
      (folded.startsWith(previous.folded) || previous.folded.startsWith(folded))
        ? previous
        : null;
    emit(old?.matches ?? [], old?.query ?? "", true);
    try {
      await NodeTimersPromises.setTimeout(debounceMs, undefined, { signal });
      const result = await rpc(
        "orchestration.searchThreads",
        { query, ...(projectIds?.length ? { projectIds: [...projects] } : {}) },
        undefined,
        signal,
      );
      if (signal.aborted) return;
      previous = { scope, folded, query, matches: result.matches };
      emit(result.matches, query, false);
    } catch {
      if (!signal.aborted) {
        previous = undefined;
        emit([], "", false, "Couldn't search thread messages");
      }
    }
  };
}
