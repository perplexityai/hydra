// Code Mode surface. This closure retains the bridge and promise
// resolvers; scripts only receive the public API.
(bridge, definitions) => {
  const MODULES_UNAVAILABLE = 'Code Mode scripts cannot load modules';
  // The names the language and JSON reach for on their own; answering one with a
  // callable would place a tool call as a side effect of printing the surface.
  const RUNTIME_PROBES = new Set(['then', 'toJSON', 'toString', 'valueOf', 'constructor']);
  const IMAGE_DATA_URL = /^data:(image\/[a-zA-Z0-9.+-]+);base64,([A-Za-z0-9+/]+={0,2})$/;
  const parse = JSON.parse.bind(JSON);
  const stringify = JSON.stringify.bind(JSON);
  const toText = String;
  const wellFormed = Function.prototype.call.bind(String.prototype.toWellFormed);
  const rendered = value => {
    switch (typeof value) {
      case 'string':
        return value;
      case 'object':
      case 'function':
      case 'symbol':
        return value === null ? 'null' : (stringify(value) ?? 'undefined');
      default:
        return toText(value);
    }
  };
  const pending = new Map();
  const timers = new Map();
  let placedTimers = 0;

  class ToolError extends Error {
    constructor(message) {
      super(message);
      this.name = 'ToolError';
    }
  }

  const offered = new Set(definitions.map(({name}) => name));
  const call = (name, args) => {
    if (!offered.has(name)) {
      return Promise.reject(new ToolError(`the cell has no tool named ${name}`));
    }
    return new Promise((resolve, reject) => {
      const id = bridge('call', stringify({name, arguments: args ?? {}}));
      pending.set(id, {resolve, reject});
    });
  };

  Object.assign(globalThis, {
    tools: new Proxy({}, {
      get: (held, key) => {
        if (typeof key !== 'string') return undefined;
        if (RUNTIME_PROBES.has(key) && !offered.has(key)) return Reflect.get(held, key);
        return args => call(key, args);
      },
    }),
    ALL_TOOLS: Object.freeze(definitions.map(({name, description}) => Object.freeze({name, description}))),
    text: value => bridge('text', wellFormed(rendered(value))),
    image: url => {
      const match = typeof url === 'string' ? IMAGE_DATA_URL.exec(url) : null;
      if (match === null || match[2].length % 4 !== 0) {
        throw new TypeError('image() expects a nonempty inline base64 image data URL');
      }
      bridge('image', url);
    },
    ToolError,
    setTimeout: (callback, delay = 0, ...args) => {
      if (typeof callback !== 'function') throw new TypeError('setTimeout expects a function');
      const id = ++placedTimers;
      const ms = Number(delay);
      bridge('timer', stringify({id: String(id), delay: ms > 0 ? ms : 0}));
      timers.set(String(id), () => callback(...args));
      return id;
    },
    clearTimeout: id => {
      if (timers.delete(String(id))) bridge('clear_timer', String(id));
    },
    require: () => {
      throw new Error(MODULES_UNAVAILABLE);
    },
  });
  return (kind, id, payload, failed) => {
    if (kind === 'timer') {
      const callback = timers.get(id);
      timers.delete(id);
      if (callback) callback();
    } else {
      const promise = pending.get(id);
      pending.delete(id);
      if (promise) {
        if (failed) promise.reject(new ToolError(payload));
        else promise.resolve(parse(payload));
      }
    }
  };
}
