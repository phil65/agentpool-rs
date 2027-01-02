// Private to one run. A context is [visit, parent, pending point].
// mark returns the last argument unchanged, *after* nested calls and awaits.
// For calls without arguments it returns the callee instead.
let next = 1, current;
const probes = {
  root: [1, null, null],
  mark: (value, context, step, target) => {
    current = context && [context, step, target];
    return value;
  },
  enter: (target, created, definition, args) => {
    const call = current;
    current = null;
    const matched = call && call[2] === target;
    const parent = matched ? call[0] : created;
    if (!parent) return null;
    const via = !matched ? "inline" : call[1] === null ? "entry" : "call";
    const step = via === "call" ? call[1] : definition;
    const visit = ++next;
    return [visit, parent[0], [step, visit, parent[0], parent[2], false, definition, via, args]];
  },
  control: (context, step, round) => {
    if (!context) return null;
    const visit = round ? ++next : context[0];
    const parent = round ? context[0] : context[1];
    return [visit, parent, [step, visit, parent, context[2], false, null, null, null]];
  }
};

// Copy only plain data, using the original intrinsics. No getters, toJSON,
// iterators or string coercion. Cycles exhaust the small depth budget.
const keys = Object.keys, proto = Object.getPrototypeOf, plain = Object.prototype;
const descriptor = Object.getOwnPropertyDescriptor, create = Object.create;
const isArray = Array.isArray, finite = Number.isFinite, own = Object.hasOwn;
const labels = args => {
  if (!args) return null;
  let left = 128, units = 65536;
  const copy = (value, depth) => {
    if (--left < 0 || depth > 8) throw null;
    if (typeof value === "string") {
      units -= value.length;
      if (units < 0) throw null;
      return value;
    }
    if (value === null || typeof value === "boolean" || finite(value)) return value;
    if (typeof value !== "object") throw null;
    const array = isArray(value);
    if (!array && proto(value) !== plain && proto(value) !== null) throw null;
    const names = keys(value);
    if (names.length > left || (array && names.length !== value.length)) throw null;
    const result = array ? [] : create(null);
    for (let i = 0; i < names.length; i++) {
      const key = names[i];
      units -= key.length;
      if (units < 0) throw null;
      const data = descriptor(value, key);
      if (!data || !own(data, "value")) throw null;
      result[key] = copy(data.value, depth + 1);
    }
    return result;
  };
  try { return copy(args, 0); } catch { return null; }
};

// Only a real host call drains pending points. Sibling async calls share
// their enclosing point and report it once. Drop argument references then.
const capture = stack => {
  // A prelude helper can dispatch several hosts at this site. Each
  // capture is checked against the program frame before it is accepted.
  const call = current;
  if (!call || call[2] !== null) return stack;
  const context = call[0], points = [];
  for (let p = context[2]; p && !p[4]; p = p[3]) {
    points[points.length] = [p[0], p[1], p[2], p[5], p[6], labels(p[7])];
    p[4] = true;
    p[7] = null;
  }
  if (points.length) report(stack, call[1], points);
  return [stack, call[1], context[0], context[1]];
};
