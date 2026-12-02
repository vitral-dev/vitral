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
  Number,
  ObjectDefineProperty,
  ObjectFreeze,
  ObjectGetOwnPropertyDescriptor,
  ObjectGetPrototypeOf,
  ObjectKeys,
  ReflectApply,
  String,
  TypeError,
  StringFromCharCode,
  StringPrototypeCharCodeAt,
  ArrayPrototypeIncludes,
  SafeSet,
  SafeSetIterator,
  SetPrototypeAdd,
  SetPrototypeClear,
  SetPrototypeDelete,
  StringPrototypeSplit,
  ArrayPrototypeSlice,
  ArrayPrototypeJoin,
  ArrayPrototypeFilter,
  MathMin,
  StringPrototypeIncludes,
  StringPrototypeSlice,
  SafeArrayIterator,
} = primordials;

const WEB = "ext:deno_web/";
const CRYPTO = "ext:deno_crypto/00_crypto.js";
const { DOMException } = loadExtScript(WEB + "01_dom_exception.js");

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
};
const props = {};
for (const name of ObjectKeys(specs)) props[name] = lazy(specs[name], name);
// The WebCrypto classes load through `loadCrypto`, which also puts the work caps in place.
for (const name of ["Crypto", "CryptoKey", "SubtleCrypto"]) {
  props[name] = propNonEnumerableLazyLoaded((m) => m[name], () => loadCrypto());
}

const fn = (spec, key) =>
  propWritable(function () {
    return ReflectApply(loadExtScript(spec)[key], this, arguments);
  });
props.atob = fn(WEB + "05_base64.js", "atob");
props.btoa = fn(WEB + "05_base64.js", "btoa");
props.structuredClone = fn(WEB + "02_structured_clone.js", "structuredClone");
props.performance = propGetterOnly(() => loadExtScript(WEB + "15_performance.js").performance);
props.crypto = propGetterOnly(() => loadCrypto().crypto);

// ---- WebCrypto: bounded work -------------------------------------------------------------------
//
// deno_crypto runs derivations and key generation on tokio's blocking pool. That work cannot be
// cancelled, outlives the invocation and the isolate, and its cost is set by numbers the caller
// passes (PBKDF2 iterations, Argon2 memory, RSA modulus size, XOF output length). So the methods
// that take such parameters are wrapped here, and the limits are applied to a snapshot of the
// algorithm dictionary: each member is read exactly once (a getter cannot answer differently to
// the check and to deno_crypto), and numeric members are replaced by the integer that was checked.
const MAX_PBKDF2_ITERATIONS = 100000; // Cloudflare Workers' limit too.
const MAX_RSA_MODULUS_BITS = 4096;
const MAX_KEY_BITS = 4096; // derived output, derived key, generated HMAC/KMAC key.
const MAX_XOF_BITS = 1 << 20; // cSHAKE/TurboSHAKE/KangarooTwelve output.
const MAX_EXPONENT_BYTES = 8; // deno_crypto accepts only 3 and 65537.

// Every dictionary member deriveBits, deriveKey, generateKey and digest read in this deno_crypto.
const DICT_MEMBERS = [
  "name", "hash", "salt", "iterations", "info", "public", "length", "modulusLength",
  "publicExponent", "namedCurve", "outputLength", "functionName", "customization",
  "domainSeparation",
];
const U32_MEMBERS = ["iterations", "length", "modulusLength", "outputLength"];
const RSA_NAMES = ["rsassa-pkcs1-v1_5", "rsa-pss", "rsa-oaep"];
const MAC_NAMES = ["hmac", "kmac128", "kmac256"];

// Captured now, while the prototypes are pristine.
const byteLengthGetters = [
  ObjectGetPrototypeOf(Uint8Array).prototype,
  ArrayBuffer.prototype,
  DataView.prototype,
].map((proto) => ObjectGetOwnPropertyDescriptor(proto, "byteLength").get);

function byteLengthOf(value) {
  for (let i = 0; i < byteLengthGetters.length; i++) {
    try {
      return ReflectApply(byteLengthGetters[i], value, []);
    } catch {
      // Not that kind of buffer.
    }
  }
  return -1;
}

// deno_crypto matches algorithm names ignoring ASCII case only.
function asciiLower(s) {
  if (s.length > 64) return s; // no algorithm name is that long
  let out = "";
  for (let i = 0; i < s.length; i++) {
    const c = StringPrototypeCharCodeAt(s, i);
    out += StringFromCharCode(c >= 65 && c <= 90 ? c + 32 : c);
  }
  return out;
}

function refuse(kind, message) {
  throw new DOMException(message, kind);
}

// WebIDL `[EnforceRange] unsigned long`: the integer deno_crypto will see for a numeric member.
function toU32(value, what) {
  const n = Number(value);
  if (!(n >= 0 && n <= 4294967295)) throw new TypeError(what + " is out of range");
  return n - (n % 1);
}

// The same, and at most `max`.
function limited(value, max, what) {
  const n = toU32(value, what);
  if (n > max) refuse("OperationError", what + " is above the limit of " + max);
  return n;
}

// A null-prototype copy of an algorithm dictionary; a string identifier is returned as it is.
function snapshot(algorithm) {
  if (algorithm === null || (typeof algorithm !== "object" && typeof algorithm !== "function")) {
    return algorithm;
  }
  const dict = { __proto__: null };
  for (let i = 0; i < DICT_MEMBERS.length; i++) {
    const value = algorithm[DICT_MEMBERS[i]];
    if (value !== undefined) dict[DICT_MEMBERS[i]] = value;
  }
  if (dict.name !== undefined) dict.name = String(dict.name);
  for (let i = 0; i < U32_MEMBERS.length; i++) {
    const key = U32_MEMBERS[i];
    if (dict[key] !== undefined) dict[key] = toU32(dict[key], key);
  }
  return dict;
}

// The lower-cased algorithm name of a snapshot ("" when there is none).
function nameOf(snap) {
  const name = typeof snap === "string" ? snap : typeof snap === "object" && snap !== null ? snap.name : "";
  return typeof name === "string" ? asciiLower(name) : "";
}

function deriveParams(algorithm) {
  const snap = snapshot(algorithm);
  const name = nameOf(snap);
  if (name.length >= 6 && StringPrototypeSlice(name, 0, 6) === "argon2") {
    refuse("NotSupportedError", "Argon2 is not supported");
  }
  if (name === "pbkdf2" && typeof snap === "object" && snap.iterations !== undefined) {
    limited(snap.iterations, MAX_PBKDF2_ITERATIONS, "PBKDF2 iterations");
  }
  return snap;
}

function generateParams(algorithm) {
  const snap = snapshot(algorithm);
  if (typeof snap !== "object" || snap === null) return snap;
  const name = nameOf(snap);
  if (ArrayPrototypeIncludes(RSA_NAMES, name)) {
    if (snap.modulusLength !== undefined) {
      limited(snap.modulusLength, MAX_RSA_MODULUS_BITS, "modulusLength");
    }
    if (snap.publicExponent !== undefined && byteLengthOf(snap.publicExponent) > MAX_EXPONENT_BYTES) {
      refuse("OperationError", "publicExponent is longer than " + MAX_EXPONENT_BYTES + " bytes");
    }
  } else if (ArrayPrototypeIncludes(MAC_NAMES, name) && snap.length !== undefined) {
    limited(snap.length, MAX_KEY_BITS, "length");
  }
  return snap;
}

function digestParams(algorithm) {
  const snap = snapshot(algorithm);
  if (typeof snap === "object" && snap !== null && snap.outputLength !== undefined) {
    limited(snap.outputLength, MAX_XOF_BITS, "outputLength");
  }
  return snap;
}

// `deriveKey`'s `derivedKeyType`: its `length` sets how much the derivation produces.
function derivedKeyType(algorithm) {
  const snap = snapshot(algorithm);
  if (typeof snap === "object" && snap !== null && snap.length !== undefined) {
    limited(snap.length, MAX_KEY_BITS, "length");
  }
  return snap;
}

// Replaces a `SubtleCrypto.prototype` method by an async wrapper that first runs `check(args)`,
// which may replace arguments in place. A throw becomes a rejection, like every SubtleCrypto error.
function capMethod(proto, method, check) {
  const original = proto[method];
  const wrapper = {
    async [method](...args) {
      check(args);
      return await ReflectApply(original, this, args);
    },
  }[method];
  ObjectDefineProperty(wrapper, "length", {
    __proto__: null,
    value: original.length,
    configurable: true,
  });
  ObjectDefineProperty(proto, method, {
    __proto__: null,
    value: wrapper,
    writable: true,
    enumerable: true,
    configurable: true,
  });
}

function capCryptoWork(proto) {
  capMethod(proto, "deriveBits", (a) => {
    if (a.length > 0) a[0] = deriveParams(a[0]);
    if (a.length > 2 && a[2] !== undefined && a[2] !== null) {
      a[2] = limited(a[2], MAX_KEY_BITS, "length");
    }
  });
  capMethod(proto, "deriveKey", (a) => {
    if (a.length > 0) a[0] = deriveParams(a[0]);
    if (a.length > 2) a[2] = derivedKeyType(a[2]);
  });
  capMethod(proto, "generateKey", (a) => {
    if (a.length > 0) a[0] = generateParams(a[0]);
  });
  capMethod(proto, "digest", (a) => {
    if (a.length > 0) a[0] = digestParams(a[0]);
  });
}

// deno_crypto keeps the brand symbols of its keys in per-thread state that `crypto.subtle`'s first
// read registers for the current isolate, and the classes it exports carry static methods that
// mint keys (or hand out the bytes of non-extractable ones) without going through that read.
// Left in reach of user code those statics would build keys with another isolate's symbols, or
// with none, and abort the process. So the symbols are registered here, before any user code
// runs, and the statics are deleted afterwards.
const INTERNAL_STATICS = {
  Crypto: ["registerSymbols", "create"],
  SubtleCrypto: ["create"],
  CryptoKey: ["importSync", "exportNodeMaterial", "fromCloneData"],
};

let cryptoModule;
function loadCrypto() {
  if (cryptoModule === undefined) {
    const loaded = loadExtScript(CRYPTO);
    capCryptoWork(loaded.SubtleCrypto.prototype);
    cryptoModule = loaded;
    // Mints the singletons, which registers this isolate's symbols.
    loaded.crypto.subtle;
    for (const cls of ObjectKeys(INTERNAL_STATICS)) {
      for (const method of INTERNAL_STATICS[cls]) delete loaded[cls][method];
    }
  }
  return cryptoModule;
}
loadCrypto();

// ---- timers: tracked, so an invocation's leftovers can be cancelled -----------------------
//
// deno_web's timers live in deno_core's JS-managed timer lists, whose state is private and whose
// `core` object is frozen, so nothing can be hooked there. Every timer user code can cause is
// therefore created through the wrappers below, which keep the numeric id of each live one.
// Nothing here ever hands a deno_core timer object to user code: such an object is a plain,
// mutable record that is also a node of deno_core's timer lists.
const timerModule = loadExtScript(WEB + "02_timers.js");
// deno_web's timers reject any receiver other than globalThis.
const timers = {
  setTimeout: (...a) => ReflectApply(timerModule.setTimeout, globalThis, a),
  setInterval: (...a) => ReflectApply(timerModule.setInterval, globalThis, a),
  clearTimeout: (id) => ReflectApply(timerModule.clearTimeout, globalThis, [id]),
};
const liveTimers = new SafeSet();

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

// deno_web's `AbortSignal.timeout` stores its deno_core timer object in a field of the signal
// that user code can read (`Object.getOwnPropertySymbols`), so it is replaced by an equivalent
// built on a tracked, numeric timer: the same argument conversion, the same `TimeoutError`.
{
  const webidl = loadExtScript("ext:deno_webidl/00_webidl.js");
  const { AbortController, AbortSignal } = loadExtScript(WEB + "03_abort_signal.js");
  // Captured now: the callbacks run later, after user code could have patched the prototypes.
  const abort = AbortController.prototype.abort;
  const signalOf = ObjectGetOwnPropertyDescriptor(AbortController.prototype, "signal").get;
  ObjectDefineProperty(AbortSignal, "timeout", {
    __proto__: null,
    value: function timeout(millis) {
      const prefix = "Failed to execute 'AbortSignal.timeout'";
      webidl.requiredArguments(arguments.length, 1, prefix);
      millis = webidl.converters["unsigned long long"](millis, prefix, "Argument 1", {
        enforceRange: true,
      });
      const controller = new AbortController();
      // The timer converts its delay to a signed 32-bit integer, which would wrap a huge value
      // around to "now"; every deadline is far shorter than this anyway.
      millis = MathMin(millis, 2 ** 31 - 1);
      const id = timers.setTimeout(() => {
        SetPrototypeDelete(liveTimers, id);
        ReflectApply(abort, controller, [
          new DOMException("The operation was aborted due to timeout", "TimeoutError"),
        ]);
      }, millis);
      SetPrototypeAdd(liveTimers, id);
      return ReflectApply(signalOf, controller, []);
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
    return n;
  },
  pendingTimers() {
    return liveTimers.size;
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
