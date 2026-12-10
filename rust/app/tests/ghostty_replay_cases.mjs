import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";

const probes = {
  protection: '\x1b[1"qA\x1b[0"qB\x1b[?2J',
  columns: "ABCDE\x1b[1;2H\x1b[2 @\x1b[1 A",
  alignment: "\x1b#8",
  palette: "\x1b]4;2;#aaff00\x07\x1b]104;2\x07\x1b]4;3;#660011\x07",
  interruptedTitle: "\x1b]0;title\x1b\x1b[2J",
  oscUtf8: "\x1b]0;hi\u009cworld\x07TEXT",
  csiC0: "A\x1b[3\n;4HX\x1b[5\nnY\x1b[1\r\x18Z",
  csiC1: "A\x1b[1\u009b2JVISIBLE",
  c1Osc: "A\x1b[1\u009d0;title\x07VISIBLE",
  dcsC1: "A\x1bP1$q😀VISIBLE",
  dcsBel: "A\x1bP1$qA\x07HIDDEN\x1b\\TEXT",
  incomplete: "A\x1b[3\n",
  groundC1: "\u009b4mTEXT\u009c",
};
const wasm = new URL(
  "../../../apps/web/src/terminal/ghostty/vendor/ghostty-vt.wasm",
  import.meta.url,
);
const capacity = 8192;

export async function ghosttyReplayCases(history, open, close) {
  const {
    instance: { exports: ghostty },
  } = await WebAssembly.instantiate(await NodeFSP.readFile(wasm), { env: { log() {} } });
  const results = [];
  // ghostty_terminal_get field IDs from libghostty-vt.
  const titleField = 12;
  const paletteField = 21;
  for (const [name, input] of Object.entries(probes)) {
    await NodeFSP.writeFile(history, input);
    const snapshot = await open();
    const terminalSlot = ghostty.ghostty_wasm_alloc_opaque();
    const formatterSlot = ghostty.ghostty_wasm_alloc_opaque();
    const data = ghostty.ghostty_wasm_alloc(capacity);
    const word = (address) => new DataView(ghostty.memory.buffer).getUint32(address, true);
    const bytes = (address, length) => Buffer.from(ghostty.memory.buffer, address, length);
    ghostty.ghostty_terminal_new(0, terminalSlot, 80, 24);
    const terminal = word(terminalSlot);
    ghostty.ghostty_formatter_terminal_new(0, formatterSlot, terminal);
    const formatter = word(formatterSlot);
    try {
      const replay = Buffer.from(snapshot.history.split("fixture-shell-ready")[0]);
      NodeAssert.ok(replay.length < capacity);
      bytes(data, replay.length).set(replay);
      ghostty.ghostty_terminal_vt_write(terminal, data, replay.length);
      ghostty.ghostty_formatter_format_buf(formatter, data + 4, capacity - 4, data);
      const screen = bytes(data + 4, word(data)).toString();
      ghostty.ghostty_terminal_get(terminal, titleField, data);
      const title = bytes(word(data), word(data + 4)).toString();
      ghostty.ghostty_terminal_get(terminal, paletteField, data);
      const colors = bytes(data + 6, 6).toString("hex");
      results.push({ name, screen, title, colors });
    } finally {
      ghostty.ghostty_formatter_free(formatter);
      ghostty.ghostty_terminal_free(terminal);
      ghostty.ghostty_wasm_free_opaque(terminalSlot);
      ghostty.ghostty_wasm_free_opaque(formatterSlot);
      ghostty.ghostty_wasm_free(data, capacity);
      await close(snapshot);
    }
  }
  return results;
}
