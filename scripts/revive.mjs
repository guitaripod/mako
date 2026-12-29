#!/usr/bin/env node
/**
 * Lets mako's Rust instance start again after Cloudflare ended a request for its CPU time. An instance cut off that way
 * never runs a task again and hangs every later request of every tenant on that edge (P3.22, ops/runbooks/mako.md),
 * and worker-build only starts a fresh one after a trap, which this is not.
 *
 * It runs after worker-build and writes a count into the module it built: of calls into the instance that have begun and
 * not returned, and of ticks its task queue has asked for and not been given. Both are nil whenever the event loop is
 * reached, so a request that finds either standing knows the last turn was cut off, and has worker-build start a fresh
 * instance first. Every place is found by its shape, and a build whose shape has changed fails here.
 */
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const FILE = process.argv[2] ?? join(dirname(fileURLToPath(import.meta.url)), "../build/index.js");
const NAME = "[\\w$]+";

/** Rewrites the one place of a shape, and ends the build when there is none or more than one. */
function rewrite(code, what, shape, write) {
  const found = [...code.matchAll(new RegExp(shape, "g"))];
  if (found.length !== 1) {
    console.error(`revive: ${found.length} places look like ${what}; worker-build has changed, so read build/index.js and adjust this script`);
    process.exit(1);
  }
  return code.replace(found[0][0], () => write(found[0]));
}

let code = readFileSync(FILE, "utf8");
if (code.includes("midgarOpen")) process.exit(0);

code = rewrite(code, "a closure's call", `(${NAME})\\.a=0;try\\{return (${NAME}\\(${NAME},\\1\\.b,\\.\\.\\.${NAME}\\))\\}finally\\{`, ([, state, call]) =>
  `${state}.a=0;midgarOpen++;try{return ${call}}finally{midgarOpen--;`);

for (const entry of ["fetch", "scheduled"]) {
  code = rewrite(code, `the ${entry} entry`, `(function ${NAME}\\(${NAME},${NAME},${NAME}\\)\\{)([^{}]*?\\b${NAME}\\.${entry}\\([^{}]*?)\\}`, ([, head, body]) =>
    `${head}midgarOpen++;try{${body}}finally{midgarOpen--}}`);
}

code = rewrite(code, "the task queue's tick", `\\{(return )?queueMicrotask\\(([^{}]*?)\\)\\}`, ([, , tick]) =>
  `{let tick=${tick};midgarDue++,queueMicrotask((...due)=>{midgarDue--;return tick(...due)})}`);

code = rewrite(code, "the start of a fresh instance", `function (${NAME})\\(\\)\\{(${NAME})&&\\((console\\.log\\("Reinitializing Wasm application"\\))`, ([, name, broken, said]) =>
  `var midgarOpen=0,midgarDue=0;function ${name}(){(midgarOpen||midgarDue)&&(console.error("revive: the last turn was cut off",midgarOpen,midgarDue),midgarOpen=0,midgarDue=0,${broken}=!0);${broken}&&(${said}`);

writeFileSync(FILE, code);
console.log("revive: a cut-off instance starts again");
