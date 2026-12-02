// Bootstrap of the web-APIs action runtime (src/webrt.rs).
//
// The Deno extension crates ship their JavaScript as lazily loaded scripts and leave the global
// wiring to the embedder (`deno_runtime` normally does it). This file installs the standard web
// globals, a captured `console`, and the bookkeeping the engine needs to undo what an invocation
// left behind. It runs once while the runtime is created; Rust then takes `__vitral_ctl` off the
// global object and deletes `Deno` and `__bootstrap`, so user code never sees anything defined here
// except the globals installed below.
import { core, primordials } from "ext:core/mod.js";
import { op_vitral_invocation_id, op_vitral_log } from "ext:core/ops";

const {
  defineGlobalProperties,
  propNonEnumerableLazyLoaded,
  propWritable,
  propGetterOnly,
  loadExtScript,
} = core;
const {
  JSONParse,
  JSONStringify,
  ObjectDefineProperty,
  ObjectFreeze,
  ObjectGetOwnPropertySymbols,
  ReflectApply,
  SafeSet,
  SafeSetIterator,
  SetPrototypeAdd,
  SetPrototypeClear,
  SetPrototypeDelete,
  StringPrototypeSplit,
  ArrayPrototypeSlice,
  ArrayPrototypeJoin,
  ArrayPrototypeFilter,
  StringPrototypeIncludes,
  StringPrototypeSlice,
  SafeArrayIterator,
} = primordials;

const WEB = "ext:deno_web/";
const CRYPTO = "ext:deno_crypto/00_crypto.js";

// ---- web globals ---------------------------------------------------------------------------
const lazy = (spec, key) =>
  propNonEnumerableLazyLoaded((m) => m[key], () => loadExtScript(spec));

const specs = {
  AbortController: WEB + "03_abort_signal.js",
  AbortSignal: WEB + "03_abort_signal.js",
  Event: WEB + "02_event.js",
  EventTarget: WEB + "02_event.js",
  ErrorEvent: WEB + "02_event.js",
  CloseEvent: WEB + "02_event.js",
  CustomEvent: WEB + "02_event.js",
  MessageEvent: WEB + "02_event.js",
  ProgressEvent: WEB + "02_event.js",
  PromiseRejectionEvent: WEB + "02_event.js",
  DOMException: WEB + "01_dom_exception.js",
  URL: WEB + "00_url.js",
  URLSearchParams: WEB + "00_url.js",
  URLPattern: WEB + "01_urlpattern.js",
  TextEncoder: WEB + "08_text_encoding.js",
  TextDecoder: WEB + "08_text_encoding.js",
  TextEncoderStream: WEB + "08_text_encoding.js",
  TextDecoderStream: WEB + "08_text_encoding.js",
  ReadableStream: WEB + "06_streams.js",
  ReadableStreamDefaultReader: WEB + "06_streams.js",
  ReadableStreamBYOBReader: WEB + "06_streams.js",
  ReadableByteStreamController: WEB + "06_streams.js",
  ReadableStreamDefaultController: WEB + "06_streams.js",
  ReadableStreamBYOBRequest: WEB + "06_streams.js",
  WritableStream: WEB + "06_streams.js",
  WritableStreamDefaultWriter: WEB + "06_streams.js",
  WritableStreamDefaultController: WEB + "06_streams.js",
  TransformStream: WEB + "06_streams.js",
  TransformStreamDefaultController: WEB + "06_streams.js",
  ByteLengthQueuingStrategy: WEB + "06_streams.js",
  CountQueuingStrategy: WEB + "06_streams.js",
  CompressionStream: WEB + "14_compression.js",
  DecompressionStream: WEB + "14_compression.js",
  Blob: WEB + "09_file.js",
  File: WEB + "09_file.js",
  FileReader: WEB + "10_filereader.js",
  Performance: WEB + "15_performance.js",
  PerformanceEntry: WEB + "15_performance.js",
  PerformanceMark: WEB + "15_performance.js",
  PerformanceMeasure: WEB + "15_performance.js",
  Crypto: CRYPTO,
  CryptoKey: CRYPTO,
  SubtleCrypto: CRYPTO,
};
const props = {};
for (const name of Object.keys(specs)) props[name] = lazy(specs[name], name);

const fn = (spec, key) =>
  propWritable(function () {
    return ReflectApply(loadExtScript(spec)[key], this, arguments);
  });
props.atob = fn(WEB + "05_base64.js", "atob");
props.btoa = fn(WEB + "05_base64.js", "btoa");
props.structuredClone = fn(WEB + "02_structured_clone.js", "structuredClone");
props.performance = propGetterOnly(() => loadExtScript(WEB + "15_performance.js").performance);
props.crypto = propGetterOnly(() => loadExtScript(CRYPTO).crypto);

// ---- timers: tracked, so an invocation's leftovers can be cancelled -----------------------
//
// deno_web's setTimeout/setInterval and AbortSignal.timeout all create their timers through
// `core.createTimer`, whose state is private to deno_core and whose `core` object is frozen, so
// nothing can be hooked there. Instead the two creation points are wrapped: the globals (by id)
// and `AbortSignal.timeout` (by timer object, found through the signal's private symbol).
const timerModule = loadExtScript(WEB + "02_timers.js");
// deno_web's timers reject any receiver other than globalThis.
const timers = {
  setTimeout: (...a) => ReflectApply(timerModule.setTimeout, globalThis, a),
  setInterval: (...a) => ReflectApply(timerModule.setInterval, globalThis, a),
  clearTimeout: (id) => ReflectApply(timerModule.clearTimeout, globalThis, [id]),
};
const liveTimers = new SafeSet();
const liveSignalTimers = new SafeSet();

props.setTimeout = propWritable(function setTimeout(cb, delay, ...args) {
  const id = timers.setTimeout(function () {
    SetPrototypeDelete(liveTimers, id);
    return ReflectApply(cb, this, arguments);
  }, delay, ...new SafeArrayIterator(args));
  SetPrototypeAdd(liveTimers, id);
  return id;
});
props.setInterval = propWritable(function setInterval(cb, delay, ...args) {
  const id = timers.setInterval(cb, delay, ...new SafeArrayIterator(args));
  SetPrototypeAdd(liveTimers, id);
  return id;
});
const clear = (id) => {
  SetPrototypeDelete(liveTimers, id);
  return timers.clearTimeout(id);
};
props.clearTimeout = propWritable(function clearTimeout(id) {
  return clear(id);
});
props.clearInterval = propWritable(function clearInterval(id) {
  return clear(id);
});

defineGlobalProperties(globalThis, props);

// `AbortSignal.timeout(ms)` arms an unref'd system timer that nothing else sees. The timer object
// sits in a field keyed by a private symbol; find it after the call and remember it.
{
  const { AbortSignal } = loadExtScript(WEB + "03_abort_signal.js");
  const original = AbortSignal.timeout;
  ObjectDefineProperty(AbortSignal, "timeout", {
    __proto__: null,
    value: function timeout(millis) {
      const signal = ReflectApply(original, this, arguments);
      const symbols = ObjectGetOwnPropertySymbols(signal);
      for (let i = 0; i < symbols.length; i++) {
        const v = signal[symbols[i]];
        if (v !== null && typeof v === "object" && typeof v._timerId === "number") {
          SetPrototypeAdd(liveSignalTimers, v);
        }
      }
      return signal;
    },
    writable: true,
    enumerable: false,
    configurable: true,
  });
}

// ---- console: captured per invocation --------------------------------------------------------
//
// deno_web's console formats like `Deno.inspect`; its print function receives the text and a
// level (0 debug, 1 log/info, 2 warn, 3 error, 4 trace). Colors are off: the lines go to a log.
{
  const { Console, setNoColorFns } = loadExtScript(WEB + "01_console.js");
  setNoColorFns(() => true, () => true);
  let asInfo = false;
  const levels = ["debug", "log", "warn", "error", "error"];
  const console = new Console((text, level) => {
    // Every console call ends its text with a newline (`trace` prints one separately).
    if (text === "\n") return;
    if (text.charCodeAt(text.length - 1) === 10) text = StringPrototypeSlice(text, 0, -1);
    op_vitral_log(asInfo && level === 1 ? "info" : levels[level] ?? "log", text);
  });
  const log = console.info;
  console.info = (...args) => {
    asInfo = true;
    try {
      ReflectApply(log, console, args);
    } finally {
      asInfo = false;
    }
  };
  ObjectDefineProperty(globalThis, "console", {
    __proto__: null,
    value: console,
    writable: true,
    enumerable: false,
    configurable: true,
  });
}

// ---- control surface for the embedder (taken and removed from globalThis by Rust) ---------
let moduleNamespace = null;

globalThis.__vitral_ctl = {
  // `process` has only `env`; both are frozen. Called once, before the artifact is evaluated.
  setEnv(json) {
    const env = ObjectFreeze(JSONParse(json));
    const process = ObjectFreeze({ __proto__: null, env });
    ObjectDefineProperty(globalThis, "process", {
      __proto__: null,
      value: process,
      writable: false,
      enumerable: false,
      configurable: false,
    });
  },
  setModule(ns) {
    moduleNamespace = ns;
  },
  // Calls an export with the JSON arguments and settles to
  //   ["ok", resultJson] | ["err", message, stack] | ["bad", reason] | ["noexport"].
  async invoke(name, argsJson) {
    const handler = moduleNamespace?.[name];
    if (typeof handler !== "function") return ["noexport"];
    let value;
    try {
      value = await handler(JSONParse(argsJson));
    } catch (e) {
      return ["err", describe(e), trimStack(e)];
    }
    if (value === undefined) return ["ok", "null"];
    if (typeof value === "function" || typeof value === "symbol") {
      return ["bad", "the result is a " + typeof value];
    }
    let json;
    try {
      json = JSONStringify(value);
    } catch (e) {
      return ["bad", describe(e)];
    }
    return ["ok", json === undefined ? "null" : json];
  },
  // Cancels every timer the invocation left (globals and AbortSignal.timeout). Returns how many
  // were live.
  cancelTimers() {
    let n = 0;
    for (const id of new SafeSetIterator(liveTimers)) {
      timers.clearTimeout(id);
      n++;
    }
    SetPrototypeClear(liveTimers);
    for (const t of new SafeSetIterator(liveSignalTimers)) {
      core.cancelTimer(t);
      n++;
    }
    SetPrototypeClear(liveSignalTimers);
    return n;
  },
  pendingTimers() {
    return liveTimers.size + liveSignalTimers.size;
  },
  // Lets a test script read the invocation id the way a future op would.
  exposeInvocationId() {
    ObjectDefineProperty(globalThis, "__vitral_invocation_id", {
      __proto__: null,
      value: () => op_vitral_invocation_id(),
      configurable: true,
    });
  },
};

function describe(e) {
  try {
    if (e !== null && typeof e === "object" && typeof e.message === "string") {
      const name = typeof e.name === "string" ? e.name : "Error";
      return name === "Error" ? e.message : name + ": " + e.message;
    }
    return String(e);
  } catch {
    return "unknown error";
  }
}

// The frames of a thrown error, without the message lines and without the runtime's own files.
function trimStack(e) {
  try {
    if (e === null || typeof e !== "object" || typeof e.stack !== "string") return "";
    const frames = ArrayPrototypeFilter(
      StringPrototypeSplit(e.stack, "\n"),
      (l) => StringPrototypeIncludes(l, "    at ") && !StringPrototypeIncludes(l, "ext:"),
    );
    return StringPrototypeSlice(ArrayPrototypeJoin(ArrayPrototypeSlice(frames, 0, 8), "\n"), 0, 2048);
  } catch {
    return "";
  }
}
