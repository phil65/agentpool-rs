// Private to one run. A context is [visit, parent, pending control point].
// mark returns the last argument unchanged, *after* nested calls and awaits.
// For calls without arguments it returns the callee instead.
let next = 1, current;
const probes = {
  root: [1, null, null],
  mark: (value, context, step, target) => {
    current = context && [context, step, target];
    return value;
  },
  enter: target => {
    const call = current;
    current = null;
    if (!call || call[2] !== target) return null;
    const caller = call[0];
    return [++next, caller[0], caller[2]];
  },
  control: (context, step, round) => {
    if (!context) return null;
    const visit = round ? ++next : context[0];
    const parent = round ? context[0] : context[1];
    return [visit, parent, [step, visit, parent, context[2], false]];
  }
};

// Only a real host call drains pending points. Sibling async calls share
// their enclosing point and report it once. No history is kept here.
const capture = stack => {
  const call = current;
  current = null;
  if (!call || call[2] !== null) return stack;
  const context = call[0], points = [];
  for (let p = context[2]; p && !p[4]; p = p[3]) {
    points[points.length] = [p[0], p[1], p[2]];
    p[4] = true;
  }
  return [stack, call[1], context[0], context[1], points];
};
