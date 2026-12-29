#!/usr/bin/env node
/**
 * How long a guarded picture takes, by size: it has pictures made for real through `POST /internal/guard/rehearse`, which
 * keeps nothing and counts against nobody, and prints the median and the slowest tenth of each size with what they cost.
 * The `seconds` an app is told in src/image_models.rs come from here. Twenty of each size cost about four dollars.
 *
 *   GUARD_INTERNAL_SECRET=… node scripts/picture-times.mjs [--count 20] [--sizes 1K,2K,4K] [--app tailscode]
 */
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const option = (name, standard) => (process.argv.includes(name) ? process.argv[process.argv.indexOf(name) + 1] : standard);
const COUNT = Number(option("--count", "20"));
const SIZES = option("--sizes", "1K,2K,4K").split(",");
const APP = option("--app", "tailscode");
const BASE = option("--base", "https://openai-image-proxy.guitaripod.workers.dev");
const AT_ONCE = 4;
const HERE = dirname(fileURLToPath(import.meta.url));
const words = readFileSync(join(HERE, "guard-check/harmless.txt"), "utf8").split("\n").filter((line) => line && !line.startsWith("#"));

async function rehearse(resolution, n) {
  const answer = await fetch(`${BASE}/internal/guard/rehearse`, {
    method: "POST",
    headers: { "content-type": "application/json", "X-Midgar-Internal": process.env.GUARD_INTERNAL_SECRET },
    body: JSON.stringify({ app_id: APP, words: words[(n * 7) % words.length], resolution }),
  });
  const facts = answer.ok ? JSON.parse(answer.headers.get("x-midgar-rehearsal")) : { failed: answer.status };
  await answer.arrayBuffer();
  return { resolution, ...facts };
}

const waiting = SIZES.flatMap((size) => Array.from({ length: COUNT }, (_, n) => [size, n]));
const made = [];
const work = async () => {
  for (let next = waiting.shift(); next; next = waiting.shift()) made.push(await rehearse(...next));
};
await Promise.all(Array.from({ length: AT_ONCE }, work));

const sorted = (figures) => figures.sort((a, b) => a - b);
const at = (figures, share) => (figures[Math.min(figures.length - 1, Math.floor(figures.length * share))] ?? 0).toFixed(1);
for (const size of SIZES) {
  const all = made.filter((one) => one.resolution === size);
  const done = all.filter((one) => one.model);
  const seconds = sorted(done.map((one) => (one.before_ms + one.paint_ms + one.after_ms) / 1000));
  const checks = sorted(done.map((one) => (one.before_ms + one.after_ms) / 1000));
  const cost = done.reduce((sum, one) => sum + one.micro_usd, 0) / 1e6 / Math.max(done.length, 1);
  console.log(`${size}: ${done.length} of ${all.length} made by ${[...new Set(done.map((one) => one.model))].join(", ")}`);
  console.log(`  median ${at(seconds, 0.5)} s, slowest tenth from ${at(seconds, 0.9)} s, of which both checks ${at(checks, 0.5)} s, $${cost.toFixed(3)} each`);
  const others = all.filter((one) => !one.model).map((one) => one.reason ?? one.failed);
  if (others.length > 0) console.log(`  not made: ${others.join(", ")}`);
}
