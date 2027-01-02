export const meta = { about: "A few at once per agent, first come, first served", on: "queue" }
export const options = {
  most: { type: "integer", minimum: 1, maximum: 50, default: 5, description: "At once per agent" },
}

export default function ({ waiting, running, machine }, set) {
  // Short of memory: one after the other.
  if (running.length && machine.memory?.available < 0.1 * machine.memory?.total) return
  return waiting.find((one) => running.filter((other) => other.agent === one.agent).length < set.most)
}
