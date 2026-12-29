#!/usr/bin/env node
/**
 * How long a guarded picture takes, by size: it has pictures made for real through `POST /internal/guard/rehearse`, which
 * keeps nothing and counts against nobody, and prints the median and the slowest tenth of each size with what they cost.
 * The `seconds` an app is told in src/image_models.rs come from here.
 *
 * Every picture is paid for. Alone it makes one at 1K, which shows that the way works; a median worth writing down takes
 * twenty of a size, about a dollar at 1K and 2K and two and a half at 4K, and is run only when the timing itself is in
 * question. What a run may cost is printed first, and one over half a dollar is refused without `--spend` naming as much.
 *
 * `--max` makes them from the Max tier, which has one size and costs up to thirty cents each.
 *
 *   GUARD_INTERNAL_SECRET=… node scripts/picture-times.mjs [--count 1] [--sizes 1K | --max] [--app tailscode] [--spend 1.20]
 */
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const option = (name, standard) => (process.argv.includes(name) ? process.argv[process.argv.indexOf(name) + 1] : standard);
const IS_MAX = process.argv.includes("--max");
const COUNT = Number(option("--count", "1"));
const SIZES = option("--sizes", "1K").split(",");
const APP = option("--app", "tailscode");
const BASE = option("--base", "https://openai-image-proxy.guitaripod.workers.dev");
const AT_ONCE = 4;
const MOST_USD = IS_MAX ? { "1K": 0.3 } : { "1K": 0.06, "2K": 0.06, "4K": 0.123 };
if (IS_MAX && SIZES.join() !== "1K") {
  console.error("Max has one size. Leave --sizes out.");
  process.exit(2);
}
const UNASKED_USD = 0.5;
const most = SIZES.reduce((sum, size) => sum + COUNT * (MOST_USD[size] ?? MOST_USD["4K"]), 0);
console.log(`${COUNT} each of ${SIZES.join(", ")}: at most $${most.toFixed(2)}`);
if (most > Math.max(UNASKED_USD, Number(option("--spend", "0")))) {
  console.error(`Not run. Say --spend ${(Math.ceil(most * 10) / 10).toFixed(1)} if the timing itself is what is in question.`);
  process.exit(2);
}
const HERE = dirname(fileURLToPath(import.meta.url));
const words = readFileSync(join(HERE, "guard-check/harmless.txt"), "utf8").split("\n").filter((line) => line && !line.startsWith("#"));

async function rehearse(resolution, n) {
  const answer = await fetch(`${BASE}/internal/guard/rehearse`, {
    method: "POST",
    headers: { "content-type": "application/json", "X-Midgar-Internal": process.env.GUARD_INTERNAL_SECRET },
    body: JSON.stringify({ app_id: APP, words: words[(n * 7) % words.length], resolution, is_max: IS_MAX }),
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
