// Stand-in for `deno_telemetry`'s util module (see telemetry.ts).
(function () {
const { internals } = __bootstrap;
internals.__telemetryUtil = {
  updateSpanFromClientResponse() {},
  updateSpanFromError() {},
  updateSpanFromRequest() {},
};
})();
