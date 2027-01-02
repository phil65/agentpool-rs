Run a JavaScript program (types are allowed) that prompts agents, waits, decides and goes on. It costs no tokens while it waits, and only what it returns comes back to you. Runs in the background if the client supports tasks. Give inline `code` or a saved `name` from `scripts`. For a saved program, put its inputs and options together in `args`. Inline code takes top-level `await` and `return`. Use tools and agents for individual file operations, network and shell access.

ask({agent | pick, prompt, cwd?, session?, fork?, fork_cursor?, delivery?, schema?, worktree?, files?, options?, permissions?, system_prompt?, directories?, mcp_servers?, meta?, onQuestion?}): the parameters of the tool `ask_agent`. Gives {agent, session, text, value?: the answer after the `schema`, worktree?: {folder, commits?, diff?, removed?}, media?: pictures and sound, each a file {type, bytes, file, from?: title of the tool call that returned it, else it is in the answer}, media_left_out?, usage?: {context?: tokens in it, context_size?, tokens?: by this prompt, session_cost?, currency?}, changed?: fields changed by prompt programs, permissions_allowed?: how many, by the user's setting for the agent, picked?, model?, values?, stopped_early?}, and throws an Error if it fails. With `pick.count`: {answers: [one of these each, with `error` if it failed], about?}. Use `fork: session` to branch its history into a new session. Pass a `session` back to go on in it; if it still works, `delivery: "steer"` brings the prompt into the running turn and gives {agent, session, delivered: "steered"}, and "queue" waits for its end.
onQuestion(question): answers what the agent asks, else your user is asked. The question: {agent, session, kind, message} and for a "permission" {options: [{id, name, allows}], command?, tool?: {title, kind?, input?, files?}}, answered with the `id` of an option, true (allow once) or false; for a "form" {schema}, answered with an object or false; for a "link" {url}, answered with true or false. Return nothing to leave it to your user. Permissions that the user's setting allows don't come here, unless with `permissions: "ask"`.
Use `const dir = await folder({from: cwd})` for an independent project copy (Git history, no remote) or `await folder()` to start empty, then pass `cwd: dir.path` to ask. Between asks, `const id = await dir.keep()` and `await dir.restore(id)` save and restore the same path including ignored files and `.git` until the server forgets the script.
event(names?, filter?, {timeout: ms}?): the next event with one of the names (a string or a list) for which the function `filter` is true; null after the timeout. Events since the start of the program wait until they are taken, so none is missed between two calls. They come from all clients of the server:
- turn_ended {agent, session, cwd, client?, script?, and what `ask` gives, or error}: a prompt is done
- question {agent, session, cwd, client?, script?, and the question as above}
- tool_call_ended {agent, session, cwd, client?, script?, subagent?, call, title, kind?, status: "completed" | "failed" | "cancelled", input?, output?, text?, diff?, files?}
- wait_ended {id, label, answer}: a server wait ended, also on timeout or cancellation
- agent_started {agent}, agent_ended {agent, reason}: its process
emit(name, data): an event of your own, {name, script, data}, for all scripts, this one too.
Every server tool is available as `await tools.name(request)`, for example `await tools.mcp_servers()`, with JSON text parsed and other text returned as a string. `decide(request)` is short for `tools.decide(request)`.
`const server = await mcp(name)` connects to a named server from `mcp_servers` for this script, with one function per tool (see `Object.keys(server)`, `server.tool.description` and `server.tool.inputSchema`). `await server.tool(args)` gives structured data, parsed JSON or text, wrapped as `{value, media}` with files for pictures and sound, and throws on error.
agents({agent?, search?, pick?, limit?}) returns the object from `agent_info`. Use agents({measures: true}) alone for {measures, min_only} without starting agents. Each model and each `ask` answer with a `pick` has the `values` that counted, or all known measures with `pick.all_values: true`.
sessions({text?, folder?, since?, jq?, ...}): the result of `past_sessions`, as an object.
run(name, args?): run a saved program here with the same inputs and options as `run_script` and get its result.
result(id): what another script has returned.
say(text) tells you something while the program goes on, if it is worth your attention before the end: a result you can use already, something that goes wrong. Keep it short; it comes with the result, too, and only then if your client can't bring it earlier.
show(data) displays text, JSON or a picture from media in script_trace. Its handle has .update(data) to replace it.
sleep(ms). console.log(...): the last lines come with the result. args, cwd, and script: its own ID.

All of them but console.log, emit, say, show and its update give promises. Prompts that still run when the program ends are cancelled, so await what you need.

Two opinions, and a third if they differ:
const schema = {type: "object", properties: {ok: {type: "boolean"}, why: {type: "string"}}, required: ["ok", "why"]}
const prompt = "Review the last commit for bugs."
const both = await Promise.all(["codex", "claude"].map(agent => ask({agent, prompt, schema})))
if (both[0].value.ok === both[1].value.ok) return both.map(it => it.value)
return (await ask({agent: "gemini", prompt: `Settle this: ${JSON.stringify(both.map(it => it.value))}`})).text

When somebody else's prompt in this folder is done, have its changes reviewed:
const done = await event("turn_ended", it => it.cwd === cwd && it.script !== script)
return (await ask({agent: "codex", prompt: `Review the uncommitted changes. They were made for: ${done.text}`})).text

A script belongs to the server: with `agentpool-mcp serve` it goes on when its client is gone, without it it ends with the client. Cancelling the task ends it, and so does `cancel_prompt`. `running_prompts` lists the scripts, also those that have ended in the last day; `id` gets the result of one. If an agent asks something and no client is there, the question waits until one calls this with the `id`.
