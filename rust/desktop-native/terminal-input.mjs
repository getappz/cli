// The Rust client splits a logical write at the server's UTF-16 limit before crossing the pipe.
export function terminalWriter(send) {
  const immediate = new Set();
  let pending = null;
  let abortFrame = null;
  async function recover() {
    if (!abortFrame) return;
    await send(abortFrame);
    abortFrame = null;
  }
  async function run(chunks, active) {
    if (!active()) return;
    if (abortFrame) await recover();
    if (!active()) return;
    if (chunks.length === 1) return send({ data: chunks[0] });
    const trailer = chunks.at(-2).slice(-6) + chunks.at(-1);
    const bracketed = chunks[0].startsWith("\x1b[200~") && trailer.endsWith("\x1b[201~");
    const field = bracketed ? "bracketedPaste" : "plainWrite";
    abortFrame = { data: bracketed ? "\x1b[201~" : "", [field]: "abort" };
    try {
      for (const [index, data] of chunks.entries()) {
        if (!active()) return;
        const phase = index === 0 ? "start" : index === chunks.length - 1 ? "end" : "continue";
        await send({ data, [field]: phase });
      }
      abortFrame = null;
    } finally {
      if (abortFrame) await recover();
    }
  }
  return async (value, active) => {
    const chunks = typeof value === "string" ? [value] : value;
    if (
      !Array.isArray(chunks) ||
      chunks.some((s) => typeof s !== "string" || !s.length || s.length > 65536)
    ) {
      throw Error("Invalid terminal input chunk");
    }
    if (!chunks.length) return;
    if (!pending && !abortFrame && chunks.length === 1) {
      const writing = run(chunks, active);
      immediate.add(writing);
      try {
        await writing;
      } finally {
        immediate.delete(writing);
      }
      return;
    }
    const previous = pending ?? (immediate.size ? Promise.allSettled(immediate) : null);
    const next = () => run(chunks, active);
    const writing = previous ? previous.then(next, next) : next();
    pending = writing;
    try {
      await writing;
    } finally {
      if (pending === writing) pending = null;
    }
  };
}
