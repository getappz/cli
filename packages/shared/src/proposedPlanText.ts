import remarkParse from "remark-parse";
import { unified } from "unified";

const planParser = unified().use(remarkParse).freeze();

function headingText(line: string): string | null {
  const heading = line.match(/^ {0,3}#{1,6}([ \t].*)?$/s);
  if (!heading) return null;
  const text = heading[1] ?? "";
  return text.replace(/[ \t]#+[ \t]*$/, "").trim();
}

function* planHeadings(lines: readonly string[]) {
  for (const node of planParser.parse(lines.join("\n")).children) {
    if (node.type !== "heading" || !node.position) continue;
    const index = node.position.start.line - 1;
    const end = node.position.end.line - 1;
    const heading =
      end > index
        ? lines
            .slice(index, end)
            .map((line) => line.trim())
            .filter(Boolean)
            .join(" ")
        : headingText(lines[index] ?? "");
    if (heading) yield { index, end, text: heading };
  }
}

export function proposedPlanTitle(planMarkdown: string): string | null {
  const [title] = planHeadings(planMarkdown.replace(/^\uFEFF/, "").split(/\r\n?|\n/));
  return title?.text ?? null;
}

/** The separator line is a zero-based index into the returned Markdown. */
export function displayedPlanMarkdown(planMarkdown: string): {
  markdown: string;
  separatorLine?: number;
} {
  const source = planMarkdown.replace(/^\uFEFF/, "");
  const lines = source.trimEnd().split(/\r\n?|\n/);
  const [title, nextHeading] = planHeadings(source.split(/\r\n?|\n/));
  let start = 0;
  let commentStart = -1;
  const preambleBlocks: Array<{ start: number; end: number }> = [];
  for (const line of lines) {
    if (commentStart < 0 && /^ {0,3}<!--/.test(line)) commentStart = start;
    if (commentStart < 0 && line.trim().length > 0 && headingText(line) !== "") break;
    const end = commentStart >= 0 ? line.indexOf("-->") : -1;
    if (end >= 0) {
      if (preambleBlocks.length > 0 || line.slice(end + 3).trim()) {
        preambleBlocks.push({ start: commentStart, end: start + 1 });
      }
      commentStart = -1;
    }
    start += 1;
  }
  const firstPreambleBlock = preambleBlocks[0];
  if (!title && firstPreambleBlock) {
    return { markdown: lines.slice(firstPreambleBlock.start).join("\n") };
  }
  const contentStart = start;
  if (title) start = title.end + 1;
  while (lines[start]?.trim().length === 0) {
    start += 1;
  }
  if (headingText(lines[start] ?? "")?.toLowerCase() === "summary") {
    start += 1;
  } else if (nextHeading?.index === start && nextHeading.text.toLowerCase() === "summary") {
    start = nextHeading.end + 1;
  }
  while (lines[start]?.trim().length === 0) {
    start += 1;
  }
  const body = lines.slice(start).join("\n");
  if (title && title.index > contentStart) {
    const beforeLines = lines.slice(firstPreambleBlock?.start ?? contentStart, title.index);
    while (beforeLines.at(-1)?.trim() === "") beforeLines.pop();
    const before = beforeLines.join("\n");
    if (!body) return { markdown: before };
    // A link definition keeps adjacent lists separate even when mobile strips HTML comments.
    // Use a label absent from the plan so the definition cannot resolve an authored reference.
    const usedLabels = new Set(`${before}\n${body}`.match(/\d+/g));
    let label = 0;
    while (usedLabels.has(String(label))) label += 1;
    return {
      markdown: `${before}\n\n[${label}]: <>\n\n${body}`,
      separatorLine: before.split("\n").length + 1,
    };
  }
  if (!firstPreambleBlock) return { markdown: body };
  const preamble = preambleBlocks
    .map(({ start, end }) => lines.slice(start, end).join("\n"))
    .join("\n");
  return { markdown: body ? `${preamble}\n\n${body}` : preamble };
}

export function stripDisplayedPlanMarkdown(planMarkdown: string): string {
  return displayedPlanMarkdown(planMarkdown).markdown;
}

export function collapsedPlanMarkdown(planMarkdown: string, maxLines: number): string | null {
  const { markdown, separatorLine } = displayedPlanMarkdown(planMarkdown);
  const lines = markdown.split(/\r?\n/);
  const previewLines: string[] = [];
  let visibleLineCount = 0;
  let hasMoreContent = false;
  let openFence: { marker: string; indent: string } | null = null;

  for (const [index, line] of lines.entries()) {
    const isVisibleLine = index !== separatorLine && line.trim().length > 0;
    if (isVisibleLine && visibleLineCount >= maxLines) {
      hasMoreContent = true;
      break;
    }
    previewLines.push(line);
    if (isVisibleLine) {
      visibleLineCount += 1;
    }
    const match = /^( {0,3})(?:(`{3,})[^`]*|(~{3,}).*)$/s.exec(line);
    const fence = match?.[2] ?? match?.[3];
    if (match === null || fence === undefined) {
      continue;
    }
    if (openFence === null) {
      openFence = { marker: fence, indent: match[1] ?? "" };
    } else if (
      fence[0] === openFence.marker[0] &&
      fence.length >= openFence.marker.length &&
      line.trim() === fence
    ) {
      openFence = null;
    }
  }

  while (previewLines.length > 0 && previewLines.at(-1)?.trim().length === 0) {
    previewLines.pop();
  }

  if (previewLines.length === 0) {
    return proposedPlanTitle(planMarkdown);
  }

  if (openFence !== null) {
    previewLines.push(openFence.indent + openFence.marker);
  }

  if (hasMoreContent) {
    previewLines.push("", "...");
  }

  return previewLines.join("\n");
}

function sanitizePlanFileSegment(input: string): string {
  const sanitized = input
    .toLowerCase()
    .replace(/[`'".,!?()[\]{}]+/g, "")
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return sanitized.length > 0 ? sanitized : "plan";
}

export function buildProposedPlanMarkdownFilename(planMarkdown: string): string {
  const title = proposedPlanTitle(planMarkdown);
  return `${sanitizePlanFileSegment(title ?? "plan")}.md`;
}

export function normalizePlanMarkdownForExport(planMarkdown: string): string {
  return `${planMarkdown.trimEnd()}\n`;
}
