# Row 14 of #1181 by hand: the `.msi` update with terminals open

This is for one person on a Windows 10 or 11 x64 PC with an administrator prompt. You build two versions of Tauminus under a test name, with your own test update key. Then you update the old one to the new one twice: once with **Later** and once with **Restart now**, each time with terminals open. At the end you check that quitting leaves no `OpenConsole.exe` behind.

- **Old version:** `main` before PR #1206, commit `ab1b043d`. It has no shipped console host.
- **New version:** the PR's head, commit `d2608d7b`. It ships `console-host\<version>\OpenConsole.exe` and `conpty.dll` in the install folder.

> **Known issue while testing.** Every Tauminus build on one Windows account shares its kept terminals (`%USERPROFILE%\.tauminus\hold` and one key in Credential Manager), even builds with different names. Two of them running at once take each other's terminals, and typing in the first one is then lost without a word. During this test, run no other Tauminus that keeps terminals, or quit it first with **Quit and end terminals**.

## 0. What you need

- The repository's build requirements from `CONTRIBUTING.md`: Rust with the MSVC toolchain, Node, pnpm and the WebView2 runtime. The Tauri CLI downloads WiX for the `.msi` itself.
- Python 3, for a local update server.
- A folder outside the repository for the test, below called `T` (for example `C:\upd-test`), with `T\1.0.0` and `T\1.0.1` in it. In every command below, write the full path of that folder where it says `T`.

## 1. A test update key

Save this script as `T\sign.mjs`. It makes a key and signs the bundles the way the app requires, with a signature whose trusted comment names the version.

```js
// sign.mjs key | sign <dir> <version>: a test update key, and latest.json for a bundle in <dir>
import c from "node:crypto"; import fs from "node:fs"; import path from "node:path"; import { fileURLToPath } from "node:url";
const here = path.dirname(fileURLToPath(import.meta.url)), K = path.join(here, "key.json"), b64 = (b) => Buffer.from(b).toString("base64");
if (process.argv[2] === "key") {
  if (!fs.existsSync(K)) { const { privateKey, publicKey } = c.generateKeyPairSync("ed25519"); fs.writeFileSync(K, JSON.stringify({ id: c.randomBytes(8).toString("hex"), pem: privateKey.export({ type: "pkcs8", format: "pem" }), pub: publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("hex") })); }
  const k = JSON.parse(fs.readFileSync(K)); console.log(b64(`untrusted comment: minisign public key: test\n${b64(Buffer.concat([Buffer.from("Ed"), Buffer.from(k.id, "hex"), Buffer.from(k.pub, "hex")]))}\n`));
} else {
  const [, , , dir, version] = process.argv, k = JSON.parse(fs.readFileSync(K)), platforms = {};
  for (const [end, targets] of [["-setup.exe", ["windows-x86_64", "windows-x86_64-nsis"]], [".msi", ["windows-x86_64-msi"]]]) {
    const name = fs.readdirSync(dir).find((n) => n.endsWith(end)); if (!name) continue;
    const sig = c.sign(null, c.createHash("blake2b512").update(fs.readFileSync(path.join(dir, name))).digest(), k.pem), note = `timestamp:${Math.floor(Date.now() / 1000)}\tfile:${name}\tversion:${version}`;
    const all = c.sign(null, Buffer.concat([sig, Buffer.from(note)]), k.pem);
    const text = `untrusted comment: signature from tauri secret key\n${b64(Buffer.concat([Buffer.from("ED"), Buffer.from(k.id, "hex"), sig]))}\ntrusted comment: ${note}\n${b64(all)}\n`;
    for (const t of targets) platforms[t] = { signature: b64(text), url: `http://127.0.0.1:8099/${encodeURIComponent(name)}` };
  }
  fs.writeFileSync(path.join(dir, "latest.json"), JSON.stringify({ version, notes: "Test update", platforms }, null, 1)); console.log(Object.keys(platforms).join());
}
```

Then run:

```powershell
cd T
node sign.mjs key      # makes T\key.json and prints the public key, one line
```

`key.json` is your private test key. Do not share it, and do not commit it. Delete it when you are done.

## 2. A test configuration

Save this as `T\conf.json`. Put the printed public key in `pubkey`. The name and id keep the test build apart from a real Tauminus on the same PC.

```json
{
  "productName": "Tauminus Update Test",
  "identifier": "io.example.tauminus.updatetest",
  "mainBinaryName": "tauminus-update-test",
  "version": "1.0.0",
  "bundle": { "targets": ["msi"] },
  "plugins": {
    "updater": {
      "pubkey": "PASTE THE PRINTED KEY HERE",
      "endpoints": ["http://127.0.0.1:8099/latest.json"],
      "dangerousInsecureTransportProtocol": true
    }
  }
}
```

## 3. Build both versions

Build them in this order in one clone of the repository, from a normal PowerShell at the repository root. The `version` in `T\conf.json` must match each build.

```powershell
function Build-Test($commit, $version) {
  git checkout --detach $commit
  (Get-Content T\conf.json -Raw) -replace '"version": "[^"]*"', "`"version`": `"$version`"" | Set-Content T\conf.json
  pnpm install --frozen-lockfile
  # The Windows terminal helper, built as the release does.
  $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-Ctarget-feature=+crt-static'
  cargo build --locked --profile guard-helper --target x86_64-pc-windows-msvc --package tauminus-guard
  Remove-Item Env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS
  Copy-Item target\x86_64-pc-windows-msvc\guard-helper\tauminus-guard.exe apps\desktop\src-tauri\guard-helper\tauminus-guard-x86_64-pc-windows.exe
  pnpm --filter @tauminus/desktop tauri build --bundles msi --config (Resolve-Path T\conf.json)
  Copy-Item (Get-ChildItem target\release\bundle\msi\*_${version}_*.msi).FullName T\$version\
  git restore apps\desktop\src-tauri\guard-helper\tauminus-guard-x86_64-pc-windows.exe
}
Build-Test d2608d7b 1.0.1
Build-Test ab1b043d 1.0.0
node T\sign.mjs sign T\1.0.1 1.0.1   # writes T\1.0.1\latest.json, prints windows-x86_64-msi
```

Check before you install:
- `T\1.0.0` and `T\1.0.1` each hold one `Tauminus Update Test_<version>_x64_en-US.msi`.
- Only the new one has the console host. In a scratch folder, run `msiexec /a "T\1.0.1\<file>.msi" /qn TARGETDIR=C:\upd-scratch` and find `console-host\<version>\OpenConsole.exe` in it. Delete the scratch folder afterwards.

## 4. Helpers for the checks

Run these in a separate PowerShell, outside the app.

```powershell
$id = 'io.example.tauminus.updatetest'
# Every process of the test app, with parent and path.
function Show-Test {
  $all = Get-CimInstance Win32_Process
  $mine = $all | Where-Object { $_.ExecutablePath -match [regex]::Escape($id) -or $_.ExecutablePath -match 'Tauminus Update Test' }
  $kids = $all | Where-Object { $mine.ProcessId -contains $_.ParentProcessId }
  @($mine) + @($kids) | Sort-Object ProcessId -Unique | Select-Object ProcessId, ParentProcessId, Name, ExecutablePath | Format-Table -AutoSize
}
# Start the installed app with its log in T\app-<n>.log (the app writes its log to its standard output).
function Start-Test($n) {
  $exe = (Get-ChildItem 'C:\Program Files\Tauminus Update Test\tauminus-update-test.exe').FullName
  Start-Process $exe -RedirectStandardOutput "T\app-$n.log" -RedirectStandardError "T\app-$n.err"
}
```

The `.msi` installs for all users, by default in `C:\Program Files\Tauminus Update Test`. If yours went elsewhere, change the path in `Start-Test`.

## 5. First round: "Later"

1. From the administrator prompt, run `msiexec /i "T\1.0.0\<file>.msi" /passive`. Start the app with `Start-Test 1`. Settings → **Updates & dependencies** must say `Installed Tauminus 1.0.0`.
2. Open two terminals with visible work in them:
   - PowerShell: `$m = "ps-$(Get-Random)"; "mark $m pid $PID"; $i=0; while ($true) { $i++; "count $i"; Start-Sleep 1 }`
   - cmd: `set M=cmd-%RANDOM%`, then `echo mark %M%`, then `for /L %i in (1,1,99999) do @(echo count %i & ping -n 2 127.0.0.1 >nul)`
   Write down both marks, the PowerShell pid and the counts.
3. In another PowerShell, start the update server and leave it running: `python -m http.server 8099 --bind 127.0.0.1 --directory T\1.0.1`.
4. Settings → Updates & dependencies → **Check for updates**. It must offer 1.0.1. Then **Download 1.0.1**, wait for "Ready to restart", and press **Later**.
   - **Now:** a notice says "Tauminus 1.0.1 installs on next restart. Nothing restarts now." The counters go on, and nothing else happens.
5. Quit with the app menu → Quit → **Quit Tauminus Update Test**. That button keeps the terminals.
   - **At quit:** nothing installs. `Show-Test` still shows the two `tauminus-guard.exe`, each with its shell. In the old version their console host is `C:\Windows\System32\conhost.exe`, a child of the guard.
6. Start the app with `Start-Test 2`.
   - **At next start:** the app hands over to the installer and exits. Answer the administrator prompt with Yes. A small progress window installs 1.0.1, then the app starts again by itself.
   - Settings shows `Installed Tauminus 1.0.1`. The log `T\app-2.log` has "launched staged update installer; exiting".
7. Check the terminals. The app the installer started has no log file, so quit it once more with **Quit Tauminus Update Test** and start it with `Start-Test 3`. Then check:
   - **Old terminals:** both tabs are there and still counting, with higher counts than before. Press Ctrl+C in each, then run `"mark $m pid $PID"` (PowerShell) and `echo mark %M%` (cmd). They must print the same marks and the same pid as in step 2.
   - **Old host:** `Show-Test` still lists `conhost.exe` under the two old guards. Old terminals keep the host they started with.
   - **New terminal:** open a new PowerShell tab and type something. `Show-Test` must show `OpenConsole.exe` with the path `C:\Users\<you>\AppData\Local\io.example.tauminus.updatetest\holder\<16 hex>\OpenConsole.exe`. Its parent must be the `tauminus-guard.exe` in the same folder.
   - **Log:** `Select-String T\app-3.log -Pattern 'console host'` finds no line saying "terminals use the console host built into Windows".
8. **Quit and end terminals,** via the app menu → Quit → Quit and end terminals. Then:
   - `Show-Test` prints nothing: no app, no `tauminus-guard.exe`, no `OpenConsole.exe`, no `conhost.exe` of them.
   - Nothing in the install folder is locked. From the administrator prompt, rename each file under `C:\Program Files\Tauminus Update Test` to a new name and back. Every rename must work.

## 6. Second round: "Restart now"

1. Go back to the old version. Run `msiexec /x "T\1.0.1\<file>.msi" /passive`, then `msiexec /i "T\1.0.0\<file>.msi" /passive`, both from the administrator prompt. Start it with `Start-Test 4` and check `Installed Tauminus 1.0.0`.
2. Open the same two terminals as in round 1, step 2, and write down the marks.
3. The update server is still running. Check for updates, download, then **Restart…**. The list must say that "2 terminals go on and come back". Press **Restart now**. Answer the administrator prompt with Yes.
4. The installer runs and the app starts again by itself. Check the same things as in round 1, steps 7 and 8.
5. **Extra case (optional):** leave a full-screen program open in one terminal during the restart, for example `more C:\Windows\System32\drivers\etc\hosts`. After the update it must still show and still take keys.

## 7. A file of the console host missing

1. Quit and end terminals. From the administrator prompt, rename `C:\Program Files\Tauminus Update Test\console-host\<version>\OpenConsole.exe` to `OpenConsole.exe.off`.
2. Start the app with `Start-Test 5` and open a terminal. It must work. `T\app-5.log` must have a WARN line "terminals use the console host built into Windows error=...OpenConsole.exe: not found". `Show-Test` shows `conhost.exe` and no `OpenConsole.exe`.
3. Quit and end terminals, and give the file its name back. Do the same with `conpty.dll`.
4. While the app runs, these two files in the install folder are in use and cannot be renamed. That is expected: the app keeps them open.

## 8. Clean up

- Stop the update server with Ctrl+C.
- Run `msiexec /x "T\1.0.1\<file>.msi" /passive`.
- Delete `%LOCALAPPDATA%\io.example.tauminus.updatetest` and `%APPDATA%\io.example.tauminus.updatetest`.
- Delete the leftover installer copies `%TEMP%\tauminus-update-1.0.1-*.msi` (or `.exe`), if any.
- Delete `T\key.json`.
- Leave the Credential Manager entry `held-sessions.io.github.kkloudtarus.tauminus` alone if you use a real Tauminus: all builds share it today.

## What to report

For each round: the versions before and after, whether the update finished, both marks and counts before and after, the `Show-Test` output after a new terminal and after Quit and end terminals, the rename result, the log line of step 7, and one screenshot per step. Leave out or cover your user name in paths and prompts.
