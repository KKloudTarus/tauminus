| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Pi 1.11.0, Node 24.21, Windows 11 (measured) | Yes | Yes (documented) | Yes | Use `sendMessage` when idle and the final hook when busy. |

## TUI launch

Run `pi -e <dir>/tauminus-pi.ts --append-system-prompt <dir>/tauminus-intro.md`. The file `tauminus-intro.md` contains the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) unchanged. Set `PI_PROGRAM_STATUS=1`. Write the extension below to `tauminus-pi.ts` in the launch directory. The app sets `TAUMINUS_INBOX` to the path of the session's private socket or pipe as described in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md). Each connection takes one UTF-8 JSON string ending in LF. The plugin replies with LF when the API accepts the command, or with an error message, then closes the connection. A missing reply is an error. The following code still needs testing in the real CLI.

```ts
import { createServer } from "node:net"
import { execFileSync } from "node:child_process"

const env = process.env
const path = env.TAUMINUS_INBOX
function hook(event, payload = {}) {
  return execFileSync(env.TAUMINUS_HELPER, ["hook", "pi", event], {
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

export default function (pi) {
  if (!env.TAUMINUS_ENDPOINT || !env.TAUMINUS_HELPER || !path) return
  let server, ctx, last
  const entry = content => ({ customType: "tauminus", content, display: true })
  function send(text) {
    if (!ctx.isIdle()) throw Error("Agent busy")
    pi.sendMessage(entry(text), { triggerTurn: true })
  }
  function open(e, c) {
    ctx = c
    const ready = () => hook("session_start", { id: c.sessionManager.getSessionId(), path })
    if (server) ready()
    else server = listen(send, ready)
  }
  pi.on("session_start", open)
  pi.on("session_shutdown", () => { server?.close(); server = ctx = undefined })
  pi.on("agent_start", () => { last = undefined; if (ctx) hook("agent_start") })
  pi.on("message_end", ({ message }) => {
    if (message.role === "assistant") last = message
  })
  function result() {
    const answer = last?.content.filter(b => b.type === "text").map(b => b.text).join("")
    return { answer, stopReason: last?.stopReason, error: last?.errorMessage }
  }
  pi.on("context", ({ messages }) => {
    const m = messages.at(-1)
    if (ctx && m?.customType === "tauminus") hook("context", { content: m.content })
  })
  pi.on("ui_prompt_start", e => { hook("ui_prompt_start", { kind: e.kind }) })
  pi.on("ui_prompt_end", () => { hook("ui_prompt_end") })
  pi.on("agent_before_settle", e => {
    if (e.outcome !== "completed") return
    const text = hook("agent_before_settle", result())
    if (text) return { entries: [...e.entries, { type: "custom_message", ...entry(text) }], continue: true }
  })
  pi.on("agent_settled", e => { hook("agent_settled", { ...result(), aborted: e.aborted }) })
}
```

## Headless launch

`pi --help` gives `pi -p --session-id <uuid> "<task>"` (measured). Use a fresh lowercase UUID. Follow up with `pi -p --session <uuid> "<text>"`. Keep `--append-system-prompt <dir>/tauminus-intro.md` and read the final answer from stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| `session_start` takes the id from `sessionManager.getSessionId()` | `Started(id)`. |
| `agent_start` | `Working`. Check the test message through `context.messages`. |
| `ui_prompt_start.kind` and `ui_prompt_end` | `Asking` followed by `Working`. |
| `agent_before_settle` when there are messages and `outcome: "completed"`, otherwise `agent_settled` | `Stopped(Finished, answer)`. Join the `content` items of type `text` from the assistant's last `message_end.message`. |
| `agent_settled.aborted` or `stopReason: "error"` | `Stopped(Esc, None)` or `Stopped(Error(errorMessage), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

The session start context returned an id (measured). A sample value is `00000000-0000-4000-8000-000000000005`.

## Message delivery

Call `pi.sendMessage(entry(text), {triggerTurn:true})` when idle. While busy or asking for input, `deliver` returns `Hold`. On success the final hook returns all messages on stdout joined with LF, keeping each marker. `agent_before_settle` adds one `custom_message` and continues.

## Behaviour

Folder trust can delay `session_start`. Pi may still compact after `agent_end`.

## Tests and open questions

The API preserves the draft (measured). Check that Pi reports only one stop when it continues. Send two messages over real IPC with a draft present, then try a headless resume.
