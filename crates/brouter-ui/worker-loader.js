// Classic Web Worker bootstrap for the Trunk-bundled `brouter-worker` WASM engine.
// Catches initialization failures and reports them cleanly to the main thread so the UI
// can fall back gracefully instead of emitting unhandled worker errors.
(function () {
  try {
    importScripts("./brouter-worker.js");
    wasm_bindgen("./brouter-worker_bg.wasm").catch(function (err) {
      self.postMessage(
        JSON.stringify({
          type: "InitError",
          error: String(err),
        })
      );
    });
  } catch (err) {
    self.postMessage(
      JSON.stringify({
        type: "InitError",
        error: String(err),
      })
    );
  }
})();
