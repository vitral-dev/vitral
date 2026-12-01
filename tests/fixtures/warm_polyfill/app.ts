// Warm scene: a top-level polyfill runs when the scene is evaluated. Because it touches a
// prototype, the isolate drops the warm scene and evaluates it again on the next call.
if (!Array.prototype.lastOf) {
  Object.defineProperty(Array.prototype, "lastOf", { value() { return this[this.length - 1]; }, configurable: true, writable: true });
}

query("polyfill", { access: { public: "fixture: polyfill in a warm scene (warm_scene.rs)" }, args: {}, handler: async () => [1, 2, 3].lastOf() });

