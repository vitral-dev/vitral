// Stand-in for the `deno_telemetry` extension: `deno_fetch/26_fetch.js` loads it unconditionally
// and reads `internals.__telemetry`. Tracing is off, so none of the span functions run.
(function () {
const { internals } = __bootstrap;
const DID_NOT_ENTER = Symbol("DID_NOT_ENTER");
internals.__telemetry = {
  TRACING_ENABLED: false,
  METRICS_ENABLED: false,
  PROPAGATORS: [],
  DID_NOT_ENTER,
  ContextManager: { active() { return undefined; } },
  builtinTracer() { throw new Error("tracing is disabled"); },
  enterSpan() { return DID_NOT_ENTER; },
  exitSpan() {},
};
})();
