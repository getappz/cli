globalThis.TextEncoder = class TextEncoder {
  encode(value = "") {
    return Uint8Array.from(globalThis.workflowProbeUtf8(String(value).toWellFormed()));
  }
};
globalThis.TextDecoder = class TextDecoder {
  constructor(label = "utf-8", options) {
    if (label !== "utf-8") throw new Error(`Unsupported encoding: ${label}`);
    this.fatal = options?.fatal ?? false;
    this.ignoreBOM = options?.ignoreBOM ?? false;
  }
  decode(value = new Uint8Array(), options) {
    if (options?.stream) throw new Error("The probe does not support streaming UTF-8");
    const bytes = ArrayBuffer.isView(value)
      ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
      : new Uint8Array(value);
    const decoded = globalThis.workflowProbeDecodeUtf8(Array.from(bytes), this.fatal);
    return this.ignoreBOM ? decoded : decoded.replace(/^\uFEFF/, "");
  }
};

const randomBytes = globalThis.workflowHostRandom;
const hostLog = globalThis.workflowHostLog;
delete globalThis.workflowHostRandom;
delete globalThis.workflowHostLog;

if (hostLog !== undefined) {
  const log = (...values) => hostLog(values.map(String).join(" "));
  globalThis.console = { log, debug: log, info: log, warn: log, error: log };
}

globalThis.crypto = {
  getRandomValues(array) {
    const bytes = new Uint8Array(array.buffer, array.byteOffset, array.byteLength);
    bytes.set(randomBytes(bytes.byteLength));
    return array;
  },
  subtle: {
    async digest(algorithm, bytes) {
      if (algorithm !== "SHA-256") throw new Error(`Unsupported digest: ${algorithm}`);
      return Uint8Array.from(globalThis.workflowProbeSha256(Array.from(new Uint8Array(bytes))))
        .buffer;
    },
  },
};

const timers = new Map();
let nextId = 0;
globalThis.setTimeout = (callback, delay, ...args) => {
  const id = ++nextId;
  timers.set(id, { at: Date.now() + Math.max(0, delay || 0), callback, args });
  return id;
};
globalThis.clearTimeout = (id) => timers.delete(id);
globalThis.workflowProbeTick = () => {
  let next;
  for (const [id, timer] of timers) {
    if (next === undefined || timer.at < next.timer.at) next = { id, timer };
  }
  if (next === undefined) return -1;
  const wait = next.timer.at - Date.now();
  if (wait > 0) return wait;
  timers.delete(next.id);
  next.timer.callback(...next.timer.args);
  return 0;
};

// CommonJS as Node runs it: one module object per resolved file, shared by `require` and by
// an `import` of the same file, and cached before it runs so a cycle sees partial exports.
const resolveRequire = globalThis.workflowHostResolve;
const compileCommonJs = globalThis.workflowHostCompile;
delete globalThis.workflowHostResolve;
delete globalThis.workflowHostCompile;
const commonJsModules = new Map();
const requireFrom = (from) => {
  const resolve = (specifier) => resolveRequire(from, String(specifier));
  const require = (specifier) => loadCommonJs(resolve(specifier)).exports;
  require.resolve = resolve;
  return require;
};
const loadCommonJs = (file) => {
  let module = commonJsModules.get(file);
  if (module !== undefined) return module;
  const path = file.replace(/[\/][^\/]*$/, "");
  module = { id: file, filename: file, path, exports: {}, loaded: false };
  commonJsModules.set(file, module);
  try {
    const compiled = compileCommonJs(file);
    if (typeof compiled === "function") {
      module.require = requireFrom(file);
      compiled.call(module.exports, module.exports, module.require, module, file, path);
    } else {
      module.exports = compiled;
    }
  } catch (error) {
    commonJsModules.delete(file);
    throw error;
  }
  module.loaded = true;
  return module;
};
Object.defineProperty(globalThis, "workflowHostCommonJs", {
  value: (file) => loadCommonJs(file).exports,
});
