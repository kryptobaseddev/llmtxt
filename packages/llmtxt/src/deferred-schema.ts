// Public schema values must remain synchronous objects. Zod initializes a
// process-wide registry on import, so build each schema on first inspection.
export function deferredSchema<T extends object>(build: () => T): T {
  const target = {} as T;
  let ready = false;
  function schema(): T {
    if (!ready) {
      const value = build();
      Object.setPrototypeOf(target, Object.getPrototypeOf(value));
      Object.defineProperties(target, Object.getOwnPropertyDescriptors(value));
      ready = true;
    }
    return target;
  }
  return new Proxy(target, {
    get: (_, key, receiver) => Reflect.get(schema(), key, receiver),
    has: (_, key) => Reflect.has(schema(), key),
    ownKeys: () => Reflect.ownKeys(schema()),
    getPrototypeOf: () => Reflect.getPrototypeOf(schema()),
    getOwnPropertyDescriptor: (_, key) => Reflect.getOwnPropertyDescriptor(schema(), key),
    set: (_, key, value) => Reflect.set(schema(), key, value),
    defineProperty: (_, key, desc) => Reflect.defineProperty(schema(), key, desc),
    deleteProperty: (_, key) => Reflect.deleteProperty(schema(), key),
    setPrototypeOf: (_, proto) => Reflect.setPrototypeOf(schema(), proto),
    preventExtensions: () => Reflect.preventExtensions(schema()),
  });
}

export function zodSchema<T extends object>(build: (z: typeof import('zod').z) => T): T {
  return deferredSchema(() => build(process.getBuiltinModule('module').createRequire(import.meta.url)('zod').z));
}
