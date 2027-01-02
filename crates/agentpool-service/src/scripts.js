// What a script finds besides JavaScript itself. The functions with `__` are the server's.

const text = (value) => {
  if (typeof value === "string") return value;
  if (value instanceof Error) return String(value);
  try {
    return JSON.stringify(value) ?? String(value);
  } catch {
    return String(value);
  }
};
const log = (...values) => __log(values.map(text).join(" "));

let shown = 0;
const display = (id, data) => {
  if (++shown > 1000) throw new Error("Too many shows or updates (at most 1000).");
  if (data === undefined) throw new TypeError("Nothing to show. Give show(data) a value.");
  id ??= "show-" + shown;
  __show(id, data);
  return id;
};
const show = (data) => {
  const id = display(undefined, data);
  return { update: (data) => { display(id, data); } };
};

const folder = async (options = {}) => {
  const { path } = await __folder(options);
  return {
    path,
    keep: async () => await __keep(path),
    restore: async (id) => await __restore(path, id),
  };
};

const ask = async (request) => {
  const { onQuestion, ...rest } = request ?? {};
  if (onQuestion === undefined) return await __ask(rest);
  if (typeof onQuestion !== "function") throw new TypeError("`onQuestion` has to be a function.");
  const id = __open();
  return await new Promise((resolve, reject) => {
    __ask(rest, id).then(resolve, reject);
    const fail = (error) => {
      __stop(id);
      reject(error);
    };
    const answer = async ([key, question]) => __answer(key, await onQuestion(question));
    const listen = async () => {
      // One may take long, and others can come meanwhile.
      for (let next; (next = await __question(id)); ) answer(next).catch(fail);
    };
    listen().catch(fail);
  });
};
const event = async (names, filter, options) => {
  if (options === undefined && filter && typeof filter === "object") {
    options = filter;
    filter = undefined;
  }
  if (filter != null && typeof filter !== "function") {
    throw new TypeError("The filter of `event` has to be a function.");
  }
  const timeout = options?.timeout ?? undefined;
  if (timeout !== undefined && !(typeof timeout === "number" && timeout >= 0)) {
    throw new TypeError("The `timeout` of `event` has to be a number of milliseconds.");
  }
  const end = timeout === undefined ? undefined : Date.now() + timeout;
  for (let last = 0; ; ) {
    const left = end === undefined ? undefined : end - Date.now();
    const next = await __next([names ?? []].flat(), last, left);
    if (!next) return null;
    last = next[0];
    if ((!filter || (await filter(next[1]))) && __take(last)) return next[1];
  }
};
const say = (data) => __say(data === undefined ? "" : text(data));
const emit = (name, data) => __emit(name, data);
const agents = async (request) => {
  return await __agents(request ?? {});
};
const sessions = async (request) => {
  return await __sessions(request ?? {});
};
const result = async (id) => {
  return await __result(id);
};
const sleep = async (ms) => {
  await __sleep(ms);
};

const mcp = (server) => new Promise((resolve, reject) => {
  __mcp(server).then((tools) => {
    const functions = Object.create(null);
    let then;
    for (const {name, description, inputSchema} of tools) {
      const call = async (args = {}) => await __mcp(server, name, args);
      call.description = description;
      call.inputSchema = inputSchema;
      if (name === "then") then = call;
      else functions[name] = call;
    }
    // A tool named "then" would make the object look like another promise.
    resolve(functions);
    if (then) functions.then = then;
  }).catch(reject);
});

const tools = {};
for (const name of __toolNames) {
  tools[name] = async (request = {}) => await __tool(name, request);
}

return {
  mcp, tools, decide: tools.decide,
  run: async (name, args = {}) => await __tool("run_script", { name, args }, true),
  ask, agents, sessions, result, event, emit, sleep, show, say, folder,
  console: { log, info: log, debug: log, warn: log, error: log, dir: log, table: log },
};
