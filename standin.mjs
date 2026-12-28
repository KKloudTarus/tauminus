// A stand-in model for claude, codex and opencode on 127.0.0.1:8089 (STANDIN_PORT sets another). It answers by keyword of the last user text.
import http from "node:http";
import { appendFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const flat = (c) => typeof c === "string" ? c : Array.isArray(c) ? c.map((p) => p.text ?? p.content ?? "").map(flat).join(" ") : "";
// what to do: {say:[pieces], every:ms} or {run:"command"} or {file:true}
function plan(text, afterTool, refused) {
  if (afterTool) return { say: [refused ? "Understood, I leave it." : "All done."], every: 0 };
  if (/count from 1 to 60/i.test(text)) return { say: Array.from({ length: 60 }, (_, i) => `${i + 1}\n`), every: 100 };
  if (/sleep 13|ping/i.test(text)) return { run: process.platform === "win32" ? "ping -n 13 127.0.0.1" : `python3 -c "import time; time.sleep(13); print('slept')"` };
  if (/hello\.txt/i.test(text)) return { file: true };
  if (/long story/i.test(text)) return { say: Array.from({ length: 300 }, (_, i) => `Line ${i + 1} of a long story.\n`), every: 200 };
  return { say: ["Hello from the stand-in."], every: 0 };
}
http.createServer(async (req, res) => {
  let raw = ""; for await (const c of req) raw += c;
  let b = {}; try { b = JSON.parse(raw); } catch {}
  const path = req.url.split("?")[0]; let gone = false; res.on("close", () => { gone = true; });
  const names = (b.tools ?? []).map((t) => t.name ?? t.function?.name ?? t.type);
  appendFileSync(process.env.STANDIN_LOG ?? join(tmpdir(), "standin.log"), `${new Date().toISOString()} ${req.method} ${path} stream=${b.stream} tools=${names.slice(0, 30)}\n`);
  const json = (o, code = 200) => { res.writeHead(code, { "content-type": "application/json" }); res.end(JSON.stringify(o)); };
  const sse = () => res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  const ev = (o) => { if (!gone) res.write(`event: ${o.type}\ndata: ${JSON.stringify(o)}\n\n`); };
  const id = Math.random().toString(16).slice(2, 12);
  if (path.endsWith("/count_tokens")) return json({ input_tokens: 100 });
  if (path.endsWith("/messages")) {
    // only what the user typed: Claude Code 2.1 also sends reminders and a "system" message in the turn
    const turn = b.messages.slice(b.messages.findLastIndex((m) => m.role === "assistant") + 1).filter((m) => m.role === "user");
    const said = turn.map((m) => flat(m.content)).join(" ").replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, "");
    const last = turn.at(-1) ?? {}, parts = Array.isArray(last.content) ? last.content : [];
    const result = parts.find((p) => p.type === "tool_result");
    const p = names.length ? plan(said, !!result && !/count from 1 to 60/i.test(said), result?.is_error) : { say: ["Test"], every: 0 };
    const usage = { input_tokens: 10, output_tokens: 5, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
    const tool = p.run ? ["Bash", { command: p.run, description: "Wait" }] : p.file ? ["Write", { file_path: "hello.txt", content: "hello\n" }] : null;
    // read the folder from the decoded text: in the raw JSON a Windows path is full of "\\n"-like escapes
    if (tool?.[0] === "Write") tool[1].file_path = `${/working directory: (.+)/i.exec([b.system, ...b.messages.map((m) => m.content)].map(flat).join("\n"))?.[1].trim() ?? "/tmp"}/hello.txt`;
    if (!b.stream) return json({ id: "msg_" + id, type: "message", role: "assistant", model: b.model, content: [{ type: "text", text: p.say?.join("") ?? "ok" }], stop_reason: "end_turn", stop_sequence: null, usage });
    sse(); ev({ type: "message_start", message: { id: "msg_" + id, type: "message", role: "assistant", model: b.model, content: [], stop_reason: null, stop_sequence: null, usage } });
    if (tool) {
      ev({ type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "toolu_" + id, name: tool[0], input: {} } });
      ev({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: JSON.stringify(tool[1]) } });
    } else {
      ev({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
      for (const t of p.say) { if (gone) return; ev({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: t } }); if (p.every) await wait(p.every); }
    }
    ev({ type: "content_block_stop", index: 0 });
    ev({ type: "message_delta", delta: { stop_reason: tool ? "tool_use" : "end_turn", stop_sequence: null }, usage: { output_tokens: 5 } });
    ev({ type: "message_stop" }); return res.end();
  }
  if (path.endsWith("/responses")) {
    const input = b.input ?? [], last = input.at(-1) ?? {};
    const user = [...input].reverse().find((i) => i.role === "user"), out = /_output$/.test(last.type ?? "");
    const p = plan(flat(user?.content), out, /reject|denied|abort/i.test(JSON.stringify(last.output ?? "")));
    const cmd = p.run ?? (p.file ? "echo hello > hello.txt" : null);
    sse(); ev({ type: "response.created", response: { id: "resp_" + id } });
    let item;
    if (cmd) {
      const n = ["exec_command", "shell_command", "shell"].find((x) => names.includes(x)) ?? "shell";
      const args = n === "exec_command" ? { cmd, yield_time_ms: 20000, sandbox_permissions: "require_escalated", justification: "Run it?" } : n === "shell_command" ? { command: cmd, sandbox_permissions: "require_escalated", justification: "Run it?" } : { command: ["bash", "-lc", cmd], sandbox_permissions: "require_escalated", justification: "Run it?" };
      item = { type: "function_call", id: "fc_" + id, call_id: "call_" + id, name: n, arguments: JSON.stringify(args) };
    } else {
      item = { type: "message", id: "msg_" + id, role: "assistant", content: [{ type: "output_text", text: p.say.join("") }] };
      ev({ type: "response.output_item.added", output_index: 0, item: { ...item, content: [] } });
      for (const t of p.say) { if (gone) return; ev({ type: "response.output_text.delta", output_index: 0, item_id: item.id, content_index: 0, delta: t }); if (p.every) await wait(p.every); }
    }
    ev({ type: "response.output_item.done", output_index: 0, item });
    ev({ type: "response.completed", response: { id: "resp_" + id, usage: { input_tokens: 10, output_tokens: 5, total_tokens: 15 } } }); return res.end();
  }
  if (path.endsWith("/chat/completions")) {
    const last = b.messages.at(-1), user = [...b.messages].reverse().find((m) => m.role === "user");
    const p = names.length ? plan(flat(user?.content), last.role === "tool", false) : { say: ["Test"], every: 0 };
    const chunk = (delta, finish = null) => { if (!gone) res.write(`data: ${JSON.stringify({ id: "c" + id, object: "chat.completion.chunk", created: 1, model: b.model, choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`); };
    const tool = p.run ? ["bash", { command: p.run, description: "Wait", timeout: 60000 }] : p.file ? ["bash", { command: "echo hello > hello.txt", description: "Write the file" }] : null;
    if (!b.stream) return json({ id: "c" + id, object: "chat.completion", created: 1, model: b.model, choices: [{ index: 0, message: { role: "assistant", content: p.say?.join("") ?? "ok" }, finish_reason: "stop" }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } });
    sse(); chunk({ role: "assistant", content: "" });
    if (tool) chunk({ tool_calls: [{ index: 0, id: "call_" + id, type: "function", function: { name: tool[0], arguments: JSON.stringify(tool[1]) } }] });
    else for (const t of p.say) { if (gone) return; chunk({ content: t }); if (p.every) await wait(p.every); }
    chunk({}, tool ? "tool_calls" : "stop"); res.write("data: [DONE]\n\n"); return res.end();
  }
  if (path.endsWith("/models")) return json({ object: "list", data: [{ id: "standin", object: "model" }], models: [] });
  json({});
}).listen(Number(process.env.STANDIN_PORT ?? 8089), "127.0.0.1");
