// Installs the web-standard globals on top of the Deno extension crates (which ship
// their JS as lazy-loaded scripts and leave the global wiring to the embedder), and
// wraps `fetch` and the timers so the engine can cancel everything a call left behind.
import { core } from "ext:core/mod.js";

const {
  defineGlobalProperties,
  propNonEnumerableLazyLoaded,
  propWritable,
  propGetterOnly,
  loadExtScript,
} = core;

const lazy = (spec, key) =>
  propNonEnumerableLazyLoaded((m) => m[key], () => loadExtScript(spec));

const WEB = "ext:deno_web/";
const FETCH = "ext:deno_fetch/";
const specs = {
  AbortController: [WEB + "03_abort_signal.js"],
  AbortSignal: [WEB + "03_abort_signal.js"],
  Event: [WEB + "02_event.js"],
  EventTarget: [WEB + "02_event.js"],
  ErrorEvent: [WEB + "02_event.js"],
  CloseEvent: [WEB + "02_event.js"],
  CustomEvent: [WEB + "02_event.js"],
  MessageEvent: [WEB + "02_event.js"],
  ProgressEvent: [WEB + "02_event.js"],
  PromiseRejectionEvent: [WEB + "02_event.js"],
  DOMException: [WEB + "01_dom_exception.js"],
  URL: [WEB + "00_url.js"],
  URLSearchParams: [WEB + "00_url.js"],
  URLPattern: [WEB + "01_urlpattern.js"],
  TextEncoder: [WEB + "08_text_encoding.js"],
  TextDecoder: [WEB + "08_text_encoding.js"],
  TextEncoderStream: [WEB + "08_text_encoding.js"],
  TextDecoderStream: [WEB + "08_text_encoding.js"],
  ReadableStream: [WEB + "06_streams.js"],
  ReadableStreamDefaultReader: [WEB + "06_streams.js"],
  ReadableStreamBYOBReader: [WEB + "06_streams.js"],
  ReadableByteStreamController: [WEB + "06_streams.js"],
  ReadableStreamDefaultController: [WEB + "06_streams.js"],
  ReadableStreamBYOBRequest: [WEB + "06_streams.js"],
  WritableStream: [WEB + "06_streams.js"],
  WritableStreamDefaultWriter: [WEB + "06_streams.js"],
  WritableStreamDefaultController: [WEB + "06_streams.js"],
  TransformStream: [WEB + "06_streams.js"],
  TransformStreamDefaultController: [WEB + "06_streams.js"],
  ByteLengthQueuingStrategy: [WEB + "06_streams.js"],
  CountQueuingStrategy: [WEB + "06_streams.js"],
  CompressionStream: [WEB + "14_compression.js"],
  DecompressionStream: [WEB + "14_compression.js"],
  Blob: [WEB + "09_file.js"],
  File: [WEB + "09_file.js"],
  FileReader: [WEB + "10_filereader.js"],
  Performance: [WEB + "15_performance.js"],
  PerformanceEntry: [WEB + "15_performance.js"],
  PerformanceMark: [WEB + "15_performance.js"],
  PerformanceMeasure: [WEB + "15_performance.js"],
  Headers: [FETCH + "20_headers.js"],
  FormData: [FETCH + "21_formdata.js"],
  Request: [FETCH + "23_request.js"],
  Response: [FETCH + "23_response.js"],
  Crypto: ["ext:deno_crypto/00_crypto.js"],
  CryptoKey: ["ext:deno_crypto/00_crypto.js"],
  SubtleCrypto: ["ext:deno_crypto/00_crypto.js"],
};
const props = {};
for (const name of Object.keys(specs)) props[name] = lazy(specs[name][0], name);

const fn = (spec, key) => propWritable(function () {
  return loadExtScript(spec)[key].apply(this, arguments);
});
props.atob = fn(WEB + "05_base64.js", "atob");
props.btoa = fn(WEB + "05_base64.js", "btoa");
props.structuredClone = fn(WEB + "02_structured_clone.js", "structuredClone");
props.reportError = fn(WEB + "02_event.js", "reportError");
props.performance = propGetterOnly(() => loadExtScript(WEB + "15_performance.js").performance);
props.crypto = propGetterOnly(() => loadExtScript("ext:deno_crypto/00_crypto.js").crypto);

// ---- timers: tracked, so a call's leftovers can be cancelled -------------------------
const timerModule = loadExtScript(WEB + "02_timers.js");
// deno_web's timers reject any receiver other than globalThis.
const timers = {
  setTimeout: (...a) => Reflect.apply(timerModule.setTimeout, globalThis, a),
  setInterval: (...a) => Reflect.apply(timerModule.setInterval, globalThis, a),
  clearTimeout: (...a) => Reflect.apply(timerModule.clearTimeout, globalThis, a),
  clearInterval: (...a) => Reflect.apply(timerModule.clearInterval, globalThis, a),
};
const liveTimers = new Set();
props.setTimeout = propWritable(function setTimeout(cb, delay, ...args) {
  const id = timers.setTimeout(function () {
    liveTimers.delete(id);
    return Reflect.apply(cb, this, arguments);
  }, delay, ...args);
  liveTimers.add(id);
  return id;
});
props.setInterval = propWritable(function setInterval(cb, delay, ...args) {
  const id = timers.setInterval(cb, delay, ...args);
  liveTimers.add(id);
  return id;
});
props.clearTimeout = propWritable(function clearTimeout(id) {
  liveTimers.delete(id);
  return timers.clearTimeout(id);
});
props.clearInterval = propWritable(function clearInterval(id) {
  liveTimers.delete(id);
  return timers.clearInterval(id);
});

// ---- fetch: scheme filter, wall-clock timeout, response size cap, cancellation -------
const cfg = { wrap: true, capBytes: 1 << 20, timeoutMs: 30000 };
const inflight = new Set();
const rawSetTimeout = timers.setTimeout;
const rawClearTimeout = timers.clearTimeout;

async function guardedFetch(input, init) {
  const origFetch = loadExtScript(FETCH + "26_fetch.js").fetch;
  if (!cfg.wrap) return origFetch(input, init);
  const { Request, Response } = globalThis;
  const href = input instanceof Request ? input.url : String(input);
  const scheme = new globalThis.URL(href).protocol;
  if (scheme !== "http:" && scheme !== "https:") {
    throw new TypeError("fetch: only http and https");
  }
  const ctl = new globalThis.AbortController();
  inflight.add(ctl);
  const timer = rawSetTimeout(
    () => ctl.abort(new globalThis.DOMException("fetch timed out", "TimeoutError")),
    cfg.timeoutMs,
  );
  const done = () => {
    rawClearTimeout(timer);
    inflight.delete(ctl);
  };
  ctl.signal.addEventListener("abort", done, { once: true });
  const upstream = init?.signal ?? (input instanceof Request ? input.signal : null);
  if (upstream) {
    if (upstream.aborted) ctl.abort(upstream.reason);
    else upstream.addEventListener("abort", () => ctl.abort(upstream.reason), { once: true });
  }
  let res;
  try {
    res = await origFetch(input, { ...init, signal: ctl.signal });
  } catch (e) {
    done();
    throw e;
  }
  const declared = Number(res.headers.get("content-length"));
  if (declared > cfg.capBytes) {
    const err = new RangeError("fetch: response exceeds " + cfg.capBytes + " bytes");
    ctl.abort(err);
    done();
    throw err;
  }
  if (res.body === null) {
    done();
    return res;
  }
  let total = 0;
  const body = res.body.pipeThrough(new globalThis.TransformStream({
    transform(chunk, c) {
      total += chunk.byteLength;
      if (total > cfg.capBytes) {
        const err = new RangeError("fetch: response exceeds " + cfg.capBytes + " bytes");
        ctl.abort(err);
        throw err;
      }
      c.enqueue(chunk);
    },
    flush() {
      done();
    },
  }));
  const out = new Response(body, {
    status: res.status,
    statusText: res.statusText,
    headers: res.headers,
  });
  for (const k of ["url", "redirected", "type"]) {
    Object.defineProperty(out, k, { value: res[k], configurable: true });
  }
  return out;
}
props.fetch = propWritable(function fetch(input, init) {
  return guardedFetch(input, init);
});

defineGlobalProperties(globalThis, props);

// ---- control surface for the embedder (taken and removed from globalThis by Rust) ----
const allNames = Object.keys(props);
globalThis.__vitral_ctl = {
  configure(o) {
    Object.assign(cfg, o);
  },
  cancelAll() {
    const out = { timers: liveTimers.size, fetches: inflight.size };
    for (const id of [...liveTimers]) {
      timers.clearTimeout(id);
      timers.clearInterval(id);
    }
    liveTimers.clear();
    for (const c of [...inflight]) c.abort(new globalThis.DOMException("call ended", "AbortError"));
    return out;
  },
  pending() {
    return { timers: liveTimers.size, fetches: inflight.size };
  },
  // Evaluates every lazily loaded script (globals plus the ones only reached through calls).
  touchAll(o) {
    const skip = new Set(o?.skip ?? []);
    let n = 0;
    for (const k of allNames) {
      if (!skip.has(k) && typeof globalThis[k] !== "undefined") n++;
    }
    for (const s of [FETCH + "26_fetch.js", WEB + "05_base64.js", WEB + "02_structured_clone.js", WEB + "02_event.js"]) {
      loadExtScript(s);
    }
    return n;
  },
};
