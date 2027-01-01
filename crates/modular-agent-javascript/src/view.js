(describe, read, has, keys, finish, replace) => {
    "use strict";
    // Capture intrinsics before any user code runs. In particular, patched
    // collection methods must never get a reference to a native handle.
    const { WeakMap, Map, Proxy, TypeError, RangeError } = globalThis;
    const weakGet = Function.prototype.call.bind(WeakMap.prototype.get);
    const weakSet = Function.prototype.call.bind(WeakMap.prototype.set);
    const mapGet = Function.prototype.call.bind(Map.prototype.get);
    const mapSet = Function.prototype.call.bind(Map.prototype.set);
    const { is, getPrototypeOf, prototype } = Object;
    const { isArray } = Array;
    const { get } = Reflect;

    function immutable() {
        throw new TypeError("Input is read-only");
    }

    // Saved views can be returned or updated later in the same stream.
    // Weak keys let unreferenced views release their native inputs.
    const originals = new WeakMap();
    // Primitive strings cannot be weak keys. Clear this map after each call,
    // including when a property was read lazily through an older view.
    let strings;

    function original(value) {
        if (typeof value === "string") return strings && mapGet(strings, value);
        const raw = weakGet(originals, value);
        if (raw !== undefined) return raw;
        if (typeof value === "object" && value !== null && !isArray(value)) {
            const proto = getPrototypeOf(value);
            if (proto !== null && proto !== prototype) {
                throw new TypeError("Expected a plain object");
            }
        }
    }

    function view(raw) {
        if (raw === null || typeof raw !== "object") return raw;
        const info = describe(raw);
        if (typeof info === "string") {
            strings ??= new Map();
            mapSet(strings, info, raw);
            return info;
        }

        const array = typeof info === "number";
        if (array && info > 0xffffffff) throw new RangeError("Array too long");
        const target = array ? [] : { __proto__: null };
        const cache = { __proto__: null };
        function child(key) {
            if (key in cache) return cache[key];
            const value = view(read(raw, key));
            if (value !== undefined) cache[key] = value;
            return value;
        }

        const proxy = new Proxy(target, {
            __proto__: null,
            get(target, key, receiver) {
                if (array && key === "length") return info;
                if (typeof key === "string") {
                    const value = child(key);
                    if (value !== undefined) return value;
                }
                return get(target, key, receiver);
            },
            has(target, key) {
                return (typeof key === "string" && has(raw, key)) || key in target;
            },
            ownKeys: () => keys(raw),
            getOwnPropertyDescriptor(target, key) {
                if (array && key === "length") {
                    return { __proto__: null, value: info, writable: true,
                        enumerable: false, configurable: false };
                }
                if (typeof key !== "string" || !has(raw, key)) return;
                // Object.keys must not materialize the values it enumerates.
                return { __proto__: null, get: () => child(key),
                    enumerable: true, configurable: true };
            },
            set: immutable,
            deleteProperty: immutable,
            defineProperty: immutable,
            setPrototypeOf: immutable,
            preventExtensions: immutable,
        });
        weakSet(originals, proxy, raw);
        return proxy;
    }

    function update(root, path, value) {
        const raw = weakGet(originals, root);
        if (raw === undefined) throw new TypeError("Expected an input view");
        return view(replace(original, raw, path, value));
    }

    function run(fn, input) {
        try {
            const x = view(input);
            const result = fn(x, update);
            if (!is(result, x)) return finish(original, result);
        } finally {
            strings = undefined;
        }
    }

    // Keep native handles out of promises. Only public views are passed to
    // resolve, even when user code has installed a "then" getter.
    let active, current;
    function argument(grant, value) {
        if (grant !== active) throw new TypeError("Host call has expired");
        // Forward x itself with its exact Core representation.
        return is(value, current) ? undefined : finish(original, value);
    }

    function makeOutput(request) {
        return async function output(port, value) {
            if (typeof port !== "string") throw new TypeError("Invalid output port value");
            return request(port, argument(output, value));
        };
    }

    function makeHost(request) {
        return async function host(operation, input) {
            return request(operation, argument(host, input));
        };
    }

    function start(fn, input, request, method, port) {
        current = view(input);
        active = method === undefined ? makeHost(request) : makeOutput(request);
        return fn(current, update, active, method, port);
    }

    function end(result, discard) {
        active = undefined;
        try {
            if (!discard && !is(result, current)) return finish(original, result);
        } finally {
            current = strings = undefined;
        }
    }

    return { run, start, view, end };
}
