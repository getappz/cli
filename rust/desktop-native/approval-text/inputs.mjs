import * as NodeFS from "node:fs";
const inputs = [];
const add = (text, limit) =>
  inputs.push({ fn: "approvalTextParts", args: limit ? [text, limit] : [text] });
for (const text of [
  "",
  "echo one\rtwo\r\n\tthree",
  "a\b\x1b[2K\0\x7f\x85\v\f",
  "echo café é 漢字 نمی\n\ttrue",
  "a\u2028b\u2029c\u202ed\u2067e\u200bf\u200dg\u{e0072}",
  "a\ufe00 a\u{e0100} é\u034f \u3164 a\u180b \u180e \u061c",
  "a\r\r\u200db\x1b\nc\b",
  "\r👩\u200d💻\u200d\r",
  "👩‍💻 🧑🏽‍💻 👋🏽",
  "🏳️‍🌈 👁️‍🗨️",
  "❤️ ❤︎ 1️⃣ #️⃣",
  "نمی‌خواهم ه‍",
  "क्‍ष क्‌ष",
  "ᠮ᠋ 葛\u{e0100} 辻︀",
  "cat 'safe—‍.txt' é‍x ‍a‍",
  "a️b︎ 1️ 1︎⃣ 漢️ ️",
  "👩‍.txt x‍💻 👩‌💻 👩‍",
  "👩‍‍💻 ❤️️",
  "a🏽‍💻 👩‍🏽 👋🏽️",
  "\u{1fc00}\ufe0f \u{1fc00}\u200d💻 👩\u200d\u{1fc00}",
  "\u{1f3f4}\u{e0067}\u{e0062}\u{e007f}",
  "\u{1faea}\ufe0f\u200d💻",
  "ls\r",
  "ls\r\n",
  "ls\n\r",
  "ls\u200d",
  "\r",
  "\r\u200d\x1b\r",
  "a".repeat(100001) + "\noffice\u202e",
  "a\r".repeat(2100) + "\nend\u202e",
  String.fromCodePoint(...Array.from({ length: 160 }, (_, i) => i)),
])
  add(text);
const limit = { length: 8, namedRuns: 2, tailLength: 3, tailNamedRuns: 1 };
for (const text of [
  "abcdefg",
  "abcdefgh",
  "abcdefghi",
  "abcdefghijklmnop sh x",
  "abcd👩fgh",
  "abcdefg👩h",
  "abcdef👩hi",
  "abcdefg\r\u202e",
  "abcdefg\ra\r",
  "\ra\rb\rcde",
  "a\rb\rc\rd",
  "abcdefgh\r",
  "abcdefg\r\n",
  "abcdefg\n\r",
  "abcdefgh\u200d",
  "abcd\rfghi",
  "abcd\u200dfghi",
  "abcdef\rhi",
  "abcdef\u200dhi",
  "ab👩\u200d💻xyz",
  "abcd👩\u200d💻",
  "\r".repeat(9),
  "abcdefghi\r\u200d\r",
])
  add(text, limit);
for (const end of ["\r", "\r\n", "\n\r", "👩\u200d💻", "\u{1faea}\ufe0f"]) {
  for (let length = 0; length <= 18; length++) add("x".repeat(length) + end, limit);
}
for (const limits of [
  { length: 0, namedRuns: 0, tailLength: 0, tailNamedRuns: 0 },
  { length: 20, namedRuns: 0, tailLength: 5, tailNamedRuns: 0 },
  { length: 3, namedRuns: 99, tailLength: 9, tailNamedRuns: 99 },
  { length: 100, namedRuns: 0, tailLength: 20, tailNamedRuns: 0 },
]) {
  for (const text of ["a\rb\x1bc\r", "👩💻", "\ra\rb\r", "", "abc😀"]) add(text, limits);
}
NodeFS.writeFileSync(process.argv[2], inputs.map((row) => JSON.stringify(row)).join("\n") + "\n");
