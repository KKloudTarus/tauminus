| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Amp 0.0.1798171249-g3ab116, Windows 11, help and plugin documentation only (measured) | Yes (not checked) | Yes (documented) | Yes | `appendUserMessage` (documented). |

## TUI launch

Run `amp threads new` in the worker's working directory. Take `T-…` from the end of the URL and open `amp threads continue <T-id>`. Report an error if the id is missing. Keep the user's argv at the end of both commands because Amp chooses the model when it creates the thread. Set `TAUMINUS_INTRO` as described in [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md). Install `$XDG_CONFIG_HOME/amp/plugins/tauminus.ts` or `~/.config/amp/plugins/tauminus.ts` if the variable is unset. The API follows `amp plugins show-docs` (documented). The app sets `TAUMINUS_INBOX` to the path of the session's private socket or pipe as described in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md). Each connection takes one UTF-8 JSON string ending in LF. The plugin replies with LF when the API accepts the command, or with an error message, then closes the connection. A missing reply is an error. The following code still needs testing in the real CLI.

```ts
import { createServer } from "node:net"
import { execFileSync } from "node:child_process"

const env = process.env
const path = env.TAUMINUS_INBOX
function hook(event, payload = {}) {
  return execFileSync(env.TAUMINUS_HELPER, ["hook", "amp", event], {
    input: JSON.stringify(payload), encoding: "utf8", maxBuffer: 1048576
  })
}
function listen(send, ready) {
  const server = createServer(s => {
    let data = ""
    s.setEncoding("utf8")
    s.on("error", e => console.error(e.message))
    s.on("data", async chunk => {
      data += chunk
      if (!data.endsWith("\n")) return
      s.pause()
      try {
        const text = JSON.parse(data)
        if (typeof text !== "string") throw Error("Expected text")
        await send(text)
        s.end("\n")
      } catch (e) { s.end(String(e)) }
    })
  })
  server.on("error", e => console.error(e.message))
  server.listen(path, () => {
    try { ready() } catch (e) { server.close(); console.error(String(e)) }
  }).unref()
  return server
}

export default function (amp) {
  if (!env.TAUMINUS_ENDPOINT || !env.TAUMINUS_HELPER || !path) return
  let current, server
  const told = new Set()
  amp.on("session.start", async (_, { thread }) => {
    if (await thread.parentThreadID() || current === thread) return
    current = thread
    const ready = () => {
      hook("session.start", { thread: thread.id, path })
      thread.state.subscribe(state => {
        if (current === thread) hook("state", { state })
      })
    }
    if (server) ready()
    else server = listen(content => current.appendUserMessage(
      { type: "user-message", content }, { steer: false }), ready)
  })
  amp.on("agent.start", async e => {
    if (e.thread.id !== current?.id) return {}
    hook("agent.start", { message: e.message })
    if (told.has(current.id)) return {}
    told.add(current.id)
    return { message: { content: env.TAUMINUS_INTRO, display: false } }
  })
  amp.on("agent.end", async e => {
    if (e.thread.id !== current?.id) return
    const m = e.messages.filter(m => m.role === "assistant").at(-1)
    const answer = m?.content.filter(b => b.type === "text").map(b => b.text).join("")
    hook("agent.end", { status: e.status, stopReason: m?.stopReason, answer })
  })
}
```

## Headless launch

`amp --help` and `amp threads continue --help` describe `amp -x "<task>"` and `amp threads continue <T-id> -x "<text>"` (measured). To get the id immediately, create the thread as in the TUI and use the second command for both turns. Read the last message on stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| `session.start` takes the id from `ctx.thread.id` | `Started(id)`. |
| `agent.start.message` or `thread.state` changes to `running` | `Working`. |
| `thread.state` is `awaiting-approval` | `Asking`. |
| `agent.end.status` is `done` | `Stopped(Finished, answer)`. Join the final assistant text only when `stopReason` is `end_turn`. |
| `cancelled` or `error` | `Stopped(Esc, None)` or `Stopped(Error(status), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

`agent.start` must return an object even when it adds no intro (documented).

## Message delivery

Call `thread.appendUserMessage({type:"user-message", content:text}, {steer:false})` on the open thread, including for the first task.

## Behaviour

A new thread in the TUI emits `session.start` only when it gets a prompt. Opening an existing thread produces the event immediately (documented).

## Tests and open questions

Sign in, open an empty thread by id and send over IPC with a draft present and while waiting for approval. Check `agent.start` and the final text. Try two `-x` turns with the same id.
