// node build.mjs: writes index.html, one file that opens without a server.
import { readFileSync, writeFileSync } from "node:fs";
const read = (name) => readFileSync(new URL(name, import.meta.url), "utf8");
const logos = Object.fromEntries(["claude", "codex", "opencode"].map((n) => [n, "data:image/svg+xml," + encodeURIComponent(read(`logos/${n}.svg`))]));
const code = (read("status.js") + read("recordings.js")).replace(/^export /gm, "");
writeFileSync(new URL("index.html", import.meta.url), read("index.src.html").replace("/*INLINE*/", () => code).replace("/*LOGOS*/", () => JSON.stringify(logos)));
