| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Cline 3.0.77, core 0.2.3, Windows 11, mock model (measured) | Yes | Yes (not checked) | Yes | The first task goes through an argument, then `queue_message`. |

## TUI launch

Run `cline -i "<task>"` directly. Reopen with `cline -i --id <sessionId>`. Set `TAUMINUS_INTRO` to the intro in [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md). Install `<CLINE_DIR>/plugins/tauminus.js` once. `CLINE_DIR` defaults to `~/.cline`. The app sets `TAUMINUS_INBOX` to the path of the session's private socket or pipe as described in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md). Each connection takes one UTF-8 JSON string ending in LF. The plugin replies with LF when the API accepts the command, or with an error message, then closes the connection. A missing reply is an error. The following code still needs testing in the real CLI.

```js
import { createServer } from "node:net"
import { execFileSync } from "node:child_process"

const env = process.env
const path = env.TAUMINUS_INBOX
function hook(event, payload = {}) {
  return execFileSync(env.TAUMINUS_HELPER, ["hook", "cline", event], {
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

let main, server, ctx
export default {
  name: "tauminus",
  manifest: { capabilities: ["hooks", "rules"] },
  setup(api, c) {
    if (!env.TAUMINUS_ENDPOINT || !env.TAUMINUS_HELPER || !path) return
    api.registerRule({ id: "tauminus", content: env.TAUMINUS_INTRO })
    if (!c.session?.sessionId) return
    if (ctx && ctx.session.sessionId !== c.session.sessionId) { server?.close(); server = undefined }
    ctx = c
    c.onDispose?.(() => {
      if (ctx === c) { server?.close(); server = ctx = main = undefined }
    })
  },
  hooks: {
    beforeRun({ snapshot: s }) {
      if (!ctx || s.parentAgentId) return
      main = s.agentId
      const user = s.messages.filter(m => m.role === "user").at(-1)
      const report = () => hook("beforeRun", { user: user?.content })
      if (server) { report(); return }
      server = listen(prompt => ctx.emitEvent("queue_message", { prompt }), () => {
        hook("setup", { id: ctx.session.sessionId, path })
        report()
      })
    },
    afterRun({ result: r }) {
      if (main && r.agentId === main)
        hook("afterRun", { runId: r.runId, status: r.status, outputText: r.outputText, error: r.error?.message })
    }
  }
}
```

## Headless launch

`cline --help` gives `cline --json "<task>"` followed by `cline --json --id <sessionId> "<text>"` (measured). Get the id and `afterRun.result.outputText` from the plugin if available. If the hook is missing, read the final assistant answer from JSON on stdout. A follow-up returns an error if the id is missing.

## Events

| CLI event and field | App event |
| --- | --- |
| `setup` with `ctx.session.sessionId` at the first `beforeRun` | `Started(sessionId)`. |
| The main agent's `beforeRun.snapshot.messages` | `Working`. |
| The plugin has no approval hook yet. | No `Asking` event yet. |
| `afterRun.result.status` is `completed` | `Stopped(Finished, outputText)`. |
| `aborted` or an error status | `Stopped(Esc, None)` or `Stopped(Error(error), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This message comes from the snapshot (measured).

```json
{"id":"00000000-0000-4000-8000-000000000015","role":"user",
 "content":[{"type":"text","text":"<user_input mode=\"act\">hello first</user_input>"}],"createdAt":1798186342827}
```

## Message delivery

Call `ctx.emitEvent("queue_message", {prompt:text})`. Cline queues messages itself when busy.

## Behaviour

If the plugin delivers the task before the first prompt, the TUI does not show it (measured). Esc during a turn started from the queue may clear the entire queue. `setup` may run several times.

## Tests and open questions

Leave a draft in place, send two messages while waiting for approval and press Esc. Check IPC and the queue. Run `--json` to see whether the plugin returns the id and `outputText`.
