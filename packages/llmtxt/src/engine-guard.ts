type Method = (...args: unknown[]) => unknown;
interface Handle {
  __wbg_ptr: number;
  __destroy_into_raw(): number;
  free(): void;
}

/** A call that stopped inside WASM, as opposed to one that returned an error. */
function crashed(error: unknown): boolean {
  // By name, because an error of another realm (vm contexts, jest) is no instance of ours.
  // No regular expression: near the end of the stack compiling one fails too.
  const { name, message } = (error ?? {}) as Partial<Error>;
  return name === 'RuntimeError'
    || (name === 'RangeError' && String(message).includes('call stack'));
}

/**
 * Retire an engine when one of its calls crashes. A crash leaves locks held and memory
 * half written, so later calls would fail or give wrong results.
 *
 * @param engine - A freshly loaded wasm-bindgen module, used by nobody else.
 * @param retire - Called once, before the crash is reported.
 * @returns The same functions and classes. After a crash they throw, and free() does nothing.
 */
export function guardEngine<T extends object>(engine: T, retire: () => void): T {
  let broken = false;

  function run<R>(call: () => R): R {
    if (broken) {
      throw new Error('llmtxt: the engine was restarted after a crash. Open this pack or session again');
    }
    let result: R;
    try {
      result = call();
    } catch (error) {
      if (!crashed(error)) throw error;
      if (!broken) {
        broken = true;
        retire();
      }
      throw new Error('llmtxt: the engine crashed on this input and was restarted', { cause: error });
    }
    // A callback crashed the engine and caught the error, so this result cannot be trusted.
    if (broken) throw new Error('llmtxt: the engine crashed in a callback of this call and was restarted');
    return result;
  }

  // The generated finalizers would call into a retired engine and crash the process.
  const unclosed = new FinalizationRegistry<Handle>((handle) => {
    try {
      handle.free();
    } catch {
      // Nobody is left to tell. The next call gets a new engine.
    }
  });

  interface HandleClass {
    new (...args: unknown[]): Handle;
    prototype: Handle;
    __wrap?(pointer: number): Handle;
  }

  function guardClass(type: HandleClass) {
    const guardMethod = (method: Method) => function (this: Handle, ...args: unknown[]) {
      return run(() => method.apply(this, args));
    };
    for (const [name, property] of Object.entries(Object.getOwnPropertyDescriptors(type.prototype))) {
      if (name === 'constructor' || name === 'free' || name.startsWith('__')) continue;
      if (property.get) property.get = guardMethod(property.get);
      if (property.set) property.set = guardMethod(property.set);
      if (typeof property.value === 'function') property.value = guardMethod(property.value);
      Object.defineProperty(type.prototype, name, property);
    }
    const { free } = type.prototype;
    type.prototype.free = function () {
      unclosed.unregister(this);
      if (broken) this.__destroy_into_raw();
      else run(() => free.call(this));
    };
    if (Symbol.dispose in type.prototype) {
      Object.defineProperty(type.prototype, Symbol.dispose, { value: type.prototype.free });
    }
    function adopt(handle: Handle): Handle {
      // Taking the pointer cancels the generated finalizer.
      const pointer = handle.__destroy_into_raw();
      handle.__wbg_ptr = pointer;
      const twin = Object.create(type.prototype) as Handle;
      twin.__wbg_ptr = pointer;
      unclosed.register(handle, twin, handle);
      return handle;
    }
    // The generated code makes the objects that functions return with __wrap.
    const { __wrap: wrap } = type;
    if (wrap) type.__wrap = (pointer) => adopt(wrap.call(type, pointer));
    return new Proxy(type, {
      construct(target, args, newTarget) {
        return adopt(run(() => Reflect.construct(target, args, newTarget)) as Handle);
      },
    });
  }

  const guarded: Record<string, unknown> = {};
  for (const [name, value] of Object.entries(engine)) {
    if (typeof value !== 'function') guarded[name] = value;
    else if ('free' in (value.prototype ?? {})) guarded[name] = guardClass(value as never);
    else guarded[name] = (...args: unknown[]) => run(() => (value as Method)(...args));
  }
  return guarded as T;
}
