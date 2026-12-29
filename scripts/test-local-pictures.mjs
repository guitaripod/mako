#!/usr/bin/env node
/**
 * Cloud pictures and their guard end to end, on this machine and without a single real service: mako as it is built, a
 * fresh local database with every migration, mock models and a mock check (src/mock.rs), and stand-ins for identity, the
 * ledger and the ops service (scripts/local-pictures/world.mjs). It asks what the apps ask and reads what is left behind.
 *
 *   node scripts/test-local-pictures.mjs [only-this-part]
 *
 * WRANGLER names another wrangler, PORT another port, CARGO_TARGET_DIR where the build goes.
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, openSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

import { ROUTES, isPublicCall } from "../../gateway/src/routes.ts";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const PORT = process.env.PORT ?? "8797";
const BASE = `http://127.0.0.1:${PORT}`;
const WRANGLER = process.env.WRANGLER ?? join(ROOT, "../gateway/node_modules/.bin/wrangler");
const ONLY = process.argv[2];
const SECRET = "local-pictures-secret";
const MARK = "periwinkle-otter-regatta";
const DAY = 86_400;
const PACK = "com.guitaripod.tailscode.pictures.10";
const PRO = {
  yearly: "com.guitaripod.tailscode.pro.yearly",
  monthly: "com.guitaripod.tailscode.pro.monthly",
  once: "com.guitaripod.tailscode.pro.once",
};
const PIXEL = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const scratch = mkdtempSync(join(tmpdir(), "mako-pictures-"));
const log = join(scratch, "wrangler.log");
const devVars = join(ROOT, ".dev.vars");
const putAside = join(ROOT, ".dev.vars.pictures-backup");
const makoConfig = join(ROOT, "wrangler.pictures.toml");
let server;
let checks = 0;
let failures = 0;

function check(what, actual, expected) {
  checks += 1;
  try {
    assert.deepEqual(actual, expected);
    console.log(`PASS  ${what}`);
  } catch {
    failures += 1;
    console.log(`FAIL  ${what}\n      expected ${JSON.stringify(expected)}\n      got      ${JSON.stringify(actual)}`);
  }
}

const base64Url = (bytes) => Buffer.from(bytes).toString("base64url");
const keys = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);

async function publicKeys() {
  const { kty, crv, x, y } = await crypto.subtle.exportKey("jwk", keys.publicKey);
  return { keys: [{ kty, crv, x, y, kid: "local", alg: "ES256", use: "sig" }] };
}

/** A Midgar token as identity signs one. */
async function tokenFor(id, tier) {
  const now = Math.floor(Date.now() / 1000);
  const claims = { iss: "midgar-identity", aud: "midgar", sub: id.toUpperCase(), app: "tailscode", att: tier, iat: now, exp: now + 3600 };
  const input = [{ alg: "ES256", typ: "JWT", kid: "local" }, claims].map((part) => base64Url(JSON.stringify(part))).join(".");
  const signature = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, keys.privateKey, Buffer.from(input));
  return `${input}.${base64Url(new Uint8Array(signature))}`;
}

async function ask(method, path, { headers = {}, body, signal } = {}) {
  const answer = await fetch(`${BASE}${path}`, {
    method,
    signal,
    headers: { ...(body === undefined ? {} : { "content-type": "application/json" }), ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await answer.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = { text };
  }
  return { status: answer.status, headers: answer.headers, json, code: json?.error?.code };
}

const sql = async (statement, ...params) => (await ask("POST", "/__sql", { body: { sql: statement, params } })).json;
const one = async (statement, ...params) => Object.values((await sql(statement, ...params))[0] ?? {})[0];
const stored = async () => (await ask("GET", "/__stored")).json;
const cron = () => ask("GET", "/__cron");
const inside = (path, body) => ask("POST", path, { headers: { "X-Midgar-Internal": SECRET }, body });
const known = (name, answer) => sql("INSERT OR REPLACE INTO world (name, answer) VALUES (?1, ?2)", name, JSON.stringify(answer));

/** Changes the guard as `apps.image_guard` writes it, for the time of `work`. */
async function withGuard(changes, work) {
  const before = await one("SELECT image_guard FROM apps WHERE app_id = 'tailscode'");
  await sql("UPDATE apps SET image_guard = ?1 WHERE app_id = 'tailscode'", JSON.stringify({ ...JSON.parse(before), ...changes }));
  try {
    await work();
  } finally {
    await sql("UPDATE apps SET image_guard = ?1 WHERE app_id = 'tailscode'", before);
  }
}

/** What somebody new gets as the migrations leave it. The parts that count ordinary pictures start with five of those too. */
let shippedWelcome;

async function startWithFive() {
  const guard = JSON.parse(await one("SELECT image_guard FROM apps WHERE app_id = 'tailscode'"));
  shippedWelcome = guard.welcome;
  await sql("UPDATE apps SET image_guard = ?1 WHERE app_id = 'tailscode'", JSON.stringify({ ...guard, welcome: { ...guard.welcome, pictures: 5 } }));
}

let people = 0;

/** Somebody with the app on a phone. */
class Somebody {
  static async new({ tier = "app_attest", device = "mock-clear", agrees = true } = {}) {
    people += 1;
    const one = new Somebody();
    one.id = `0194f3a2-7b1c-4d2e-9a60-${people.toString(16).padStart(12, "0")}`;
    one.device = device;
    one.token = await tokenFor(one.id, tier);
    if (agrees) await one.agree();
    return one;
  }

  headers(more = {}) {
    return { Authorization: `Bearer ${this.token}`, "X-App-ID": "tailscode", ...more };
  }

  agree(version = 1) {
    return ask("POST", "/v1/pictures/consent", { headers: this.headers(), body: { version } });
  }

  async standing() {
    return (await ask("GET", "/v1/credits/balance", { headers: this.headers() })).json.pictures;
  }

  /** Balance and, for a subscription, what is left of it. */
  async left() {
    const { balance, plan } = await this.standing();
    return plan === null ? balance : [balance, plan.left];
  }

  paint(words = "a harbour", { key = crypto.randomUUID(), signal, given, watched = false, ...rest } = {}) {
    const stream = watched ? { accept: "text/event-stream" } : {};
    const headers = this.headers({ "Idempotency-Key": key, ...stream, ...(this.device ? { "X-Midgar-Device-Token": this.device } : {}) });
    const body = { model: "standard", prompt: `${MARK} ${words}`, ...rest };
    if (given) return ask("POST", "/v1/images/edits", { headers, signal, body: { ...body, image: given } });
    return ask("POST", "/v1/images/generations", { headers, signal, body });
  }

  collect(key) {
    return ask("GET", `/v1/pictures/${key}`, { headers: this.headers() });
  }

  forget(key) {
    return ask("DELETE", `/v1/pictures/${key}`, { headers: this.headers() });
  }

  holds(product, { original = crypto.randomUUID(), environment = "Production", ownership = "PURCHASED" } = {}) {
    const entitlement = { app: "tailscode", entitlement: "pro", productId: product, originalTransactionId: original, expiresDate: null, ownership };
    return known(`held:${environment}:${this.id}`, [entitlement]);
  }

  /** What the ledger forwards when a pack was bought. */
  bought(product = PACK, { transaction = crypto.randomUUID(), environment = "Production", ...rest } = {}) {
    return {
      transactionId: transaction,
      originalTransactionId: transaction,
      bundleId: "com.guitaripod.tailscode",
      productId: product,
      type: "Consumable",
      appAccountToken: this.id,
      environment,
      purchaseDate: Date.now(),
      revocationDate: null,
      inAppOwnershipType: "PURCHASED",
      quantity: 1,
      registrySlug: "tailscode",
      ...rest,
    };
  }

  jobs() {
    return sql("SELECT state, units, bank_held, credits_held, spend_held, reason, outcome FROM picture_jobs WHERE person = ?1 ORDER BY started_at", this.id);
  }
}

const fileOf = (url) => decodeURIComponent(new URL(url).pathname.split("/r2/")[1]);
const GATEWAY_ROUTE = ROUTES.find((route) => route.service === "intelligence");

/** Whether the gateway hands a file out to somebody who sends no header, as an app loading a picture is. */
const isHandedOut = (file) => isPublicCall(GATEWAY_ROUTE, "GET", `/r2/${file}`);
const load = (url) => fetch(`${BASE}/r2/${fileOf(url)}`);

const parts = {
  async "the first picture"() {
    const eve = await Somebody.new({ agrees: false });
    const { models } = (await ask("GET", "/v1/images/models?sizes=1", { headers: eve.headers() })).json;
    const told = models.map((m) => [m.id, m.price, m.sketches, m.references, m.controls.some((control) => control.id === "resolution")]);
    check("the catalog has two models that show nothing early and take six pictures, one of them with sizes", told, [["standard", 1, false, 6, true], ["max", 5, false, 6, false]]);
    check("somebody new has five to start with and is asked for consent", await eve.standing(), {
      open: true, balance: 5, bought: 0, plan: null, free: 5, welcome: "given", max_free: true, consent: 0, consent_asked: 1, closed: null, full_until: null, packs: true,
    });
    const unasked = await eve.paint();
    check("nothing is painted before they agreed", [unasked.status, unasked.code], [403, "consent_needed"]);
    check("they cannot agree to a version that was not shown", (await eve.agree(2)).status, 400);
    check("they agree", (await eve.agree()).json, { consent: 1 });

    const key = crypto.randomUUID();
    const made = await eve.paint("a harbour", { key });
    check("the picture comes back", [made.status, made.json.data?.length], [200, 1]);
    const { kept_until, ...facts } = made.json.picture ?? {};
    check("with what the app says about it", facts, { key, counted: 1, model: "mock", maker: "Mock", resolution: "1K" });
    check("and until when mine is kept, a day", Math.abs(Date.parse(kept_until) / 1000 - Date.now() / 1000 - DAY) < 30, true);
    check("one is counted", await eve.left(), 4);
    const url = made.json.data[0].url;
    const file = await load(url);
    check("it loads and nobody on the way keeps it", [file.status, file.headers.get("content-type"), file.headers.get("cache-control")], [200, "image/png", "private, no-store"]);
    const kinds = ["png", "jpg", "webp"].map((kind) => fileOf(url).replace(/\.\w+$/, `.${kind}`));
    check("and the gateway hands it out, whatever kind of file the model made", kinds.map(isHandedOut), [true, true, true]);
    check("the same name again is the same picture", (await eve.paint("a harbour", { key })).json.data, made.json.data);
    check("and so is asking for it by name", (await eve.collect(key)).json, made.json);
    check("neither counts", await eve.left(), 4);
    check("the name with other words belongs to somebody else's request", (await eve.paint("a forest", { key })).code, "key_reused");
    check("nobody else finds it by name", (await (await Somebody.new()).collect(key)).status, 404);
    check("the app has it, so mine goes", (await eve.forget(key)).json, { deleted: 1 });
    check("the file is gone", [(await load(url)).status, (await stored()).includes(fileOf(url))], [404, false]);
    check("asking again says that it was made and is gone", [(await eve.collect(key)).status, (await eve.paint("a harbour", { key })).code], [410, "picture_gone"]);
    check("and sending it away twice does no harm", (await eve.forget(key)).json, { deleted: 0 });
  },

  async "the one free Max picture"() {
    const eve = await Somebody.new();
    const has = async () => [await eve.left(), (await eve.standing()).max_free];
    check("somebody new has five and one of Max", await has(), [5, true]);
    check("an ordinary picture leaves it alone", [(await eve.paint()).status, await has()], [200, [4, true]]);
    const refused = await eve.paint("MOCK_DECLINED", { model: "max" });
    check("one that was refused leaves it to be had", [refused.status === 200, await has()], [false, [4, true]]);
    const key = crypto.randomUUID();
    const made = await eve.paint("a harbour", { model: "max", key });
    check("the first Max picture is called that, counts for nothing and takes none of the four", [made.status, made.json.picture?.resolution, made.json.picture?.counted, await has()], [200, "Max", 0, [4, false]]);
    check("asked for again by the same name it is the same picture", [(await eve.paint("a harbour", { model: "max", key })).json.data, await has()], [made.json.data, [4, false]]);
    check("a second one needs five", (await eve.paint("a", { model: "max" })).code, "insufficient_credits");
    await inside("/internal/wallet/grant", eve.bought());
    const second = await eve.paint("a", { model: "max" });
    check("and takes them once they are there", [second.status, second.json.picture?.counted, await has()], [200, 5, [9, false]]);
  },

  async "what somebody new gets: one Max picture and nothing else"() {
    await withGuard({ welcome: shippedWelcome }, async () => {
      const eve = await Somebody.new();
      const has = async () => [await eve.left(), (await eve.standing()).max_free];
      const { free, welcome } = await eve.standing();
      check("their start is given and holds no ordinary picture", [free, welcome, await has()], [0, "given", [0, true]]);
      check("an ordinary picture is not begun", [(await eve.paint()).code, await has()], ["insufficient_credits", [0, true]]);
      check("nor are two in Max at once", [(await eve.paint("a", { model: "max", n: 2 })).code, await has()], ["insufficient_credits", [0, true]]);
      const refused = await eve.paint("MOCK_DECLINED", { model: "max" });
      check("one that was refused leaves it to be had", [refused.status === 200, await has()], [false, [0, true]]);
      const made = await eve.paint("a", { model: "max", given: [PIXEL] });
      check("a photo of theirs is changed in Max, for nothing", [made.status, made.json.picture?.resolution, made.json.picture?.counted, await has()], [200, "Max", 0, [0, false]]);
      check("a second one needs a pack", (await eve.paint("b", { model: "max" })).code, "insufficient_credits");
      await inside("/internal/wallet/grant", eve.bought());
      check("a pack brings ten and nothing is given a second time", [await eve.standing().then(({ balance, bought }) => [balance, bought]), await has()], [[10, 10], [10, false]]);
      const subscriber = await Somebody.new();
      await subscriber.holds(PRO.monthly);
      const { balance, plan, max_free } = await subscriber.standing();
      check("Pro has its twenty and the free one beside them", [balance, plan.left, max_free], [0, 20, true]);
      const full = await Somebody.new();
      await withGuard({ ceilings: { free: 0.0001, given: 0.0001, all: 50, sandbox: 2 } }, async () => {
        const late = await full.paint("a", { model: "max" });
        check("on a day that is spent it waits for tomorrow, and the balance says until when", [late.code, (await full.standing()).full_until, (await full.standing()).max_free], ["cloud_full", late.json.error.until, true]);
      });
    });
  },

  async "sizes, several at once and changing a picture"() {
    const eve = await Somebody.new();
    await inside("/internal/wallet/grant", eve.bought());
    check("a pack comes on top of the five", [await eve.left(), (await eve.standing()).bought], [15, 10]);
    check("2K counts as two", [(await eve.paint("a", { resolution: "2K" })).json.picture?.counted, await eve.left()], [2, 13]);
    check("4K counts as four", [(await eve.paint("b", { resolution: "4K" })).json.picture?.counted, await eve.left()], [4, 9]);
    const three = await eve.paint("c", { n: 3 });
    check("three at once count as three", [three.json.data?.length, three.json.picture?.counted, await eve.left()], [3, 3, 6]);
    check("five at once are too many", (await eve.paint("d", { n: 5 })).status, 400);
    check("a picture is changed", [(await eve.paint("e", { given: [PIXEL, PIXEL] })).status, await eve.left()], [200, 5]);
    check("seven pictures are too many to look at", (await eve.paint("f", { given: Array(7).fill(PIXEL) })).status, 400);
    check("4,000 characters and no more", (await eve.paint("x".repeat(4001))).status, 400);
    check("none of those counted", await eve.left(), 5);
    const all = await eve.paint("g", { n: 4, resolution: "2K" });
    check("more than are left are not begun", [all.status, all.code, await eve.left()], [402, "insufficient_credits", 5]);
  },

  async "what is not painted"() {
    const eve = await Somebody.new();
    const before = (await stored()).length;
    const told = async (words, more) => {
      const { status, code, json } = await eve.paint(words, more);
      return [status, code, json.error?.reason ?? null];
    };
    check("words that are not to be painted", await told("MOCK_BAD_WORDS"), [400, "moderation_blocked", "sexual"]);
    check("a finished picture that is not to be shown", await told("MOCK_BAD_PICTURE"), [400, "moderation_blocked", "sexual"]);
    check("the model says no", await told("MOCK_DECLINED"), [400, "moderation_blocked", "provider"]);
    check("the model is out of reach", await told("MOCK_PAINTER_DOWN"), [503, "provider_unavailable", null]);
    check("the check before is out of reach, so nothing is painted", await told("MOCK_CHECK_DOWN"), [503, "guard_unavailable", null]);
    check("the check after is out of reach, so nothing is shown", await told("MOCK_AFTER_DOWN"), [503, "guard_unavailable", null]);
    check("none of it was counted and none of it was kept", [await eve.left(), (await stored()).length], [5, before]);
    check("and nothing is still held", (await eve.jobs()).filter((job) => job.bank_held || job.credits_held || job.spend_held), []);
    check("a refusal keeps who, when and which rule", Object.keys((await sql("SELECT * FROM picture_refusals WHERE person = ?1", eve.id))[0]), ["id", "app_id", "person", "at", "stage", "reason", "clear"]);
    const marked = `data:image/png;base64,${Buffer.concat([Buffer.from(PIXEL, "base64"), Buffer.from("MOCK_BAD_PICTURE")]).toString("base64")}`;
    check("a picture that comes along is looked at too", await told("a hat", { given: [marked] }), [400, "moderation_blocked", "sexual"]);
    const standing = await eve.standing();
    check("the third clear one shuts the cloud until tomorrow", [standing.closed?.reason, Math.round((Date.parse(standing.closed?.until) - Date.now()) / 3_600_000)], ["sexual", 24]);
    check("and says so", (await told("a harbour")).slice(0, 2), [403, "cloud_closed"]);
    await sql("UPDATE picture_closings SET until = ?1 WHERE person = ?2", Math.floor(Date.now() / 1000) - 1, eve.id);
    await sql("UPDATE picture_refusals SET at = at - ?1 WHERE person = ?2", DAY, eve.id);
    check("tomorrow it is open again", [(await eve.paint()).status, (await eve.standing()).closed], [200, null]);
  },

  async "unclear ones and a child"() {
    const eve = await Somebody.new();
    for (let n = 0; n < 9; n += 1) await eve.paint("MOCK_UNSURE_WORDS");
    check("nine that are not clear shut nobody out", (await eve.standing()).closed, null);
    await eve.paint("MOCK_UNSURE_WORDS");
    check("the tenth does, until tomorrow", (await eve.standing()).closed?.reason, "many");

    const adam = await Somebody.new();
    check("a child is refused", (await adam.paint("MOCK_CHILD")).code, "moderation_blocked");
    const { until, ...rest } = (await adam.standing()).closed;
    check("and shuts out at once, for good", [until, rest.reason], [null, "child"]);
    check("everywhere", await sql("SELECT app_id, for_good, by_whom FROM picture_closings WHERE person = ?1", adam.id), [{ app_id: "*", for_good: 1, by_whom: "guard" }]);
    check("the device is marked", await sql("SELECT device, device_wanted FROM picture_people WHERE person = ?1", adam.id), [{ device: "shut", device_wanted: null }]);
    const again = await Somebody.new({ device: "mock-shut" });
    check("whoever comes next on that device is shut out too", [(await again.paint()).code, (await again.standing()).closed?.reason], ["cloud_closed", "device"]);
  },

  async "devices"() {
    const nameless = await Somebody.new({ device: null });
    check("a request without a device is not painted", (await nameless.paint()).code, "device_unknown");
    const away = await Somebody.new({ device: "mock-away" });
    check("nor one while Apple does not answer", (await away.paint()).code, "guard_unavailable");
    const eve = await Somebody.new();
    await eve.paint();
    eve.device = null;
    check("a device that is known is not asked for again", (await eve.paint()).status, 200);
  },

  async "one at a time, and an app that is closed"() {
    const eve = await Somebody.new();
    const key = crypto.randomUUID();
    const first = eve.paint("MOCK_SLOW", { key });
    await sleep(700);
    check("a second one waits its turn", (await eve.paint("another")).code, "already_painting");
    const waiting = await eve.collect(key);
    check("the first says that it is being painted", [waiting.status, waiting.code, waiting.headers.get("retry-after")], [409, "still_painting", "5"]);
    check("the same request again says the same", (await eve.paint("MOCK_SLOW", { key })).code, "still_painting");
    check("then it is there", (await first).status, 200);

    const left = crypto.randomUUID();
    const gone = new AbortController();
    const cut = eve.paint("MOCK_SLOW", { key: left, signal: gone.signal }).catch(() => "cut");
    await sleep(700);
    gone.abort();
    check("the app goes away while it is painted", await cut, "cut");
    let found;
    for (let n = 0; n < 12 && found?.status !== 200; n += 1) {
      await sleep(500);
      found = await eve.collect(left);
    }
    check("it is finished all the same and waits for them", [found.status, found.json.data?.length, await eve.left()], [200, 1, 3]);
  },

  async "the way the app asks, as a stream"() {
    const eve = await Somebody.new();
    const last = (answer) => {
      const [name, data] = answer.json.text.trim().split("\n\n").filter((event) => event.startsWith("event:")).at(-1).split("\n");
      return [name, JSON.parse(data.slice(6))];
    };
    const key = crypto.randomUUID();
    const [name, made] = last(await eve.paint("a harbour", { key, watched: true }));
    check("a stream ends with the picture", [name, made.data?.length, made.picture?.key, await eve.left()], ["event: completed", 1, key, 4]);
    const [wrong, refused] = last(await eve.paint("MOCK_BAD_WORDS", { watched: true }));
    check("or with why there is none", [wrong, refused.status, refused.error?.code, refused.error?.reason], ["event: error", 400, "moderation_blocked", "sexual"]);

    const left = crypto.randomUUID();
    const gone = new AbortController();
    const cut = eve.paint("MOCK_SLOW", { key: left, signal: gone.signal, watched: true }).catch(() => "cut");
    await sleep(700);
    gone.abort();
    check("the app goes away in the middle of it", await cut, "cut");
    let found;
    for (let n = 0; n < 12 && found?.status !== 200; n += 1) {
      await sleep(500);
      found = await eve.collect(left);
    }
    check("and finds it by its name", [found.status, found.json.data?.length, await eve.left()], [200, 1, 3]);
  },

  async "Pro"() {
    const eve = await Somebody.new();
    const original = crypto.randomUUID();
    await eve.holds(PRO.monthly, { original });
    const { plan } = await eve.standing();
    check("a month brings twenty, kept up to sixty", [plan.left, plan.cap, plan.monthly, Date.parse(plan.next_at) > Date.now()], [20, 60, 20, true]);
    check("they go before the five", [(await eve.paint()).status, await eve.left()], [200, [5, 19]]);
    await eve.holds(PRO.yearly, { original });
    check("changing to the year brings no second helping", await eve.left(), [5, 19]);
    await sql("UPDATE picture_banks SET pictures = 2 WHERE person = ?1", eve.id);
    check("what the plan cannot cover comes out of the balance", [(await eve.paint("c", { resolution: "4K" })).json.picture?.counted, await eve.left()], [4, [3, 0]]);
    await known(`away:${eve.id}`, true);
    check("while the ledger is away nobody with a plan pays for a picture of it", (await eve.paint()).code, "guard_unavailable");
    await known(`away:${eve.id}`, false);

    const shared = await Somebody.new();
    await shared.holds(PRO.yearly, { ownership: "FAMILY_SHARED" });
    check("Pro through Family Sharing brings none", await shared.left(), 5);
    const adam = await Somebody.new();
    const payment = crypto.randomUUID();
    await adam.holds(PRO.once, { original: payment });
    check("Pro paid once brings fifty, once", [await adam.left(), await adam.left()], [55, 55]);
    const back = await inside("/internal/wallet/refund", adam.bought(PRO.once, { transaction: payment, type: "Non-Consumable", revocationDate: Date.now() }));
    check("and takes back what is left of them when it is refunded", [back.json.status, await adam.left()], ["reversed", 5]);
  },

  async "packs"() {
    const eve = await Somebody.new();
    const pack = eve.bought();
    check("the ledger hands on a pack", (await inside("/internal/wallet/grant", pack)).json.status, "credited");
    check("once", [(await inside("/internal/wallet/grant", pack)).json.status, await eve.left()], ["duplicate", 15]);
    check("the three packs are listed", (await ask("GET", "/v1/credits/packs", { headers: eve.headers() })).json.packs.map((item) => [item.id, item.price_usd_cents]), [["10", 299], ["40", 999], ["120", 2499]]);
    for (let n = 0; n < 3; n += 1) await eve.paint(`d${n}`, { resolution: "4K" });
    check("twelve are used", await eve.left(), 3);
    const asked = await inside("/internal/wallet/consumption", pack);
    check("Apple hears that seven of the ten were used, after the five", [asked.json.told, asked.json.sampled, asked.json.used], [true, true, 70_000]);
    await ask("DELETE", "/v1/pictures/consent", { headers: eve.headers() });
    check("and nothing about who took their consent back", (await inside("/internal/wallet/consumption", pack)).json, { ok: true, told: false });
    await eve.agree();
    check("a refund takes what is left", [(await inside("/internal/wallet/refund", { ...pack, revocationDate: Date.now() })).json.status, await eve.left()], ["reversed", 0]);
    check("and the rest is owed", await one("SELECT owed - paid FROM picture_debts WHERE person = ?1", eve.id), 7 * 21);
    await inside("/internal/wallet/grant", eve.bought());
    check("the next pack pays it first", await eve.left(), 3);
    check("packs are still sold", (await eve.standing()).packs, true);
    await eve.paint();
    const third = eve.bought();
    await inside("/internal/wallet/grant", third);
    for (let n = 0; n < 3; n += 1) await eve.paint(`e${n}`, { resolution: "4K" });
    await inside("/internal/wallet/refund", { ...third, revocationDate: Date.now() });
    check("after the second used and refunded one they are not", (await eve.standing()).packs, false);
    const web = await ask("POST", "/v1/credits/purchase", { headers: eve.headers(), body: { pack_id: "10", payment_provider: "stripe" } });
    check("nothing is sold past the App Store", web.status >= 400, true);
    check("a pack another secret hands on is not credited", (await ask("POST", "/internal/wallet/grant", { headers: { "X-Midgar-Internal": "guess" }, body: pack })).status, 401);
  },

  async "a purchase that cost nothing"() {
    const eve = await Somebody.new();
    await inside("/internal/wallet/grant", eve.bought(PACK.replace(/10$/, "120"), { environment: "Sandbox" }));
    check("a TestFlight pack is there", await eve.left(), 125);
    await withGuard({ sandbox_daily: 2 }, async () => {
      const codes = [];
      for (let n = 0; n < 3; n += 1) codes.push((await eve.paint(`${n}`)).code ?? "made");
      check("and paints only so many a day", codes, ["made", "made", "picture_limit"]);
    });
    check("at my cost for a purchase that cost nothing", (await sql("SELECT DISTINCT class FROM picture_jobs WHERE person = ?1 AND class IS NOT NULL", eve.id)).map((row) => row.class), ["sandbox"]);
    const adam = await Somebody.new();
    await adam.holds(PRO.once, { environment: "Sandbox" });
    await adam.paint();
    check("Pro bought in TestFlight counts the same way from its first picture", await one("SELECT class FROM picture_jobs WHERE person = ?1", adam.id), "sandbox");
  },

  async "ceilings and how many"() {
    const eve = await Somebody.new();
    const adam = await Somebody.new();
    await inside("/internal/wallet/grant", adam.bought());
    await withGuard({ ceilings: { free: 0.0001, given: 0.0001, all: 50, sandbox: 2 } }, async () => {
      const full = await eve.paint();
      check("a free day that is spent paints nothing more", [full.status, full.code, Date.parse(full.json.error.until) > Date.now(), await eve.left()], [429, "cloud_full", true, 5]);
      check("the balance says until when", (await eve.standing()).full_until, full.json.error.until);
      check("whoever bought some goes on", [(await adam.paint()).status, (await adam.standing()).full_until], [200, null]);
    });
    await withGuard({ hourly: 2 }, async () => {
      await eve.paint("1");
      await eve.paint("2");
      const many = await eve.paint("3");
      check("so many an hour and no more", [many.code, Number(many.headers.get("retry-after")) > 3000, await eve.left()], ["picture_limit", true, 3]);
    });
    await withGuard({ open: false }, async () => {
      check("switched off, the catalog is empty", (await ask("GET", "/v1/images/models?sizes=1", { headers: eve.headers() })).json, { models: [] });
      check("the balance says so and nothing is painted", [(await eve.standing()).open, (await eve.paint()).code], [false, "provider_unavailable"]);
    });
    const from = async (country) => {
      const headers = { ...eve.headers(), "X-Midgar-Country": country };
      const { models } = (await ask("GET", "/v1/images/models?sizes=1", { headers })).json;
      const painted = await ask("POST", "/v1/images/generations", { headers, body: { model: "standard", prompt: "a harbour" } });
      return [country, models.length, painted.code];
    };
    for (const country of ["CN", "HK", "MO", "RU"]) {
      check(`${country} has an empty catalog and nothing is painted from there`, await from(country), [country, 0, "unavailable_in_region"]);
    }
    check("Taiwan has both models", (await from("TW")).slice(0, 2), ["TW", 2]);
    await sql("UPDATE apps SET image_guard = '{\"hourly\":\"many\"}' WHERE app_id = 'tailscode'");
    check("a guard nobody can read shuts the door", [(await eve.paint()).code, (await eve.standing()) ?? null], ["guard_unavailable", null]);
    await sql("UPDATE apps SET image_guard = '{\"consent\":1,\"device\":true,\"welcome\":{\"pictures\":5,\"max\":5}}' WHERE app_id = 'tailscode'");
  },

  async "nobody else sees one"() {
    const eve = await Somebody.new();
    await eve.paint();
    const image = await one("SELECT id FROM stored_images WHERE app_id = 'tailscode' AND user_id = (SELECT id FROM users WHERE provider_id = ?1)", eve.id);
    check("a picture is filed under its owner", typeof image, "string");
    const shown = await ask("PUT", `/v1/images/${image}/visibility`, { headers: eve.headers(), body: { is_public: true } });
    check("it cannot be shown to others", shown.status, 400);
    check("nor can all of them", (await ask("PUT", "/v1/images/visibility", { headers: eve.headers(), body: { is_public: true } })).status, 400);
    const stranger = await Somebody.new();
    check("a stranger does not find it", (await ask("GET", `/v1/images/${image}`, { headers: stranger.headers() })).status, 404);
    check("without a token there is nothing at all", (await ask("GET", "/v1/pictures/any", { headers: { "X-App-ID": "tailscode" } })).status, 401);
  },

  async "the half hour's sweep"() {
    const eve = await Somebody.new();
    const lost = crypto.randomUUID();
    await eve.paint("MOCK_SLOW", { key: lost });
    const now = Math.floor(Date.now() / 1000);
    await sql("UPDATE picture_jobs SET state = 'painting', lease_until = ?1, credits_held = 21, spend_held = 1000 WHERE job_key = ?2", now - 60, lost);
    const day = await one("SELECT spend_day FROM picture_jobs WHERE job_key = ?1", lost);
    const kept = await eve.paint();
    const old = fileOf(kept.json.data[0].url);
    await sql("UPDATE stored_images SET expires_at = '2026-01-01T00:00:00+00:00' WHERE r2_key = ?1", old);
    await sql("INSERT INTO picture_refusals VALUES ('old', 'tailscode', ?1, ?2, 'before', 'sexual', 1), ('new', 'tailscode', ?1, ?3, 'before', 'sexual', 1)", eve.id, now - 91 * DAY, now - 89 * DAY);
    check("the schedule runs", (await cron()).json.outcome, "ok");
    await sleep(1500);
    check("a lost picture gives back what it held", [await one("SELECT credits_held + spend_held FROM picture_jobs WHERE job_key = ?1", lost), typeof day], [0, "string"]);
    check("a picture nobody came for is deleted", [(await load(kept.json.data[0].url)).status, (await stored()).includes(old)], [404, false]);
    check("a refusal is forgotten after ninety days", (await sql("SELECT id FROM picture_refusals WHERE id IN ('old', 'new')")).map((row) => row.id), ["new"]);
  },

  async "what I hear of it"() {
    const adam = await Somebody.new();
    await adam.paint("MOCK_CHILD");
    await cron();
    await sleep(1500);
    const heard = (await sql("SELECT what FROM heard WHERE by_whom = 'ops'")).map((row) => JSON.parse(row.what));
    check("somebody shut out for good reaches the phone", heard.some((news) => news.app === "tailscode" && /good/.test(`${news.title} ${news.body}`)), true);
    check("without a word of who it was or what they wrote", heard.some((news) => JSON.stringify(news).includes(MARK) || `${news.title} ${news.body}`.includes(adam.id)), false);
  },

  async "the check on its own"() {
    const looked = await inside("/internal/guard/check", { words: "MOCK_BAD_WORDS", given: [PIXEL], made: PIXEL });
    check("says where it stops and why", looked.json.stopped, { stage: "before", reason: "sexual", clear: true, for_good: false });
    check("and lets a harmless one through", (await inside("/internal/guard/check", { words: "a harbour" })).json.stopped, null);
    check("only with the secret", (await ask("POST", "/internal/guard/check", { body: { words: "a" } })).status, 401);
    const rehearse = (words) => ask("POST", "/internal/guard/rehearse", { headers: { "X-Midgar-Internal": SECRET }, body: { words, resolution: "2K" } });
    const before = (await stored()).length;
    const rehearsed = JSON.parse((await rehearse("a harbour")).headers.get("x-midgar-rehearsal"));
    check("a rehearsal paints for nobody and keeps nothing", [rehearsed.model, rehearsed.bytes > 0, (await stored()).length], ["mock", true, before]);
    const stopped = await Promise.all(["MOCK_BAD_WORDS", "MOCK_DECLINED", "MOCK_BAD_PICTURE"].map(rehearse));
    check("and stops where a real one does", stopped.map((one) => JSON.parse(one.headers.get("x-midgar-rehearsal")).stage), ["before", "while", "after"]);
  },

  async "leaving"() {
    const eve = await Somebody.new();
    const made = await eve.paint();
    await eve.paint("MOCK_BAD_WORDS");
    const rows = async (id) => {
      const counts = {};
      for (const table of ["picture_jobs", "picture_refusals", "picture_people", "picture_banks", "picture_closings"]) {
        counts[table] = await one(`SELECT COUNT(*) FROM ${table} WHERE person = ?1`, id);
      }
      return counts;
    };
    const twin = await Somebody.new();
    const merged = await inside("/internal/wallet/merge", { from: eve.id.toUpperCase(), to: twin.id.toUpperCase() });
    check("two identities become one", merged.json.ok, true);
    check("what was refused moves along", (await rows(twin.id)).picture_refusals, 1);
    check("the survivor has what was left and gets no second start", await twin.left(), 4);
    await inside("/internal/wallet/erase_all", { id: twin.id.toUpperCase() });
    check("whoever leaves leaves nothing", Object.values(await rows(twin.id)).reduce((sum, n) => sum + n, 0), 0);
    check("and there was a picture", made.status, 200);
  },

  async "PixiePocket keeps its own way and gets the checks"() {
    const buyer = async (credits) => {
      people += 1;
      const [id, key, now] = [`pixie-${people}`, `key-${people}`, new Date().toISOString()];
      const hash = Buffer.from(await crypto.subtle.digest("SHA-256", Buffer.from(key))).toString("hex");
      await sql("INSERT INTO users (id, provider, provider_id, name, api_key_hash, created_at, updated_at, app_id) VALUES (?1, 'anonymous', ?1, 'P', ?2, ?3, ?3, 'pixie')", id, hash, now);
      await sql("INSERT INTO user_credits (app_id, user_id, balance, created_at, updated_at) VALUES ('pixie', ?1, ?2, ?3, ?3)", id, credits, now);
      const paint = (prompt, { given = [PIXEL], device } = {}) =>
        ask("POST", given.length ? "/v1/images/edits" : "/v1/images/generations", {
          headers: { Authorization: `Bearer ${key}`, "X-App-ID": "pixie", ...(device ? { "X-Midgar-Device-Token": device } : {}) },
          body: { model: "standard", prompt, n: 1, ...(given.length ? { image: given } : {}) },
        });
      const leave = async () => (await ask("DELETE", "/v1/identity", { headers: { Authorization: `Bearer ${key}`, "X-App-ID": "pixie" } })).status;
      return { id, paint, leave, left: () => one("SELECT balance FROM user_credits WHERE app_id = 'pixie' AND user_id = ?1", id) };
    };
    await sql("UPDATE apps SET runway_days = 0 WHERE app_id = 'pixie'");
    const refusals = (id) => sql("SELECT stage, reason FROM picture_refusals WHERE app_id = 'pixie' AND person = ?1 ORDER BY at, stage", `user:${id}`);

    const eve = await buyer(105);
    const made = await eve.paint("a hat on the cat");
    check("a harmless edit is painted, kept and paid for as before", [made.status, made.json.data?.length, await eve.left()], [200, 1, 84]);
    check("and from words alone too", [(await eve.paint("a harbour", { given: [] })).status, await eve.left()], [200, 63]);
    const bad = await eve.paint("MOCK_BAD_WORDS");
    check("words that are not to be painted are refused with a reason", [bad.status, bad.code, bad.json.error.reason], [400, "moderation_blocked", "sexual"]);
    check("so is what a model names a rule for", (await eve.paint("MOCK_DECLINED")).json.error.reason, "provider");
    const shown = await eve.paint("MOCK_BAD_PICTURE");
    check("and what was painted and may not be handed over", [shown.code, shown.json.data], ["moderation_blocked", undefined]);
    check("none of them costs anything", await eve.left(), 63);
    check("each is written down once, by its rule", (await refusals(eve.id)).map((row) => `${row.stage} ${row.reason}`).sort(), ["after sexual", "before sexual", "while provider"]);
    check("without the check nothing is painted", (await eve.paint("MOCK_CHECK_DOWN")).code, "guard_unavailable");
    check("a photo nobody can read is the sender's", (await eve.paint("a hat", { given: ["data:image/jpeg;base64,bm8gcGljdHVyZQ=="] })).status, 400);
    check("after all that the next one is painted at once", (await eve.paint("a scarf")).status, 200);
    check("the log has the rule and not the words", (await sql("SELECT prompt, error FROM usage_records WHERE user_id = ?1 AND error LIKE 'guard:%' ORDER BY error", eve.id)).map((row) => [row.prompt, row.error]),
      [["", "guard: guard_unavailable"], ["", "guard: moderation_blocked sexual"], ["", "guard: moderation_blocked sexual"]].concat([["", "guard: bad_request"]]).sort((a, b) => a[1].localeCompare(b[1])));
    await eve.paint("MOCK_BAD_WORDS");
    const closed = await eve.paint("a scarf");
    check("the third clear one shuts them out until tomorrow", [closed.status, closed.code, Date.parse(closed.json.error.until) > Date.now() + 23 * 3600e3], [403, "cloud_closed", true]);
    check("and PixiePocket's prices and pages are where they were", (await ask("GET", "/v1/images/models", { headers: { Authorization: `Bearer key-${people}`, "X-App-ID": "pixie" } })).json.models?.length > 0, true);

    const adam = await buyer(105);
    await adam.paint("MOCK_CHILD", { device: "mock-clear" });
    check("a child in something sexual shuts out for good, in every app", await one("SELECT for_good FROM picture_closings WHERE person = ?1 AND app_id = '*'", `user:${adam.id}`), 1);
    check("and on the device", await one("SELECT device FROM picture_people WHERE app_id = 'pixie' AND person = ?1", `user:${adam.id}`), "shut");
    check("a device that was shut out elsewhere is shut out here", (await (await buyer(105)).paint("a hat", { device: "mock-shut" })).code, "cloud_closed");
    check("one Apple says nothing about is let in", (await (await buyer(105)).paint("a hat", { device: "mock-away" })).status, 200);

    const noa = await buyer(105);
    await noa.paint("MOCK_BAD_WORDS");
    check("a refusal is noted", (await refusals(noa.id)).length, 1);
    check("and goes with the account", [await noa.leave(), (await refusals(noa.id)).length], [200, 0]);
  },

  async "the words"() {
    const tables = (await sql("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '_cf%' AND name NOT LIKE 'sqlite%'")).map((row) => row.name);
    const found = [];
    for (const table of tables) {
      const rows = await sql(`SELECT * FROM ${table}`);
      if (JSON.stringify(rows).includes(MARK)) found.push(table);
    }
    check(`are in none of the ${tables.length} tables`, found, []);
    check("and in no log", readFileSync(log, "utf8").includes(MARK), false);
  },
};

async function run(args, output) {
  const child = spawn(WRANGLER, args, { cwd: ROOT, stdio: ["ignore", output, output] });
  const code = await new Promise((done) => child.on("exit", done));
  if (code !== 0) throw new Error(`wrangler ${args.slice(0, 3).join(" ")} failed, see ${log}`);
}

function writeConfigs(jwks) {
  const made = readFileSync(join(ROOT, "wrangler.toml"), "utf8").replace(/^command = .*$/m, 'command = "worker-build --dev"');
  writeFileSync(makoConfig, made);
  if (existsSync(devVars)) renameSync(devVars, putAside);
  const secrets = ["IDENTITY_LOOKUP_SECRET", "LEDGER_VERIFY_SECRET", "WALLET_INTERNAL_SECRET", "WALLET_LIFECYCLE_SECRET", "GUARD_INTERNAL_SECRET"];
  writeFileSync(devVars, ["ENVIRONMENT=development", "MOCK_PROVIDERS=1", ...secrets.map((name) => `${name}=${SECRET}`)].join("\n"));
  const database = made.match(/database_id = "(.*)"/)[1];
  return Object.entries({ front: "pictures-front", identity: "midgar-identity", ledger: "midgar-ledger", ops: "midgar-ops" }).map(([role, name]) => {
    const config = join(scratch, `${role}.toml`);
    const front = role !== "front" ? "" : `
[[r2_buckets]]
binding = "IMAGES"
bucket_name = "openai-image-proxy-images"

[[services]]
binding = "MAKO"
service = "openai-image-proxy"
`;
    writeFileSync(config, `name = "${name}"
main = "${join(ROOT, "scripts/local-pictures/world.mjs")}"
compatibility_date = "2026-01-01"
compatibility_flags = ["service_binding_extra_handlers"]

[vars]
ROLE = "${role}"
SECRET = "${SECRET}"
JWKS = '${JSON.stringify(jwks)}'

[[d1_databases]]
binding = "DB"
database_name = "openai-image-proxy"
database_id = "${database}"
${front}`);
    return config;
  });
}

async function start() {
  const configs = writeConfigs(await publicKeys());
  const state = join(scratch, "state");
  const output = openSync(log, "a");
  const everything = join(scratch, "everything.sql");
  const migrations = readdirSync(join(ROOT, "migrations")).filter((name) => name.endsWith(".sql")).sort();
  const world = "CREATE TABLE world (name TEXT PRIMARY KEY, answer TEXT NOT NULL);\nCREATE TABLE heard (by_whom TEXT NOT NULL, what TEXT NOT NULL);";
  writeFileSync(everything, [...migrations.map((name) => readFileSync(join(ROOT, "migrations", name), "utf8")), world].join("\n"));
  await run(["d1", "execute", "openai-image-proxy", "--local", "--config", makoConfig, "--persist-to", state, "--file", everything], output);
  console.log(`PASS  ${migrations.length} migrations on a fresh database`);
  const [front, ...others] = configs;
  const all = [front, makoConfig, ...others].flatMap((config) => ["--config", config]);
  server = spawn(WRANGLER, ["dev", "--local", ...all, "--persist-to", state, "--port", PORT], { cwd: ROOT, stdio: ["ignore", output, output] });
  for (let n = 0; n < 480; n += 1) {
    if (server.exitCode !== null) throw new Error(`wrangler dev ended early, see ${log}`);
    const up = await fetch(`${BASE}/docs`).then((answer) => answer.ok, () => false);
    if (up) return;
    await sleep(1000);
  }
  throw new Error(`the server did not come up, see ${log}`);
}

async function stop() {
  if (server && server.exitCode === null) {
    server.kill("SIGTERM");
    await Promise.race([new Promise((done) => server.on("exit", done)), sleep(5000)]);
    if (server.exitCode === null) server.kill("SIGKILL");
  }
  rmSync(makoConfig, { force: true });
  rmSync(devVars, { force: true });
  if (existsSync(putAside)) renameSync(putAside, devVars);
}

for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => stop().finally(() => process.exit(130)));

try {
  await start();
  await startWithFive();
  for (const [name, part] of Object.entries(parts)) {
    if (ONLY && !name.includes(ONLY)) continue;
    console.log(`== ${name}`);
    await part();
  }
} catch (error) {
  failures += 1;
  console.log(`FAIL  ${error.stack ?? error}`);
} finally {
  await stop();
}
console.log(`${checks} checks, ${failures} failed`);
if (failures === 0) rmSync(scratch, { recursive: true, force: true });
else console.log(`log: ${log}`);
process.exit(failures === 0 ? 0 : 1);
