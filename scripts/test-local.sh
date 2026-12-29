#!/usr/bin/env bash
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

PORT="${PORT:-8799}"
BASE="http://127.0.0.1:$PORT"
DB_NAME="openai-image-proxy"
BUCKET="openai-image-proxy-images"
STATE="$ROOT/.wrangler/test-local-state"
CONFIG="$ROOT/wrangler.local.toml"
DEV_VARS="$ROOT/.dev.vars"
DEV_VARS_BACKUP="$ROOT/.dev.vars.test-local-backup"
LOG="$(mktemp "${TMPDIR:-/tmp}/mako-local-log.XXXXXX")"
BODY="$(mktemp -t mako-local-body.XXXXXX)"
IDENTITY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mako-local-identity.XXXXXX")"
IDENTITY_CONFIG="$IDENTITY_DIR/wrangler.toml"
LEDGER_CONFIG="$IDENTITY_DIR/wrangler-ledger.toml"
MINTED="$IDENTITY_DIR/minted.json"
LOOKUP_SECRET="local-lookup-secret"
VERIFY_SECRET="local-verify-secret"
LIFECYCLE_SECRET="local-lifecycle-secret"
GRANT_SECRET="local-grant-secret"
SERVER_PID=""
GOOGLE_PID=""
FAILURES=0
STEPS=0

cleanup() {
  if [ -n "$SERVER_PID" ]; then
    kill "$SERVER_PID" 2>/dev/null
    wait "$SERVER_PID" 2>/dev/null
  fi
  if [ -n "$GOOGLE_PID" ]; then
    kill "$GOOGLE_PID" 2>/dev/null
    wait "$GOOGLE_PID" 2>/dev/null
  fi
  rm -rf "$CONFIG" "$BODY" "$IDENTITY_DIR"
  if [ -f "$DEV_VARS_BACKUP" ]; then
    mv "$DEV_VARS_BACKUP" "$DEV_VARS"
  else
    rm -f "$DEV_VARS"
  fi
}
trap cleanup EXIT

export PATH="/opt/homebrew/bin:$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${TMPDIR:-/tmp}/mako-target}"

if [ -z "${WRANGLER:-}" ]; then
  WRANGLER="$ROOT/../gateway/node_modules/.bin/wrangler"
  [ -x "$WRANGLER" ] || WRANGLER="npx wrangler"
fi

if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
  echo "FAIL  something else answers on port $PORT; name a free one with PORT="
  exit 1
fi

wrangler_local() {
  $WRANGLER "$@" --config "$CONFIG" --persist-to "$STATE"
}

sql_file() {
  wrangler_local d1 execute "$DB_NAME" --local --file "$1" >/dev/null 2>>"$LOG"
}

sql_json() {
  wrangler_local d1 execute "$DB_NAME" --local --json --command "$1" 2>>"$LOG"
}

sql_value() {
  case "$1" in
    SELECT*) ;;
    *) sql_json "$1"; return ;;
  esac
  python3 -I -c '
import glob, sqlite3, sys
files = [path for path in glob.glob(sys.argv[1] + "/v3/d1/*/*.sqlite") if not path.endswith("metadata.sqlite")]
row = sqlite3.connect(f"file:{files[0]}?mode=ro", uri=True, timeout=20).execute(sys.argv[2]).fetchone()
print("" if row is None else row[0])
' "$STATE" "$1" 2>>"$LOG"
}

json_get() {
  python3 -I -c '
import json, sys
path = sys.argv[1].split("/")
try:
    value = json.load(open(sys.argv[2]))
    for part in path:
        value = value[part] if not isinstance(value, list) else value[int(part)]
    print("null" if value is None else (json.dumps(value) if isinstance(value, (dict, list, bool)) else value))
except Exception:
    print("MISSING")
' "$1" "$BODY"
}

has_key() {
  python3 -I -c '
import json, sys
value = json.load(open(sys.argv[2]))
print("yes" if sys.argv[1] in value else "no")
' "$1" "$BODY" 2>/dev/null || echo "no"
}

call() {
  local method="$1" path="$2" key="$3" body="${4:-}" app="${5:-dreameater}"
  local args=(-s -o "$BODY" -w '%{http_code}' -X "$method" "$BASE$path" -H "X-App-ID: $app" -H "Authorization: Bearer $key")
  if [ -n "$body" ]; then
    args+=(-H "Content-Type: application/json" --data "$body")
  fi
  STATUS=$(curl "${args[@]}")
}

check() {
  local label="$1" expected="$2" actual="$3"
  STEPS=$((STEPS + 1))
  if [ "$expected" = "$actual" ]; then
    echo "PASS  $label"
  else
    echo "FAIL  $label (expected '$expected', got '$actual')"
    echo "      body: $(head -c 300 "$BODY")"
    FAILURES=$((FAILURES + 1))
  fi
}

balance_of() {
  call GET /v1/credits/balance "$1" "" "${2:-dreameater}"
  json_get balance
}

echo "== building and preparing a fresh local database"
sed -e 's|^command = .*|command = "worker-build --dev"|' -e 's|^WALLET_LINKING = .*|WALLET_LINKING = "off"|' wrangler.toml > "$CONFIG"

if [ -f "$DEV_VARS" ]; then
  cp "$DEV_VARS" "$DEV_VARS_BACKUP"
fi
cat > "$DEV_VARS" <<EOF
ENVIRONMENT=development
MOCK_PROVIDERS=1
LEDGER_VERIFY_SECRET=$VERIFY_SECRET
EOF

prepare_local_identity() {
  node scripts/local-identity/mint.mjs dream-eater > "$MINTED" || return 1
  local jwks
  jwks="$(python3 -I -c 'import json, sys; print(json.dumps(json.load(open(sys.argv[1]))["jwks"]))' "$MINTED")" || return 1
  cat > "$IDENTITY_CONFIG" <<TOML
name = "midgar-identity"
main = "$ROOT/scripts/local-identity/worker.mjs"
compatibility_date = "2024-01-01"

[vars]
JWKS = '$jwks'
LOOKUP_SECRET = "$LOOKUP_SECRET"
KNOWN_IDS = "$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["ids"]["second"].lower())' "$MINTED")"
TOML
  cat > "$LEDGER_CONFIG" <<TOML
name = "midgar-ledger"
main = "$ROOT/scripts/local-ledger/worker.mjs"
compatibility_date = "2024-01-01"

[vars]
VERIFY_SECRET = "$VERIFY_SECRET"
PREMIUM_IDS = "$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["ids"]["premium"].lower())' "$MINTED")"
DOWN_IDS = "$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["ids"]["premium_down"].lower())' "$MINTED")"
TOML
}

minted_token() {
  python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["tokens"][sys.argv[2]])' "$MINTED" "$1"
}

rm -rf "$STATE"
mkdir -p "$STATE"

MIGRATIONS="$IDENTITY_DIR/migrations.sql"
for migration in $(ls migrations/*.sql | sort); do
  cat "$migration"
  echo
done > "$MIGRATIONS"
if ! sql_file "$MIGRATIONS"; then
  echo "FAIL  the migrations did not apply (see $LOG)"
  tail -20 "$LOG"
  exit 1
fi
echo "PASS  all migrations applied in order to a fresh local D1"

SEED="$(mktemp -t mako-local-seed.XXXXXX)"
NOW="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
key_hash() {
  printf %s "$1" | openssl dgst -sha256 -r | cut -d' ' -f1
}
cat > "$SEED" <<EOF
INSERT INTO users (id, provider, provider_id, name, api_key_hash, created_at, updated_at, app_id) VALUES
 ('u-free',     'anonymous', 'free',     'Free',     '$(key_hash key_free)',     '$NOW', '$NOW', 'dreameater'),
 ('u-premium',  'anonymous', 'premium',  'Premium',  '$(key_hash key_premium)',  '$NOW', '$NOW', 'dreameater'),
 ('u-broke',    'anonymous', 'broke',    'Broke',    '$(key_hash key_broke)',    '$NOW', '$NOW', 'dreameater'),
 ('u-throw',    'anonymous', 'throw',    'Throw',    '$(key_hash key_throw)',    '$NOW', '$NOW', 'dreameater'),
 ('u-pixie',    'anonymous', 'pixie',    'Pixie',    '$(key_hash key_pixie)',    '$NOW', '$NOW', 'pixie'),
 ('u-scrub',    'anonymous', 'scrub',    'Scrub',    '$(key_hash key_scrub)',    '$NOW', '$NOW', 'scrubme'),
 ('u-hide',     'anonymous', 'hide',     'Hide',     '$(key_hash key_hide)',     '$NOW', '$NOW', 'pixie');
UPDATE users SET premium_cached = 1, premium_checked_at = '$NOW' WHERE id = 'u-premium';
INSERT INTO api_keys (key_hash, user_id, app_id, created_at, last_used_at) VALUES
 ('prune-never-used-old', 'u-pixie', 'pixie', '2025-01-01T00:00:00+00:00', NULL),
 ('prune-last-used-old', 'u-pixie', 'pixie', '2025-01-01T00:00:00+00:00', '2025-06-01T00:00:00+00:00'),
 ('prune-created-old-used-now', 'u-pixie', 'pixie', '2025-01-01T00:00:00+00:00', '$NOW'),
 ('prune-created-now', 'u-pixie', 'pixie', '$NOW', NULL);
INSERT INTO user_credits (app_id, user_id, balance, created_at, updated_at) VALUES
 ('dreameater', 'u-free', 5, '$NOW', '$NOW'),
 ('dreameater', 'u-premium', 0, '$NOW', '$NOW'),
 ('dreameater', 'u-broke', 0, '$NOW', '$NOW'),
 ('dreameater', 'u-throw', 3, '$NOW', '$NOW'),
 ('pixie', 'u-pixie', 100, '$NOW', '$NOW'),
 ('scrubme', 'u-scrub', 0, '$NOW', '$NOW');
INSERT INTO chat_aliases (app_id, alias, model, system_prompt, response_schema, max_tokens, temperature, flat_credits, weekly_free, premium_bypass, version) VALUES
 ('dreameater', 'test.reading', 'gemini-3-flash-preview', 'Write in {language}.', '{"type":"object","properties":{"essence":{"type":"string"}},"required":["essence"]}', 900, 0.4, 1, 2, 1, 7),
 ('dreameater', 'test.followup', 'claude-haiku-4-5', 'Answer briefly in {language}.', NULL, NULL, NULL, 1, 0, 0, 3);
INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality, image_count, total_tokens, input_tokens, output_tokens, text_tokens, image_tokens, r2_keys, response_time_ms, created_at) VALUES
 ('ur-throw', 'dreameater', 'u-throw', 'generation', 'gemini', 'm', 'old dream text', '1024x1024', 'low', 1, 0, 0, 0, 0, 0, '[]', 1, '$NOW');
INSERT INTO paywall_events (id, app_id, user_id, capability, balance, created_at) VALUES ('pw-throw', 'dreameater', 'u-throw', 'chat.completion', 0, '$NOW');
INSERT INTO weekly_usage (app_id, user_id, alias, week_start, used) VALUES ('dreameater', 'u-throw', 'test.reading', '2026-01-05', 1);
INSERT INTO chat_requests (app_id, user_id, reference, alias, kind, created_at) VALUES ('dreameater', 'u-throw', 'chat:old', 'test.reading', 'weekly', '$NOW');
INSERT INTO stored_images (id, app_id, user_id, r2_key, prompt, model, size, created_at, expires_at) VALUES
 ('img-scrub', 'scrubme', 'u-scrub', 'u-scrub/img-scrub.png', 'a scrub dream', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00'),
 ('img-expired', 'scrubme', 'u-scrub', 'u-scrub/img-expired.png', 'an expired dream', 'm', '1024x1024', '2026-01-01T00:00:00+00:00', '2026-01-08T00:00:00+00:00'),
 ('img-fresh', 'scrubme', 'u-scrub', 'u-scrub/img-fresh.png', 'a fresh dream', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00'),
 ('img-pixie-old', 'pixie', 'u-pixie', 'u-pixie/img-pixie-old.png', 'an old pixie edit', 'm', '1024x1024', '2026-01-01T00:00:00+00:00', '2026-01-08T00:00:00+00:00');
INSERT INTO apps (app_id, name, purge_expired_images) VALUES ('scrubme', 'Scrub Me', 1);
INSERT INTO stored_images (id, app_id, user_id, r2_key, prompt, model, size, created_at, expires_at) VALUES
 ('img-default-old', 'psywave', 'u-pixie', 'u-pixie/img-default-old.png', 'an old dream', 'm', '1024x1024', '2026-01-01T00:00:00+00:00', '2026-01-08T00:00:00+00:00');
INSERT INTO stored_images (id, app_id, user_id, r2_key, prompt, model, size, created_at, expires_at, is_public) VALUES
 ('img-hide', 'pixie', 'u-hide', 'u-hide/img-hide.png', 'a public edit', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00', 1),
 ('img-bulk-1', 'pixie', 'u-hide', 'u-hide/img-bulk-1.png', 'a public edit', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00', 1),
 ('img-bulk-2', 'pixie', 'u-hide', 'u-hide/img-bulk-2.png', 'a public edit', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00', 1),
 ('img-already-private', 'pixie', 'u-hide', 'u-hide/img-already-private.png', 'a private edit', 'm', '1024x1024', '$NOW', '2099-01-01T00:00:00+00:00', 0);
INSERT INTO image_reports (id, app_id, image_id, reporter_user_id, created_at) VALUES
 ('rep-expired', 'scrubme', 'img-expired', 'u-pixie', '$NOW'),
 ('rep-fresh', 'scrubme', 'img-fresh', 'u-pixie', '$NOW');
INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality, image_count, total_tokens, input_tokens, output_tokens, text_tokens, image_tokens, r2_keys, response_time_ms, error, created_at) VALUES
 ('ur-scrub', 'scrubme', 'u-scrub', 'generation', 'gemini', 'm', 'a scrub dream', '1024x1024', 'low', 1, 0, 0, 0, 0, 0, '["u-scrub/img-scrub.png"]', 1, 'Gemini API error: echoed a scrub dream', '$NOW');
EOF
if ! sql_file "$SEED"; then
  echo "FAIL  seeding did not apply (see $LOG)"
  tail -20 "$LOG"
  exit 1
fi
rm -f "$SEED"
echo "PASS  seeded tenants, users, the test aliases and rows to delete"

for object in u-scrub/img-expired u-scrub/img-fresh u-pixie/img-pixie-old u-pixie/img-default-old u-hide/img-hide u-hide/img-bulk-1 u-hide/img-bulk-2 u-hide/img-already-private; do
  printf 'png' > "$STATE/retention.png"
  wrangler_local r2 object put "$BUCKET/$object.png" --file "$STATE/retention.png" --local --content-type image/png >/dev/null 2>>"$LOG"
done

echo "== starting wrangler dev --local with mock providers"
if ! prepare_local_identity; then
  echo "FAIL  could not mint the throwaway identity key and tokens"
  exit 1
fi
. "$ROOT/scripts/test-local-play.sh"
if ! prepare_local_google; then
  echo "FAIL  could not make the throwaway Google service account"
  exit 1
fi
$WRANGLER dev --local --test-scheduled --config "$CONFIG" --config "$IDENTITY_CONFIG" --config "$LEDGER_CONFIG" --persist-to "$STATE" --port "$PORT" >>"$LOG" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 240); do
  if curl -s -o /dev/null "$BASE/docs"; then
    break
  fi
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "FAIL  wrangler dev exited early"
    tail -30 "$LOG"
    exit 1
  fi
  sleep 1
done
if ! curl -s -o /dev/null "$BASE/docs"; then
  echo "FAIL  server did not become ready"
  tail -30 "$LOG"
  exit 1
fi
echo "PASS  server is up"

echo "== image retention"
image_status() {
  curl -s -o /dev/null -w '%{http_code}' "$BASE/r2/$1"
}
check "the expired image is served before the purge" 200 "$(image_status u-scrub/img-expired.png)"
HEADERS="$(curl -s -D - -o /dev/null "$BASE/r2/u-scrub/img-fresh.png" | tr -d '\r')"
check "the image route answers with its content type" 1 "$(echo "$HEADERS" | grep -ic '^content-type: image/png')"
check "the image route answers with its caching header" 1 "$(echo "$HEADERS" | grep -ic '^cache-control: public, max-age=86400')"
curl -s -o /dev/null "$BASE/__scheduled?cron=*/30+*+*+*+*"
check "the purge deleted the expired image row" 0 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE id = 'img-expired'")"
check "the purge deleted the expired image's R2 object" 404 "$(image_status u-scrub/img-expired.png)"
check "the purge deleted the reports filed against the expired image" 0 "$(sql_value "SELECT COUNT(*) FROM image_reports WHERE image_id = 'img-expired'")"
check "the purge kept the image that has not expired" 1 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE id = 'img-fresh'")"
check "the purge kept the fresh image's R2 object" 200 "$(image_status u-scrub/img-fresh.png)"
check "the purge kept the fresh image's reports" 1 "$(sql_value "SELECT COUNT(*) FROM image_reports WHERE image_id = 'img-fresh'")"
check "the purge kept the expired image of pixie, which has not opted in" 1 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE id = 'img-pixie-old'")"
check "the purge kept pixie's R2 object" 200 "$(image_status u-pixie/img-pixie-old.png)"
check "only Tailscode and the tenant the test opted in have purge_expired_images set" "scrubme tailscode" "$(sql_value "SELECT GROUP_CONCAT(app_id, ' ') FROM (SELECT app_id FROM apps WHERE purge_expired_images = 1 ORDER BY app_id)")"
check "the purge kept the expired image of a tenant that has not opted in" 1 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE id = 'img-default-old'")"
check "the purge kept that tenant's R2 object" 200 "$(image_status u-pixie/img-default-old.png)"
check "the scrubbed tenant's other images are untouched by the purge" 2 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE app_id = 'scrubme'")"

echo "== hiding an image retires its URL"
call PUT /v1/images/img-hide/visibility key_hide '{"is_public":false}' pixie
check "hiding a public image answers 200" 200 "$STATUS"
HIDDEN_KEY="$(sql_value "SELECT r2_key FROM stored_images WHERE id = 'img-hide'")"
HIDDEN_MOVED=no
[[ "$HIDDEN_KEY" == u-hide/*.png && "$HIDDEN_KEY" != u-hide/img-hide.png ]] && HIDDEN_MOVED=yes
check "the hidden image moved to a fresh key under its owner" yes "$HIDDEN_MOVED"
check "the hidden image's old URL answers 404" 404 "$(image_status u-hide/img-hide.png)"
check "the hidden image is served at its new key" 200 "$(image_status "$HIDDEN_KEY")"
check "the answer carries the new URL" "https://api.midgarcorp.cc/v1/intelligence/r2/$HIDDEN_KEY" "$(json_get url)"
call PUT /v1/images/img-hide/visibility key_hide '{"is_public":false}' pixie
check "hiding an already hidden image keeps its key" "$HIDDEN_KEY" "$(sql_value "SELECT r2_key FROM stored_images WHERE id = 'img-hide'")"
call PUT /v1/images/img-hide/visibility key_hide '{"is_public":true}' pixie
check "showing it again keeps the new key" "$HIDDEN_KEY" "$(sql_value "SELECT r2_key FROM stored_images WHERE id = 'img-hide'")"
call PUT /v1/images/visibility key_hide '{"is_public":false}' pixie
check "hiding everything answers 200" 200 "$STATUS"
check "hiding everything retires the keys of the three public images" 3 "$(json_get keys_retired)"
check "hiding everything leaves nothing pending" 0 "$(json_get keys_pending)"
check "a bulk-hidden image's old URL answers 404" 404 "$(image_status u-hide/img-bulk-1.png)"
check "the other bulk-hidden image's old URL answers 404" 404 "$(image_status u-hide/img-bulk-2.png)"
check "an image that was private already keeps its key and URL" 200 "$(image_status u-hide/img-already-private.png)"
check "every bulk-hidden image is still served at its new key" 200 "$(image_status "$(sql_value "SELECT r2_key FROM stored_images WHERE id = 'img-bulk-1'")")"

echo "== api key hashing"
call GET /v1/credits/balance key_free
check "a key stored as a legacy hash authenticates" 200 "$STATUS"
call GET /v1/credits/balance key_free
check "the same key authenticates again" 200 "$STATUS"
call GET /v1/credits/balance "$(key_hash key_free)"
check "the stored hash is never a credential" 401 "$STATUS"
call GET /v1/credits/balance hashed:u-free
check "a placeholder left over from before migration 028 is never a credential" 401 "$STATUS"
call GET /v1/credits/balance key_unknown
check "an unknown key is rejected" 401 "$STATUS"
curl -s -o /dev/null "$BASE/__scheduled?cron=*/30+*+*+*+*"
check "the scheduled prune deleted the key never used and created long ago" 0 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash = 'prune-never-used-old'")"
check "the scheduled prune deleted the key last used long ago" 0 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash = 'prune-last-used-old'")"
check "the scheduled prune kept the old key used recently" 1 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash = 'prune-created-old-used-now'")"
check "the scheduled prune kept the key created recently" 1 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash = 'prune-created-now'")"
check "the scheduled prune left the user and the balance alone" "u-pixie 100" "$(sql_value "SELECT u.id || ' ' || c.balance FROM users u JOIN user_credits c ON c.user_id = u.id WHERE u.id = 'u-pixie'")"
STATUS=$(curl -s -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/identity/anonymous" -H "X-App-ID: dreameater" -H "Content-Type: application/json" --data '{"unverified":true,"device_id":"local-device-1"}')
check "anonymous registration succeeds" 200 "$STATUS"
NEW_KEY="$(json_get api_key)"
NEW_ID="$(json_get user_id)"
check "the users table has no plaintext key column" 0 "$(sql_value "SELECT COUNT(*) FROM pragma_table_info('users') WHERE name = 'api_key'")"
check "a new user stores the key hash" "$(key_hash "$NEW_KEY")" "$(sql_value "SELECT api_key_hash FROM users WHERE id = '$NEW_ID'")"
call GET /v1/credits/balance "$NEW_KEY"
check "a new user's key authenticates" 200 "$STATUS"
register_local_device() {
  curl -s -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/identity/anonymous" -H "X-App-ID: dreameater" -H "Content-Type: application/json" --data '{"unverified":true,"device_id":"local-device-1"}'
}
STATUS=$(register_local_device)
SECOND_KEY="$(json_get api_key)"
check "a second login for the same account returns a key" 200 "$STATUS"
STATUS=$(register_local_device)
THIRD_KEY="$(json_get api_key)"
for key in "$NEW_KEY" "$SECOND_KEY" "$THIRD_KEY"; do
  call GET /v1/credits/balance "$key"
  check "every login's key authenticates" 200 "$STATUS"
done
check "the three logins hold three different keys" 3 "$(printf '%s\n' "$NEW_KEY" "$SECOND_KEY" "$THIRD_KEY" | sort -u | wc -l | tr -d ' ')"
check "extra logins add key rows and never replace the account's first key" 2 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE user_id = '$NEW_ID'")"
check "the key table stores the hash of the second key" 1 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash = '$(key_hash "$SECOND_KEY")'")"
check "no plaintext key is stored in the key table" 0 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE key_hash IN ('$SECOND_KEY', '$THIRD_KEY')")"
check "using a key stamps last_used_at" 2 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE user_id = '$NEW_ID' AND last_used_at IS NOT NULL")"
call DELETE /v1/identity "$SECOND_KEY"
check "deleting the account with one key succeeds" 200 "$STATUS"
check "account deletion removed every key row" 0 "$(sql_value "SELECT COUNT(*) FROM api_keys WHERE user_id = '$NEW_ID'")"
check "account deletion removed the user row" 0 "$(sql_value "SELECT COUNT(*) FROM users WHERE id = '$NEW_ID'")"
for key in "$NEW_KEY" "$SECOND_KEY" "$THIRD_KEY"; do
  call GET /v1/credits/balance "$key"
  check "no key of the deleted account authenticates" 401 "$STATUS"
done
check "account deletion remembers the device and nothing that names it" "1 0" "$(sql_value "SELECT deletions || ' ' || COUNT(*) FILTER (WHERE device_hash LIKE '%local-device%') FROM returning_devices WHERE app_id = 'dreameater'")"
STATUS=$(register_local_device)
RETURNING_KEY="$(json_get api_key)"
RETURNING_ID="$(json_get user_id)"
check "a device that deleted its account can sign up again" 200 "$STATUS"
check "the returning device gets a new account" 1 "$(sql_value "SELECT COUNT(*) FROM users WHERE id = '$RETURNING_ID' AND id != '$NEW_ID'")"
check "the returning device's account starts without the welcome bonus" "0 0" "$(sql_value "SELECT c.balance || ' ' || (SELECT COUNT(*) FROM credit_transactions t WHERE t.user_id = c.user_id) FROM user_credits c WHERE c.user_id = '$RETURNING_ID'")"
check "the returning device's runway has already ended" "1970-01-01T00:00:00+00:00" "$(sql_value "SELECT started_at FROM runways WHERE user_id = '$RETURNING_ID'")"
STATUS=$(curl -s -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/identity/anonymous" -H "X-App-ID: dreameater" -H "Content-Type: application/json" --data '{"unverified":true,"device_id":"local-device-fresh"}')
FRESH_KEY="$(json_get api_key)"
FRESH_ID="$(json_get user_id)"
check "a device that never deleted an account still gets the welcome bonus and no runway yet" "$(sql_value "SELECT new_user_free_credits FROM apps WHERE app_id = 'dreameater'") 0" "$(sql_value "SELECT c.balance || ' ' || (SELECT COUNT(*) FROM runways r WHERE r.user_id = c.user_id) FROM user_credits c WHERE c.user_id = '$FRESH_ID'")"
call DELETE /v1/identity "$RETURNING_KEY"
check "the returning device can delete its account again" 200 "$STATUS"
check "a second deletion counts on the same remembered device" 2 "$(sql_value "SELECT MAX(deletions) FROM returning_devices WHERE app_id = 'dreameater'")"
call DELETE /v1/identity "$FRESH_KEY"
check "the fresh device can delete its account" 200 "$STATUS"

echo "== tenant spellings and the Midgar token"
call_with_token() {
  local path="$1" key="$2" token="$3" app="${4:-dreameater}"
  STATUS=$(curl -s -o "$BODY" -w '%{http_code}' "$BASE$path" -H "X-App-ID: $app" -H "Authorization: Bearer $key" -H "X-Midgar-Token: $token")
}
log_mark() {
  wc -l < "$LOG" | tr -d ' '
}
log_since_has() {
  local mark="$1" pattern="$2"
  for _ in $(seq 1 24); do
    if tail -n +"$((mark + 1))" "$LOG" | grep -q -- "$pattern"; then
      echo yes
      return
    fi
    sleep 0.25
  done
  echo no
}
check_token_outcome() {
  local label="$1" token_name="$2" app="$3" expected_log="$4" token mark
  token="$(minted_token "$token_name")"
  mark="$(log_mark)"
  call_with_token /v1/credits/balance key_free "$token" "$app"
  check "$label: the request still succeeds on its API key" 200 "$STATUS"
  check "$label: the balance is the API key's own" 5 "$(json_get balance)"
  check "$label: logged as '$expected_log'" yes "$(log_since_has "$mark" "$expected_log")"
}
check_token_outcome "a valid token" valid dreameater "midgar_token recognised app=dreameater tier=app_attest id=0194f3a2"
check_token_outcome "a valid token with the registry slug as X-App-ID" valid dream-eater "midgar_token recognised app=dreameater tier=app_attest id=0194f3a2"
check_token_outcome "a development tier token" development dreameater "midgar_token recognised app=dreameater tier=development id=0194f3a2"
check_token_outcome "an expired token" expired dreameater "midgar_token ignored app=dreameater reason=expired"
check_token_outcome "a token with a forged payload" tampered dreameater "midgar_token ignored app=dreameater reason=bad_signature"
check_token_outcome "a token signed by another key under the published kid" other_key dreameater "midgar_token ignored app=dreameater reason=bad_signature"
check_token_outcome "a token naming a key identity does not publish" unknown_kid dreameater "midgar_token ignored app=dreameater reason=unknown_key"
check_token_outcome "a token issued to another app" wrong_app dreameater "midgar_token ignored app=dreameater reason=wrong_app"
check_token_outcome "a token from another issuer" wrong_issuer dreameater "midgar_token ignored app=dreameater reason=invalid_claims"
MARK="$(log_mark)"
call_with_token /v1/credits/balance key_free "not-a-token"
check "garbage in the token header does not fail the request" 200 "$STATUS"
check "garbage in the token header is logged as malformed" yes "$(log_since_has "$MARK" "midgar_token ignored app=dreameater reason=malformed")"
MARK="$(log_mark)"
call GET /v1/credits/balance key_free
check "a request without a token is unchanged" 200 "$STATUS"
sleep 1
check "a request without a token never touches the token path" no "$(tail -n +"$((MARK + 1))" "$LOG" | grep -q midgar_token && echo yes || echo no)"
VALID_TOKEN="$(minted_token valid)"
call GET /v1/credits/balance "$VALID_TOKEN"
check "a token alone in the bearer slot is not a credential" 401 "$STATUS"
call_with_token /v1/credits/balance key_unknown "$VALID_TOKEN"
check "a valid token does not rescue an invalid API key" 401 "$STATUS"
call GET /v1/credits/balance key_pixie "" pixiepocket
check "the registry slug of Pixie resolves to its stored tenant" 200 "$STATUS"
check "the registry slug of Pixie reads the same balance as its own id" 100 "$(json_get balance)"
call GET /v1/credits/balance key_free "" dream-eater
check "the registry slug reaches the same user as the stored id" 5 "$(json_get balance)"
call GET /v1/credits/balance key_pixie "" dream-eater
check "a user is still only reachable in its own tenant" 401 "$STATUS"
STATUS=$(curl -s -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/identity/anonymous" -H "X-App-ID: dream-eater" -H "Content-Type: application/json" --data '{"unverified":true,"device_id":"local-device-slug"}')
check "anonymous registration with the registry slug succeeds" 200 "$STATUS"
SLUG_KEY="$(json_get api_key)"
SLUG_ID="$(json_get user_id)"
check "a user registered under the slug is stored under the mako id" dreameater "$(sql_value "SELECT app_id FROM users WHERE id = '$SLUG_ID'")"
check "its welcome credits are stored under the mako id" 1 "$(sql_value "SELECT COUNT(*) FROM user_credits WHERE user_id = '$SLUG_ID' AND app_id = 'dreameater'")"
check "nothing is stored under the slug" 0 "$(sql_value "SELECT (SELECT COUNT(*) FROM users WHERE app_id = 'dream-eater') + (SELECT COUNT(*) FROM user_credits WHERE app_id = 'dream-eater') + (SELECT COUNT(*) FROM credit_transactions WHERE app_id = 'dream-eater')")"
call GET /v1/credits/balance "$SLUG_KEY" "" dreameater
check "that user authenticates under the mako id too" 200 "$STATUS"
call DELETE /v1/identity "$SLUG_KEY" "" dream-eater
check "the slug user can delete itself" 200 "$STATUS"

echo "== balance"
call GET /v1/credits/balance key_free
check "balance 200" 200 "$STATUS"
check "balance shows 5 credits" 5 "$(json_get balance)"
check "weekly bucket for the test alias: limit" 2 "$(json_get weekly/test.reading/limit)"
WEEKLY_OUT="$(mktemp -t mako-local-weekly.XXXXXX)"
python3 -I - "$BODY" <<'PY' > "$WEEKLY_OUT"
import json, sys
body = json.load(open(sys.argv[1]))
bucket = body.get("weekly", {}).get("test.reading", {})
print(bucket.get("limit"), bucket.get("remaining"), bucket.get("resets_at", "")[-10:])
PY
check "weekly bucket is full and resets at midnight UTC" "2 2 T00:00:00Z" "$(cat "$WEEKLY_OUT")"
call GET /v1/credits/balance key_pixie "" pixie
check "other tenants have no weekly field" "no" "$(has_key weekly)"
check "a per-edit tenant's balance reads its edits, tiers and an unstarted runway" "100 4 standard:1,max:5 available 5" "$(python3 -I -c '
import json, sys
d = json.load(open(sys.argv[1])); e = d["edits"]
print(d["balance"], e["balance_edits"], ",".join(t["tier"] + ":" + str(t["edits"]) for t in e["tiers"]), e["runway"]["state"], e["runway"]["today_remaining"])
' "$BODY")"

echo "== legacy chat (no alias)"
call POST /v1/run/chat.completion key_free '{"messages":[{"role":"user","content":"I dreamed of a pier"}],"response_json":true}'
check "legacy chat 200" 200 "$STATUS"
check "legacy chat charges a flat 1 credit" 1 "$(json_get credits_charged)"
check "legacy chat has no alias fields" "no" "$(has_key alias)"
check "legacy balance dropped by 1" 4 "$(balance_of key_free)"

echo "== alias chat"
READING='{"alias":"test.reading","input":"{\"dream\":\"a pier\"}","idempotency_key":"k1","language":"Finnish"}'
call POST /v1/run/chat.completion key_free "$READING"
check "alias call 200" 200 "$STATUS"
check "weekly bucket makes it free" 0 "$(json_get credits_charged)"
check "free_remaining counts down" 1 "$(json_get free_remaining)"
check "alias echoed" test.reading "$(json_get alias)"
check "version echoed" 7 "$(json_get version)"
check "content satisfies the schema" '{"essence":"mock"}' "$(json_get content)"
check "alias call left the balance alone" 4 "$(balance_of key_free)"

call POST /v1/run/chat.completion key_free "$READING"
check "same idempotency key answers again" 200 "$STATUS"
check "a repeated key is not counted against the bucket" 1 "$(json_get free_remaining)"
check "a repeated key is not charged" 0 "$(json_get credits_charged)"

call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"{}","idempotency_key":"k2"}'
check "second reading uses the last free one" 0 "$(json_get free_remaining)"
call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"{}","idempotency_key":"k3"}'
check "third reading is charged the flat price" 1 "$(json_get credits_charged)"
check "bucket stays empty" 0 "$(json_get free_remaining)"
check "balance paid for the third reading" 3 "$(balance_of key_free)"
call GET /v1/credits/balance key_free
check "balance endpoint shows the empty bucket" 0 "$(json_get weekly/test.reading/remaining)"

call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"MOCK_TRUNCATE","idempotency_key":"k4"}'
check "a truncated reply is 422" 422 "$STATUS"
check "truncation has its own error code" truncated "$(json_get error/code)"
check "a truncated reply is not charged" 3 "$(balance_of key_free)"

call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"{}","idempotency_key":"k5","retry_of":"k3"}'
check "a retry of a charged request is free" 0 "$(json_get credits_charged)"
check "the retry did not touch the balance" 3 "$(balance_of key_free)"
call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"{}","idempotency_key":"k6","retry_of":"k3"}'
check "a request is retried for free only once" 1 "$(json_get credits_charged)"

call POST /v1/run/chat.completion key_free '{"alias":"missing.alias","input":"{}","idempotency_key":"k7"}'
check "an unknown alias is 400" 400 "$STATUS"
call POST /v1/run/chat.completion key_free '{"alias":"test.reading","input":"{}"}'
check "an alias call without an idempotency key is 400" 400 "$STATUS"
call POST /v1/run/chat.completion key_broke '{"alias":"test.followup","input":"hi","idempotency_key":"b1"}'
check "a broke user is refused an alias call before the provider" 402 "$STATUS"

call POST /v1/run/chat.completion key_free '{"alias":"test.followup","input":"and then?","messages":[{"role":"user","content":"q"},{"role":"assistant","content":"a"}],"idempotency_key":"f1"}'
check "follow-up with prior turns" 200 "$STATUS"
check "follow-up without a bucket costs the flat price" 1 "$(json_get credits_charged)"
check "no bucket means null free_remaining" null "$(json_get free_remaining)"

call POST /v1/run/chat.completion key_premium "$READING"
check "a user without a Midgar ID is not premium, even with a fresh cached answer" 1 "$(json_get free_remaining)"
check "so the reading takes a free one from the bucket" 0 "$(json_get credits_charged)"

echo "== art"
sql_json "UPDATE user_credits SET balance = 5 WHERE user_id = 'u-free'" >/dev/null
call POST /v1/images/generations key_free '{"prompt":"a quiet pier at night","n":1}'
check "legacy image 200" 200 "$STATUS"
check "legacy image is returned as base64" yes "$(python3 -I -c 'import json;d=json.load(open("'"$BODY"'"));print("yes" if d["data"][0].get("b64_json") and not d["data"][0].get("url") else "no")')"
check "legacy art stays free" 5 "$(balance_of key_free)"
check "the tenant stored no image rows" 0 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE app_id = 'dreameater'")"
check "the tenant stored no prompt text" 0 "$(sql_value "SELECT COUNT(*) FROM usage_records WHERE app_id = 'dreameater' AND prompt != '' AND id != 'ur-throw'")"

call POST /v1/images/generations key_broke '{"style":"ink","scene":"A pier into a dark lake","idempotency_key":"a0"}'
check "a zero-balance user is refused art" 402 "$STATUS"
call POST /v1/images/generations key_free '{"style":"ink","scene":"A pier into a dark lake","mood":"calm","idempotency_key":"a1"}'
check "styled art 200" 200 "$STATUS"
check "styled art charges art_credits" 1 "$(json_get credits_charged)"
check "styled art returns base64" yes "$(python3 -I -c 'import json;d=json.load(open("'"$BODY"'"));print("yes" if d["data"][0].get("b64_json") else "no")')"
check "balance dropped by the art price" 4 "$(balance_of key_free)"
call POST /v1/images/generations key_free '{"style":"ink","scene":"A pier into a dark lake","mood":"calm","idempotency_key":"a1"}'
check "an idempotent art repeat is free" 0 "$(json_get credits_charged)"
check "an art repeat leaves the balance alone" 4 "$(balance_of key_free)"
call POST /v1/images/generations key_free '{"style":"nope","scene":"x","idempotency_key":"a2"}'
check "unknown style is 400" 400 "$STATUS"
call POST /v1/images/generations key_free '{"style":"ink","scene":"","idempotency_key":"a3"}'
check "empty scene is 400" 400 "$STATUS"
call POST /v1/images/generations key_free "{\"style\":\"ink\",\"scene\":\"$(python3 -I -c 'print("x"*401)')\",\"idempotency_key\":\"a4\"}"
check "a 401 character scene is 400" 400 "$STATUS"
call POST /v1/images/generations key_free '{"style":"ink","scene":"x","n":3,"idempotency_key":"a5"}'
check "n above 2 is 400" 400 "$STATUS"
call POST /v1/images/generations key_free '{"style":"ink","scene":"MOCK_NO_IMAGE","idempotency_key":"a6"}'
check "a provider that makes no image answers 422" 422 "$STATUS"
check "a failed art request is not charged" 4 "$(balance_of key_free)"
call POST /v1/images/generations key_premium '{"style":"gilded","scene":"A key in a door","n":2,"idempotency_key":"p1"}'
check "art for a user without a Midgar ID is paid, and an empty balance is refused" 402 "$STATUS"
check "styled art stored no prompt" 0 "$(sql_value "SELECT COUNT(*) FROM usage_records WHERE app_id = 'dreameater' AND request_type = 'art' AND prompt != ''")"
check "art wrote usage rows" 1 "$(sql_value "SELECT CASE WHEN COUNT(*) >= 2 THEN 1 ELSE 0 END FROM usage_records WHERE app_id = 'dreameater' AND request_type = 'art'")"

call POST /v1/images/generations key_pixie '{"prompt":"a cat on a roof","n":1}' pixie
check "another tenant's image request 200" 200 "$STATUS"
check "another tenant still gets a stored image url" yes "$(python3 -I -c 'import json;d=json.load(open("'"$BODY"'"));print("yes" if d["data"][0].get("url") else "no")')"
check "a stored image url points at the public gateway" yes "$(python3 -I -c 'import json;d=json.load(open("'"$BODY"'"));print("yes" if d["data"][0]["url"].startswith("https://api.midgarcorp.cc/v1/intelligence/r2/u-pixie/") and d["data"][0]["url"].endswith(".png") else "no")')"
check "another tenant's image row is stored with its prompt" 1 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE app_id = 'pixie' AND prompt = 'a cat on a roof'")"
call GET /v1/images/user/u-pixie key_pixie "" pixie
check "the gallery lists the kept image under the public gateway url" "https://api.midgarcorp.cc/v1/intelligence/r2/u-pixie/img-pixie-old.png" "$(python3 -I -c 'import json;d=json.load(open("'"$BODY"'"));print(next((i["url"] for i in d["images"] if i["id"] == "img-pixie-old"), "MISSING"))')"
call POST /v1/images/generations key_pixie '{"prompt":"a cat","style":"ink","n":1}' pixie
check "a stray style field from a tenant without styles is ignored" 200 "$STATUS"

echo "== per-edit pricing"
check "the first edit started the runway" 1 "$(sql_value "SELECT COUNT(*) FROM runways WHERE app_id = 'pixie' AND user_id = 'u-pixie'")"
check "two runway edits cost no credits" 100 "$(balance_of key_pixie pixie)"
call GET /v1/credits/balance key_pixie "" pixie
check "the runway is active with three free edits left today" "active 3" "$(python3 -I -c 'import json,sys; r=json.load(open(sys.argv[1]))["edits"]["runway"]; print(r["state"], r["today_remaining"])' "$BODY")"
call POST /v1/images/generations key_pixie '{"prompt":"a lighthouse","model":"max","n":1}' pixie
check "a Max image costs five edits, more than the balance holds" 402 "$STATUS"
check "a refused Max image leaves today's runway alone" 2 "$(sql_value "SELECT used FROM edit_allowances WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'")"
for prompt in a b c; do
  call POST /v1/images/generations key_pixie "{\"prompt\":\"runway $prompt\",\"model\":\"gemini-3-pro-image\",\"n\":1}" pixie
done
check "a legacy Pro id is a standard edit the runway still covers" 100 "$(balance_of key_pixie pixie)"
call POST /v1/images/generations key_pixie '{"prompt":"one past the runway","n":1}' pixie
check "the sixth edit of the day is paid" 200 "$STATUS"
check "a paid edit costs credits_per_edit" 79 "$(balance_of key_pixie pixie)"
check "usage rows name the model that served" 1 "$(sql_value "SELECT CASE WHEN COUNT(*) >= 6 THEN 1 ELSE 0 END FROM usage_records WHERE app_id = 'pixie' AND model = 'mock'")"
check "the paid edit's ledger line names the tier" 1 "$(sql_value "SELECT COUNT(*) FROM credit_transactions WHERE user_id = 'u-pixie' AND type = 'spend' AND description = 'Generated 1 image(s), standard'")"

sql_value "UPDATE edit_allowances SET used = 4 WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'" >/dev/null
call POST /v1/images/generations key_pixie '{"prompt":"more than both hold","n":6}' pixie
check "a request the last free edit and the balance cannot cover together is refused" 402 "$STATUS"
check "and gives the free edit back" 4 "$(sql_value "SELECT used FROM edit_allowances WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'")"
call POST /v1/images/generations key_pixie '{"prompt":"one free, one paid","n":2}' pixie
check "the last free edit and the balance pay together" 200 "$STATUS"
SPLIT_KEPT="$(python3 -I -c 'import json,sys; print(len(json.load(open(sys.argv[1]))["data"]))' "$BODY")"
check "and credits pay only what the free edit does not" "$((79 - 21 * (SPLIT_KEPT - 1)))" "$(balance_of key_pixie pixie)"
sql_value "UPDATE user_credits SET balance = 79 WHERE app_id = 'pixie' AND user_id = 'u-pixie'" >/dev/null
sql_value "UPDATE edit_allowances SET used = 5 WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'" >/dev/null

echo "== image work that is watched"
watch() {
  local path="$1" body="$2"
  STATUS=$(curl -s -N -o "$BODY" -w '%{http_code} %{content_type}' -X POST "$BASE$path" -H "X-App-ID: pixie" \
    -H "Authorization: Bearer key_pixie" -H "Content-Type: application/json" -H "Accept: text/event-stream" --data "$body")
}
events() { grep '^event: ' "$BODY" | cut -c8- | tr '\n' ' ' | sed 's/ $//'; }
last_data() { grep '^data: ' "$BODY" | tail -1 | cut -c7- > "$BODY.last" && mv "$BODY.last" "$BODY"; }

watch /v1/images/generations '{"prompt":"a harbour at dawn","aspect_ratio":"9:16","n":1}'
check "a watched picture answers with an event stream" "200 text/event-stream; charset=utf-8" "$STATUS"
check "it says that it started, shows a sketch and ends with the picture" "started sketch completed" "$(events)"
last_data
check "the last event is the answer an unwatched request gets" yes "$(python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print("yes" if d["data"][0]["url"].startswith("https://api.midgarcorp.cc/v1/intelligence/r2/u-pixie/") else "no")' "$BODY")"
check "a watched picture costs what an unwatched one does" 58 "$(balance_of key_pixie pixie)"
check "and is kept in the gallery" 1 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE app_id = 'pixie' AND prompt = 'a harbour at dawn'")"
watch /v1/images/generations '{"prompt":"MOCK_NO_IMAGE","n":1}'
check "a watched picture the model declines ends with an error" error "$(events | awk '{print $NF}')"
last_data
check "which names the status it would have had" 422 "$(json_get status)"
check "and keeps the shape of every other error" no_image "$(json_get error/code)"
check "a declined picture costs nothing" 58 "$(balance_of key_pixie pixie)"
watch /v1/images/generations '{"prompt":"x","model":"max","n":1}'
last_data
check "a watched picture nobody can pay for ends with 402" 402 "$(json_get status)"
check "no lock is left behind" 0 "$(sql_value "SELECT COUNT(*) FROM user_locks WHERE user_id = 'u-pixie'")"
call POST /v1/images/generations key_pixie '{"prompt":"x","aspect_ratio":"7:5","n":1}' pixie
check "a shape no model makes is refused" 400 "$STATUS"
call GET /v1/images/models key_pixie "" pixie
check "the tiers are described for clients that draw their controls from it" "standard max" "$(python3 -I -c 'import json,sys; print(" ".join(m["id"] for m in json.load(open(sys.argv[1]))["models"]))' "$BODY")"
check "every tier has a shape" yes "$(python3 -I -c 'import json,sys; print("yes" if all(any(c["id"] == "shape" for c in m["controls"]) for m in json.load(open(sys.argv[1]))["models"]) else "no")' "$BODY")"
sizes_of() { python3 -I -c 'import json,sys; print(" ".join(m["id"] + ":" + ",".join("%s=%s" % (o["value"], o["price"]) for c in m["controls"] if c["id"] == "resolution" for o in c["options"]) for m in json.load(open(sys.argv[1]))["models"]))' "$BODY"; }
check "a client that does not say it quotes sizes is not offered them" "standard: max:" "$(sizes_of)"
call GET "/v1/images/models?sizes=1" key_pixie "" pixie
check "one that does gets them with what each costs, on the tier whose models have them" "standard:1K=1,2K=2,4K=4 max:" "$(sizes_of)"
sql_value "UPDATE edit_allowances SET used = 0 WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'" >/dev/null
call POST /v1/images/generations key_pixie '{"prompt":"a harbour in 2K","resolution":"2K","n":1}' pixie
check "a 2K picture is made" 200 "$STATUS"
check "for two edits" 16 "$(balance_of key_pixie pixie)"
check "none of them free ones" 0 "$(sql_value "SELECT used FROM edit_allowances WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'")"
check "and is kept as one" 2K "$(sql_value "SELECT size FROM stored_images WHERE app_id = 'pixie' AND prompt = 'a harbour in 2K'")"
sql_value "UPDATE user_credits SET balance = 83 WHERE app_id = 'pixie' AND user_id = 'u-pixie'" >/dev/null
call POST /v1/images/generations key_pixie '{"prompt":"x","resolution":"4K","n":1}' pixie
check "a 4K picture is not made for less than four edits" 402 "$STATUS"
sql_value "UPDATE user_credits SET balance = 84 WHERE app_id = 'pixie' AND user_id = 'u-pixie'" >/dev/null
call POST /v1/images/edits key_pixie '{"image":["data:image/png;base64,iVBORw0KGgo="],"prompt":"x","resolution":"4K","n":1}' pixie
check "and is for four" "200 0" "$STATUS $(balance_of key_pixie pixie)"
sql_value "UPDATE user_credits SET balance = 58 WHERE app_id = 'pixie' AND user_id = 'u-pixie'" >/dev/null
for refused in '"resolution":"3K"' '"resolution":"2K","model":"max"' '"resolution":"4K","n":2' '"resolution":"4K","background":"transparent"'; do
  call POST /v1/images/generations key_pixie "{\"prompt\":\"x\",$refused}" pixie
  check "a size that is not sold or would not come out is refused: $refused" 400 "$STATUS"
done
call POST /v1/images/edits key_pixie '{"image":["data:image/png;base64,iVBORw0KGgo="],"mask_region":"data:image/png;base64,iVBORw0KGgo=","prompt":"x","resolution":"2K","n":1}' pixie
check "and so is a painted region" 400 "$STATUS"
check "because it keeps the size of its photo" yes "$(json_get error/message | grep -q 'size of its photo' && echo yes || echo no)"
call POST /v1/images/generations key_free '{"prompt":"x","resolution":"2K","n":1}'
check "an app that prices by the model sells no sizes" 400 "$STATUS"
check "a refusal costs nothing and leaves no lock" "58 0" "$(balance_of key_pixie pixie) $(sql_value "SELECT COUNT(*) FROM user_locks WHERE user_id = 'u-pixie'")"
sql_value "UPDATE edit_allowances SET used = 5 WHERE app_id = 'pixie' AND user_id = 'u-pixie' AND bucket = 'runway'" >/dev/null
call GET /v1/images/models key_free
check "an app that prices by the model has no tiers to describe" "[]" "$(json_get models)"
call GET /v1/images/models key_nobody "" pixie
check "nobody unknown is told" 401 "$STATUS"

echo "== purchases from builds older than MidgarStore"
BEFORE=$(balance_of key_free)
for path in /v1/credits/purchase/validate /v1/credits/purchase/revenuecat/validate; do
  call POST "$path" key_free '{"pack_id":"small","purchase_token":"tx-1","product_id":"com.dreameater.credits.small","platform":"ios"}'
  check "an unsigned validate on $path is pending" 409 "$STATUS"
  check "with the code the apps retry on" credit_pending "$(json_get error/code)"
  check "and the text they show" yes "$(json_get error/message | grep -q 'credited shortly' && echo yes || echo no)"
  call POST "$path" key_free '{"pack_id":"small","purchase_token":"tx-1","product_id":"com.dreameater.credits.large","platform":"ios"}'
  check "a product that is not the pack is still refused on $path" 400 "$STATUS"
  call POST "$path" key_free '{"pack_id":"small","purchase_token":"","product_id":"com.dreameater.credits.small","platform":"ios"}'
  check "an empty purchase token is still refused on $path" 400 "$STATUS"
  call POST "$path" key_free '{"pack_id":"small","purchase_token":"tx-1","product_id":"com.dreameater.credits.small","platform":"web"}'
  check "an unknown platform is still refused on $path" 400 "$STATUS"
done
check "nothing was credited" "$BEFORE" "$(balance_of key_free)"
check "and no purchase row was written" 0 "$(sql_value "SELECT COUNT(*) FROM credit_purchases WHERE payment_id = 'tx-1'")"
STATUS=$(curl -s -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/revenuecat/webhook" --data '{}')
check "the RevenueCat webhook route is gone" 404 "$STATUS"

echo "== privacy page"
STATUS=$(curl -s -o "$BODY" -w '%{http_code}' "$BASE/privacy/dreameater")
check "dreameater privacy page moves to midgarcorp.cc (P3.08)" 301 "$STATUS"
LOCATION=$(curl -s -o /dev/null -w '%{redirect_url}' "$BASE/privacy/dreameater")
check "the redirect names the registry page" "https://midgarcorp.cc/legal/dream-eater/privacy/" "$LOCATION"

echo "== account deletion"
call DELETE /v1/identity key_throw
check "DELETE /v1/identity succeeds with usage history and a foreign key" 200 "$STATUS"
for table in usage_records paywall_events weekly_usage chat_requests user_credits; do
  check "no $table rows left for the deleted user" 0 "$(sql_value "SELECT COUNT(*) FROM $table WHERE user_id = 'u-throw'")"
done
check "the user row is gone" 0 "$(sql_value "SELECT COUNT(*) FROM users WHERE id = 'u-throw'")"
call GET /v1/credits/balance key_throw
check "the deleted key no longer authenticates" 401 "$STATUS"

echo "== scrub script"
printf 'png' > "$STATE/scrub.png"
wrangler_local r2 object put "$BUCKET/u-scrub/img-scrub.png" --file "$STATE/scrub.png" --local >/dev/null 2>>"$LOG"
export MAKO_WRANGLER_ARGS="--config $CONFIG --persist-to $STATE"
if bash scripts/scrub-tenant.sh scrubme --local >/dev/null 2>&1; then
  check "scrub refuses to run without --yes" refused ran
else
  check "scrub refuses to run without --yes" refused refused
fi
SCRUB_OUT=$(bash scripts/scrub-tenant.sh scrubme --yes --local 2>>"$LOG")
echo "$SCRUB_OUT" | sed 's/^/      /'
check "scrub removed the stored image rows" 0 "$(sql_value "SELECT COUNT(*) FROM stored_images WHERE app_id = 'scrubme'")"
check "scrub blanked the usage prompt and error" 0 "$(sql_value "SELECT COUNT(*) FROM usage_records WHERE app_id = 'scrubme' AND (prompt != '' OR error IS NOT NULL)")"
SECOND=$(bash scripts/scrub-tenant.sh scrubme --yes --local 2>>"$LOG")
check "scrub is safe to run again" 1 "$(echo "$SECOND" | grep -c 'after: stored_images=0 usage_records_with_prompt=0')"

echo "== smoke script against the local server"
sql_json "UPDATE user_credits SET balance = 10 WHERE user_id = 'u-free'" >/dev/null
SMOKE_OUT=$(MAKO_URL="$BASE" API_KEY=key_free APP_ID=dreameater ALIAS=test.reading bash scripts/smoke-dreameater.sh 2>&1)
SMOKE_STATUS=$?
echo "$SMOKE_OUT" | sed 's/^/      /'
STEPS=$((STEPS + 1))
if [ "$SMOKE_STATUS" -eq 0 ]; then
  echo "PASS  scripts/smoke-dreameater.sh passes against the mock-provider server"
else
  echo "FAIL  scripts/smoke-dreameater.sh"
  FAILURES=$((FAILURES + 1))
fi

. "$ROOT/scripts/test-local-verify.sh"
verify_with_linking_off
play_with_linking_off

. "$ROOT/scripts/test-local-wallet.sh"

echo
if [ "$FAILURES" -eq 0 ]; then
  echo "ALL $STEPS CHECKS PASSED"
else
  echo "$FAILURES OF $STEPS CHECKS FAILED (server log: $LOG)"
  exit 1
fi
