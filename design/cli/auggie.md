| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Auggie 1.3.1, up to sign-in, Windows 11 (measured) | Yes (not checked) | Yes (documented) | Yes | `sendMessage` with `followUp` (from code). |

## TUI launch

Run `auggie -e <dir>/tauminus-auggie.ts --append-system-prompt "<intro>"`. Set `AUGMENT_DISABLE_AUTO_UPDATE=1`. Pass `<intro>` from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) as one argument. Write the extension below to `tauminus-auggie.ts` in the launch directory. The app sets `TAUMINUS_INBOX` to the path of the session's private socket or pipe as described in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md). Each connection takes one UTF-8 JSON string ending in LF. The plugin replies with LF when the API accepts the command, or with an error message, then closes the connection. A missing reply is an error. The following code still needs testing in the real CLI.

```ts
import { createServer } from "node:net"
import { execFileSync } from "node:child_process"

const env = process.env
const path = env.TAUMINUS_INBOX
function hook(event, payload = {}) {
  return execFileSync(env.TAUMINUS_HELPER, ["hook", "auggie", event], {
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
    pi.sendMessage(entry(text), { triggerTurn: true, deliverAs: "followUp" })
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
  pi.on("message_start", ({ message }) => {
    if (message.customType === "tauminus") hook("message_start", { content: message.content })
  })
  pi.on("agent_end", e => { if (!e.willRetry) hook("agent_end", result()) })
}
```

## Headless launch

`auggie --help` gives `auggie -p "<task>"` followed by `auggie -p --session <file> "<text>"` (measured). A follow-up returns an error if the Auggie file path is missing. Keep `--append-system-prompt "<intro>"` and read the final answer from stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| `session_start` takes the id from `sessionManager.getSessionId()` | `Started(id)`. |
| `agent_start` | `Working`. Check the test message through `message_start.message`. |
| No permission hook was found (from code). | No `Asking` event yet. |
| `agent_end` when `willRetry` is not true | `Stopped(Finished, answer)`. Join the `content` items of type `text` from the assistant's last `message_end.message`. |
| `stopReason: "aborted"` or `stopReason: "error"` | `Stopped(Esc, None)` or `Stopped(Error(errorMessage), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

For a message from the extension, `message_start.message.customType` is `tauminus` (from code).

## Message delivery

Call `pi.sendMessage(entry(text), {triggerTurn:true, deliverAs:"followUp"})` even when busy.

## Behaviour

Sign-in blocks the extension. `agent_end.willRetry` indicates that Auggie is still working (from code).

## Tests and open questions

Sign in and try `auggie session list --json` to check the path. Send two messages over real IPC with a draft present, then try a headless resume.
