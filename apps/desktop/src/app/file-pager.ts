// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Both pagers inspect and display the same stream. Filename bytes are arguments,
// never program text; the fixed programs receive only base64 through the shell.
const POSIX = `import base64, os, re, subprocess, sys
path = os.fsdecode(base64.b64decode(sys.argv[1]))
parts = path.split("/")
if any(p in ("", ".", "..") for p in parts): sys.exit("Invalid project path")
if re.match(r"^(?:id_(?:rsa|dsa|ecdsa(?:_sk)?|ed25519(?:_sk)?)|identity)$|\\.(?:key|ppk|p12|pfx)$", parts[-1], re.I) or re.search(r"\\.(?:key|ppk|p12|pfx)$",parts[-1],re.I): sys.exit("Private key contents are never shown.")
directory = os.open(".", os.O_RDONLY | os.O_DIRECTORY)
for part in parts[:-1]:
    child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
    os.close(directory)
    directory = child
fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
os.close(directory)
import stat
if not stat.S_ISREG(os.fstat(fd).st_mode): sys.exit("Not a regular file")
with os.fdopen(fd,"rb") as source:
    head = source.read(512)
    encoding = "utf-16" if head.startswith((bytes([255,254]),bytes([254,255]))) else "utf-8-sig"
    lines = (line.strip() for line in head.decode(encoding,errors="replace").splitlines())
    first = next((s for s in lines if s and not s.startswith("#")), "")
    if (first.startswith("-----BEGIN ") and "PRIVATE KEY" in first) or first.startswith(("PuTTY-User-Key-File-", "AGE-SECRET-KEY-")): sys.exit("Private key contents are never shown.")
    with subprocess.Popen(["less","--"], stdin=subprocess.PIPE,env={**os.environ,"LESSSECURE":"1","LESSOPEN":"","LESSCLOSE":"","LESS":""}) as pager:
        try:
            pager.stdin.write(head)
            while True:
                block = source.read(65536)
                if not block: break
                pager.stdin.write(block)
            pager.stdin.close()
        except BrokenPipeError: pass`;

const WINDOWS = `$ErrorActionPreference='Stop'
$p=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__FILE_DATA__'))
$parts=$p.Split('/')
if($parts -contains '' -or $parts -contains '.' -or $parts -contains '..' -or $p.Contains(':') -or $p.Contains([char]92)){throw 'Invalid project path'}
if($parts[-1] -match '^(id_(rsa|dsa|ecdsa(_sk)?|ed25519(_sk)?)|identity)$|\\.(key|ppk|p12|pfx)$'){throw 'Private key contents are never shown.'}
$full=(Get-Location).ProviderPath
foreach($part in $parts){$full=[IO.Path]::Combine($full,$part);if(([IO.File]::GetAttributes($full) -band [IO.FileAttributes]::ReparsePoint) -ne 0){throw 'Links cannot be paged'}}
$f=[IO.File]::Open($full,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
try{
$r=[IO.StreamReader]::new($f,[Text.Encoding]::UTF8,$true,1024,$true)
$chars=New-Object char[] 512
$n=$r.ReadBlock($chars,0,512)
$prefix=-join $chars[0..([Math]::Max(0,$n-1))]
$first=$prefix -split '[\\r\\n]' | ForEach-Object {$_.Trim()} | Where-Object {$_ -and !$_.StartsWith('#')} | Select-Object -First 1
if($first -cmatch '^(-----BEGIN .*PRIVATE KEY|PuTTY-User-Key-File-|AGE-SECRET-KEY-)'){throw 'Private key contents are never shown.'}
& { $prefix; while(($n=$r.ReadBlock($chars,0,512)) -gt 0){[String]::new($chars,0,$n)} } | Out-Host -Paging
}finally{$f.Dispose()}`;

const base64 = (bytes: Uint8Array) =>
  btoa(Array.from(bytes, (b) => String.fromCharCode(b)).join(""));
export function filePagerCommand(path: string, windows: boolean): string {
  const filename = base64(new TextEncoder().encode(path));
  if (!windows) {
    const program = base64(new TextEncoder().encode(POSIX));
    return `python3 -c 'import base64;exec(base64.b64decode("${program}"))' '${filename}'`;
  }
  const script = WINDOWS.replace("__FILE_DATA__", filename);
  const bytes = Uint8Array.from(
    script.split("").flatMap((char) => [char.charCodeAt(0) & 255, char.charCodeAt(0) >> 8]),
  );
  return "powershell.exe -NoProfile -EncodedCommand " + base64(bytes);
}
