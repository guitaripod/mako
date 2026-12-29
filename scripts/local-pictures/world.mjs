/**
 * Everything around mako in `scripts/test-local-pictures.mjs`, as one module that wrangler starts under several names.
 *
 * `front` is what the test talks to: `/__sql` runs a statement on the database mako uses, `/__cron` runs mako's schedule,
 * `/__stored` lists the stored files, and everything else goes to mako as it came. `identity`, `ledger` and `ops` stand in for those
 * services. What each answers is a row of `world` the test writes (`name` such as `held:Production:<id>`), and what each
 * was told is a row of `heard`, both in the same local database.
 */
const said = async (env, name) => {
  const row = await env.DB.prepare("SELECT answer FROM world WHERE name = ?1").bind(name).first();
  return row === null ? null : JSON.parse(row.answer);
};

const hear = (env, by, what) =>
  env.DB.prepare("INSERT INTO heard (by_whom, what) VALUES (?1, ?2)").bind(by, JSON.stringify(what)).run();

const front = {
  async "/__sql"(request, env) {
    const { sql, params } = await request.json();
    const { results } = await env.DB.prepare(sql).bind(...(params ?? [])).all();
    return Response.json(results);
  },
  async "/__stored"(_, env) {
    const { objects } = await env.IMAGES.list();
    return Response.json(objects.map((object) => object.key));
  },
  async "/__cron"(_, env) {
    const { outcome } = await env.MAKO.scheduled({ cron: "*/30 * * * *", scheduledTime: new Date() });
    return Response.json({ outcome });
  },
};

const identity = {
  async "/.well-known/jwks.json"(_, env) {
    return new Response(env.JWKS, { headers: { "content-type": "application/json" } });
  },
  async "/internal/exists"(request) {
    return Response.json({ exists: new URL(request.url).pathname.length > 0 });
  },
  async "/internal/receipt"() {
    return new Response("not found", { status: 404 });
  },
};

const ledger = {
  async "/internal/entitlements"(request, env) {
    const { midgarId, environment } = await request.json();
    if (await said(env, `away:${midgarId.toLowerCase()}`)) return new Response("unavailable", { status: 503 });
    return Response.json({ entitlements: (await said(env, `held:${environment}:${midgarId.toLowerCase()}`)) ?? [] });
  },
};

const ops = {
  async "/internal/cloud/notice"(request, env) {
    await hear(env, "ops", await request.json());
    return Response.json({ ok: true });
  },
};

const ROLES = { front, identity, ledger, ops };

export default {
  async fetch(request, env) {
    const { pathname } = new URL(request.url);
    const routes = ROLES[env.ROLE];
    const route = Object.keys(routes).find((path) => pathname === path || pathname.startsWith(`${path}/`));
    if (env.ROLE === "front" && route === undefined) return env.MAKO.fetch(request);
    if (route === undefined) return new Response("not found", { status: 404 });
    if (pathname.startsWith("/internal/") && request.headers.get("X-Midgar-Internal") !== env.SECRET) {
      return new Response("unauthorized", { status: 401 });
    }
    return routes[route](request, env);
  },
};
