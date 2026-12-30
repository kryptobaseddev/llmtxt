/** The WASM throws plain strings. Callers expect an Error with a message. */
export function withError<T>(run: () => T): T {
  try {
    return run();
  } catch (error) {
    throw error instanceof Error ? error : new Error(String(error));
  }
}
