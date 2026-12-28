# Stand-in model for the agent rows of PR #1206

`standin.mjs` is a fake model server for Claude Code, Codex and OpenCode. It runs on your PC, costs nothing and answers by keyword, so each CLI shows the same prompts and pauses every time. Each CLI below gets its own new, empty config folder through environment variables set in one PowerShell window only. Your own sign-in and settings are not used and not changed.

Versions we used on Windows 11: Node 24.17.0, Claude Code 2.1.358, Codex CLI 0.180.0, OpenCode 1.19.6. Claude Code on Windows also needs Git for Windows (its shell tool runs in Git Bash).

## 1. Start and stop the stand-in

Node 18 or newer. In a PowerShell window, in the folder that holds `standin.mjs`:

```powershell
node standin.mjs
```

It listens on `127.0.0.1:8089` and prints nothing. If 8089 is taken, choose another port before you start it, and use the same number as `$P` below:

```powershell
$env:STANDIN_PORT = 8090; node standin.mjs
```

Each request adds one line to `standin.log` in your temp folder (`STANDIN_LOG` sets another file). Watch it from a second window:

```powershell
Get-Content "$env:TEMP\standin.log" -Tail 5 -Wait
```

Stop the stand-in with Ctrl+C in its window.

What it answers, by the words in your last message (the first match wins):

| Your message contains | The CLI does |
|---|---|
| `count from 1 to 60` | Writes 1 to 60, one line every 0.1 s (6 s). No tool. |
| `sleep 13` or `ping` | Asks to run `ping -n 13 127.0.0.1` (about 12 s, quiet between lines). After it ran: "All done." |
| `hello.txt` | Asks to create `hello.txt` (Claude: file write; Codex and OpenCode: `echo hello > hello.txt`). After it ran: "All done." |
| `long story` | Writes 300 lines, one every 0.2 s (60 s). |
| anything else | "Hello from the stand-in." Claude Code says "Understood, I leave it." to the first message after a refused tool. |

Words like "skipping" contain `ping`, so keep other messages plain, for example "Just say hello".

## 2. Point each CLI at the stand-in

Open a new PowerShell window and paste the first block, then the block of each CLI you need. The variables live only in this window and in what you start from it. `$K` must be a folder you do not use for anything else; everything the CLIs write goes into it.

```powershell
$K = "$env:USERPROFILE\standin-kit"
$P = 8089
Remove-Item Env:ANTHROPIC_API_KEY -ErrorAction SilentlyContinue
```

### Claude Code

```powershell
$env:CLAUDE_CONFIG_DIR = "$K\claude"
$env:ANTHROPIC_BASE_URL = "http://127.0.0.1:$P"
$env:ANTHROPIC_AUTH_TOKEN = "standin"
$env:DISABLE_AUTOUPDATER = "1"
$env:CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = "1"
mkdir "$K\claude" -Force | Out-Null
Set-Content "$K\claude\settings.json" -Encoding ascii -Value '{"permissions":{"defaultMode":"default"}}'
```

The token is a dummy. `settings.json` turns off auto mode, the default of Claude Code 2.1: with a stand-in, auto mode shows an extra "Auto mode can't check actions" screen at every command.

Start it in a new folder:

```powershell
mkdir "$K\work\claude1" -Force | Out-Null; cd "$K\work\claude1"; claude
```

First start with a new config folder:
1. "Choose the text style": Enter.
2. "Security notes": Enter.
3. "Trust this folder?" in every new folder. The marked answer is "No, exit": press Down, then Enter for "Yes, I trust this folder". Esc or Enter on "No, exit" ends Claude Code.

No sign-in screen comes, because of `ANTHROPIC_AUTH_TOKEN`.

### Codex

```powershell
$env:CODEX_HOME = "$K\codex"
mkdir "$K\codex" -Force | Out-Null
@"
model = "standin"
model_provider = "standin"
check_for_update_on_startup = false
[model_providers.standin]
name = "standin"
base_url = "http://127.0.0.1:$P/v1"
wire_api = "responses"
[windows]
sandbox = "unelevated"
"@ | Set-Content "$K\codex\config.toml" -Encoding ascii
```

No key is needed. `sandbox = "unelevated"` skips the question "Set up the Codex agent sandbox". If that question comes anyway, never choose 1 (it asks for administrator rights); choose 2.

Codex asks "Trust this folder?" only in a git folder, so start it in one:

```powershell
mkdir "$K\work\codex1" -Force | Out-Null; cd "$K\work\codex1"; git init -q; codex
```

First start: wait for the trust question (3 s here). "Trust this folder?": Enter ("1. Trust and continue"). A "1 warning" line may show under the input box; it did not change any row here.

### OpenCode

```powershell
$env:XDG_CONFIG_HOME = "$K\oc-config"
$env:XDG_DATA_HOME = "$K\oc-data"
$env:XDG_STATE_HOME = "$K\oc-state"
$env:XDG_CACHE_HOME = "$K\oc-cache"
mkdir "$K\oc-config\opencode" -Force | Out-Null
@"
{
  "autoupdate": false,
  "model": "standin/standin",
  "small_model": "standin/standin",
  "permission": { "bash": "ask", "edit": "ask" },
  "provider": { "standin": {
    "npm": "@ai-sdk/openai-compatible",
    "options": { "baseURL": "http://127.0.0.1:$P/v1", "apiKey": "standin" },
    "models": { "standin": { "name": "standin", "tool_call": true } }
  } }
}
"@ | Set-Content "$K\oc-config\opencode\opencode.json" -Encoding ascii
```

The key is a dummy. The first start downloads the model list and `rg.exe` into `$K\oc-cache`.

```powershell
mkdir "$K\work\oc1" -Force | Out-Null; cd "$K\work\oc1"; opencode
```

OpenCode asks no first questions; it opens at its input box.

### In Tauminus

Tauminus panes and the agents it starts inherit the variables of the process that started Tauminus. Quit Tauminus completely, paste the blocks above into a PowerShell window, then start Tauminus from that window. The line below uses the default per-user install path; change it if yours differs:

```powershell
Start-Process "$env:LOCALAPPDATA\Tauminus\tauminus.exe"
```

Row 8 needs this way, because there Tauminus starts Claude Code itself. For the other rows you may instead paste the blocks into each Tauminus PowerShell pane before you type the CLI.

## 3. The behaviours

Send these as messages in the CLI.

| You want | Do |
|---|---|
| Permission question | Start `claude --permission-mode default`, `codex -a on-request -s read-only` or `opencode`, and send `Run ping -n 13 127.0.0.1 please`. Approve with Enter (Claude "1. Yes", Codex "1. Yes, proceed", OpenCode "Allow once"). |
| Tool run of about 13 s | The same, approved. `ping` prints a line each second, then the CLI says "All done." |
| Long answer | `Tell a long story` (60 s). |
| Interrupted turn | `Tell a long story`, then Esc after a few lines. OpenCode needs Esc twice. |
| Refused tool | `Make a file hello.txt`, then Esc at the question. No file is made. |
| Error | Stop the stand-in (Ctrl+C), then send `Just say hello`. See below for what each CLI shows. |

When the stand-in is stopped, no CLI gives up within 3 minutes (we did not wait longer); each keeps retrying and shows:
- Claude Code: "Connection refused ... (ECONNREFUSED) · retrying in 1s · attempt 1/10", with longer waits between attempts (36 s by attempt 7).
- Codex: "Reconnecting... waiting for network" and "Connection failed: error sending request".
- OpenCode: "Cannot connect to API: ECONNREFUSED: Unable to connect. Is the computer able to access the url?" and "[retrying attempt #2]", counting up.

Start the stand-in again, and the next message is answered.

## 4. Rows of PR #1206

| Row | CLI | What to type or send |
|---|---|---|
| 1 | Claude Code | Start Claude Code once first and answer the two first-start screens (section 2), so later starts show only the trust question. Then ten times: `mkdir "$K\work\r1-1" -Force \| Out-Null; cd "$K\work\r1-1"; claude`, with `r1-2`, `r1-3` ... for the next ones. Esc at the trust question. The model is not needed. |
| 2 | Codex, OpenCode | Codex in a new git folder (the start line of section 2), so its trust question comes. Then `opencode` in a new folder. The model is not needed. |
| 3 | Claude Code, Codex | At the trust question: Claude Down, Enter; Codex Enter. Wait 10 s. |
| 4 | all three | `Without tools, count from 1 to 60, one number per line` |
| 5 | all three | Start as in the row (`claude --permission-mode default`, `codex -a on-request -s read-only`, `opencode`; the OpenCode config above already has `"bash": "ask"`). Send `Run ping -n 13 127.0.0.1 please`, wait 4 s, Enter. |
| 6 | all three | `Make a file hello.txt`, Esc at the question, then `Just say hello`. |
| 7 | all three | `Tell a long story`, Esc after a few lines (OpenCode: Esc twice). |
| 8 | Claude Code from Tauminus "New agent" | Tauminus must be started from the prepared window (section 2, "In Tauminus"). Then as row 5. |
| 9 | any of the three | As row 5; at the open question use Tauminus "Send text". The stand-in only keeps the question open; the rest is Tauminus. |
| 11 | none | In a plain PowerShell pane: `$e = [char]27; "$e]7501;state=blocked:permission;app=claude-code;id=x$e\" \| Set-Content "$K\forged.txt"; Get-Content "$K\forged.txt"` |
| 13 | all three | Claude Code `/exit`, Codex `/quit`, OpenCode `/exit`. The model is not needed. |

What the stand-in cannot give:
- It answers at once. A real model's slow first answer, thinking time, rate limits and server errors do not happen; only "server gone" (stop it).
- It knows only the sentences above. Any other request gets "Hello from the stand-in."
- Codex shows a trust question only in a git folder; in a plain folder it starts straight at the input box.
- Rows 1, 2, 3, 11 and 13 do not need the model at all; the stand-in only has to run so that nothing waits on the network.

## 5. Known traps

- Self-updates. Claude Code: `DISABLE_AUTOUPDATER=1` (in the block). Codex: `check_for_update_on_startup = false`. OpenCode: `"autoupdate": false`. If an update offer shows anyway, choose skip or press Esc; do not accept it, it changes the CLI for your whole user.
- Codex can take a few seconds before its first screen (3 s here with a new config folder). Wait for the trust question or the input box before you press keys. It also starts background `codex.exe app-server` processes from `$K\codex` that stay after you quit. End only those when you are done:

  ```powershell
  Get-CimInstance Win32_Process -Filter "Name='codex.exe'" | Where-Object CommandLine -like "*$K*" | ForEach-Object { Stop-Process -Id $_.ProcessId }
  ```

- Codex sandbox question: see section 2; never choose the administrator option.
- Claude Code ends at once if you press Enter or Esc at "Trust this folder?" without pressing Down first.
- The variables stay in the PowerShell window. A window opened later, or Tauminus started from the Start menu, uses your own accounts again.
- When you are done, close the window and delete `$K`.
