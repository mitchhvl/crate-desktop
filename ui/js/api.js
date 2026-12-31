// The only connection to the engine: commands go in, one stream of events comes back.

const { invoke, Channel } = window.__TAURI__.core;

/** Call a command. Rejects with an Error whose message can be shown as is. */
export async function call(command, args) {
  try {
    return await invoke(command, args);
  } catch (failure) {
    const error = new Error(failure?.message ?? String(failure));
    error.cancelled = failure?.cancelled === true;
    throw error;
  }
}

/** Start receiving events. Resolves with the current state of everything. */
export function subscribe(onEvent) {
  const events = new Channel();
  let early = [];
  events.onmessage = (event) => (early ? early.push(event) : onEvent(event));
  return {
    snapshot: call("subscribe", { events }),
    /** Call this once the snapshot is on screen: what came in meanwhile goes on top. */
    begin() {
      const waiting = early;
      early = null;
      waiting.forEach(onEvent);
    },
  };
}
