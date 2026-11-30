#!/usr/bin/env bash
# yob developer commands. Run from Git Bash (or any bash): ./scripts/dev.sh <command>
# Run ./scripts/dev.sh help for the list. Every command works from any directory.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

CONCURRENTLY="concurrently@10.0.7"
API_URL="http://127.0.0.1:8080"
WEB_URL="http://127.0.0.1:3000"

usage() {
  cat <<'EOF'
yob developer commands

Usage: ./scripts/dev.sh <command> [args]     (Git Bash)
       ./scripts/dev.ps1 <command> [args]    (PowerShell)

First time
  setup            Check tools, create .env (random DB password), install frontend packages
  ollama           Check the Ollama app is running and pull the models yob uses

Full stack in Docker
  up               Build and start everything, wait until healthy, print URLs
  down             Stop everything (database data is kept)
  status           Show containers and API health
  logs [service]   Follow logs (services: api, worker, frontend, db, redis)

Local development (hot reload for the web app)
  dev              Run db and redis in Docker; run the API, worker and web app
                   locally in this terminal. Ctrl+C stops all three.
                   After Rust changes, Ctrl+C and run it again.
  stop             Stop local API, worker and web processes left running
                   (for example after closing the terminal during dev)

Code
  typegen          Regenerate frontend/src/api/schema.ts from the running API
  check            Format check, clippy, frontend lint, TypeScript check
  fmt              Format the Rust code
  parse-resume <file>
                   Show what the resume parser makes of a PDF, DOCX or text
                   file: cleaned text, links found, the parsed profile and
                   what it couldn't place. Add --raw for the text before cleanup.

Data
  psql             Open a Postgres shell
  redis            Open a Redis shell
  discover [file]  Show company discovery progress; with a file of job-board
                   links (one per line), queue them to be checked and added
  coverage         How many US employers we read directly, and which hiring
                   platforms their career sites run on (what to support next)
  reset-password   Set a new password for the login account (logs out every session)
  reset-db         Delete ALL database and volume data (asks first)
EOF
}

# --- helpers ---------------------------------------------------------------

if [ -t 1 ]; then BOLD=$'\e[1m'; RED=$'\e[31m'; GREEN=$'\e[32m'; RESET=$'\e[0m'
else BOLD=""; RED=""; GREEN=""; RESET=""; fi

say()  { echo "${BOLD}==>${RESET} $*"; }
ok()   { echo "${GREEN}$*${RESET}"; }
fail() { echo "${RED}error:${RESET} $*" >&2; exit 1; }

need() {
  command -v "$1" >/dev/null 2>&1 || fail "$1 is not installed or not on PATH. $2"
}

need_env() {
  [ -f .env ] || fail ".env is missing. Run ./scripts/dev.sh setup first."
  ensure_profile_key
}

# Adds a random PROFILE_ENCRYPTION_KEY to .env when it has none (setups from
# before the profile feature). Never replaces an existing key: answers saved
# with it couldn't be read with a new one.
ensure_profile_key() {
  grep -qE '^PROFILE_ENCRYPTION_KEY=[0-9a-fA-F]{64}[[:space:]]*$' .env && return
  local key
  key=$(node -e 'console.log(require("crypto").randomBytes(32).toString("hex"))')
  if grep -q '^PROFILE_ENCRYPTION_KEY=' .env; then
    grep -qE '^PROFILE_ENCRYPTION_KEY=[[:space:]]*$' .env \
      || fail "PROFILE_ENCRYPTION_KEY in .env isn't 64 hex characters. Fix it by hand (don't replace a key you've already used)."
    sed -i "s/^PROFILE_ENCRYPTION_KEY=.*/PROFILE_ENCRYPTION_KEY=$key/" .env
  else
    printf '\n# Encrypts equal-employment answers. Keep it.\nPROFILE_ENCRYPTION_KEY=%s\n' "$key" >> .env
  fi
  say "Added a random PROFILE_ENCRYPTION_KEY to .env"
}

# Prints the API's /health body, or fails quietly if it isn't reachable.
api_health() {
  curl -fsS --max-time 3 "$API_URL/health" 2>/dev/null
}

# Interactive docker exec needs winpty in the standalone Git Bash window
# (mintty). VS Code's terminal doesn't.
docker_tty() {
  if [ "${TERM_PROGRAM:-}" = "mintty" ] && command -v winpty >/dev/null 2>&1; then
    winpty docker "$@"
  else
    docker "$@"
  fi
}

# --- commands --------------------------------------------------------------

cmd_setup() {
  need docker "Install Docker Desktop."
  need cargo  "Install Rust: winget install Rustlang.Rustup"
  need node   "Install Node.js 24."
  need npm    "Install Node.js 24."
  docker info >/dev/null 2>&1 || fail "Docker isn't running. Start Docker Desktop."

  if [ -f .env ]; then
    say ".env already exists, leaving it alone"
  else
    local pw
    pw=$(node -e 'console.log(require("crypto").randomBytes(18).toString("base64url"))')
    sed "s/change-me/$pw/g" .env.example > .env
    say "Created .env with a random database password"
    ensure_profile_key
  fi

  say "Installing frontend packages"
  (cd frontend && npm ci)
  if ! ollama_up; then
    echo "Note: Ollama isn't running. The job feed works without it; the profile,"
    echo "matching and document features need it. Install it (winget install Ollama.Ollama),"
    echo "start it, then run ./scripts/dev.sh ollama"
  fi
  ok "Setup done. Next: ./scripts/dev.sh up  (or ./scripts/dev.sh dev)"
}

# Keep in step with backend/crates/core/src/ollama.rs.
OLLAMA_URL_LOCAL="http://127.0.0.1:11434"
OLLAMA_MODELS="qwen3-embedding:4b qwen3:8b"

ollama_up() { curl -fsS -m 3 "$OLLAMA_URL_LOCAL/api/tags" >/dev/null 2>&1; }

cmd_ollama() {
  need curl "curl comes with Git Bash."
  ollama_up || fail "Ollama isn't answering at $OLLAMA_URL_LOCAL. Install it (winget install Ollama.Ollama) and start the Ollama app."
  need ollama "The Ollama app is running but its 'ollama' command isn't on PATH. Open a new terminal."
  local tags model
  tags=$(curl -fsS -m 5 "$OLLAMA_URL_LOCAL/api/tags")
  for model in $OLLAMA_MODELS; do
    if grep -q "\"name\":\"$model\"" <<<"$tags"; then
      ok "$model is ready"
    else
      say "Pulling $model (several GB, one time)"
      ollama pull "$model"
    fi
  done
  ok "Ollama is ready"
}

cmd_up() {
  need_env
  say "Building and starting all services"
  docker compose up -d --build --wait --remove-orphans
  cmd_status
  echo
  ok "Web app:  $WEB_URL"
  ok "API:      $API_URL/health"
  ok "OpenAPI:  $API_URL/openapi.json"
}

cmd_down() {
  docker compose down
}

cmd_status() {
  docker compose ps --format 'table {{.Service}}\t{{.Status}}\t{{.Ports}}'
  echo
  if body=$(api_health); then
    ok "API health: $body"
  else
    echo "API health: not reachable at $API_URL"
  fi
}

cmd_logs() {
  docker compose logs -f --tail 100 "$@"
}

# Stops processes left over from `dev`: anything run from backend\target, the
# Next dev server for frontend\, and the npm and cargo processes that started them.
# Ctrl+C normally stops them, but a closed terminal or crash can leave them
# holding ports 8080 and 3000.
stop_local() {
  command -v cygpath >/dev/null 2>&1 || return 0   # Windows (Git Bash) only
  local root
  root=$(cygpath -w "$PWD")
  YOB_ROOT="$root" powershell.exe -NoProfile -Command '
    $root = $env:YOB_ROOT
    Get-CimInstance Win32_Process | Where-Object {
      ($_.ExecutablePath -and $_.ExecutablePath.StartsWith("$root\backend\target\", "OrdinalIgnoreCase")) -or
      ($_.Name -eq "node.exe" -and ($_.CommandLine -like "*$root\frontend\*" -or $_.CommandLine -like "*--prefix frontend run dev*")) -or
      ($_.Name -eq "cargo.exe" -and $_.CommandLine -like "*--manifest-path backend/Cargo.toml*")
    } | ForEach-Object {
      Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
      "stopped leftover $($_.Name) (pid $($_.ProcessId))"
    }'
}

cmd_dev() {
  need_env
  need cargo "Install Rust: winget install Rustlang.Rustup"
  need npm   "Install Node.js 24."

  stop_local
  # Clean up on any exit: Ctrl+C, closing the terminal, or a crash.
  trap stop_local EXIT
  trap 'exit 130' INT TERM HUP

  say "Stopping the Docker api, worker and frontend containers (they hold ports 8080 and 3000)"
  docker compose stop api worker frontend

  say "Starting db and redis"
  docker compose up -d --wait db redis

  # Build once up front so the two cargo runs below don't wait on each other.
  say "Building the API and worker"
  cargo build --manifest-path backend/Cargo.toml --bin api --bin worker

  say "Starting api, worker and frontend (Ctrl+C stops all three)"
  # Run from the repo root so the binaries find .env. concurrently stops the
  # whole process tree on Ctrl+C, which plain background jobs don't on Windows.
  npx --yes "$CONCURRENTLY" \
    --names api,worker,frontend \
    --prefix-colors blue,magenta,green \
    --kill-others-on-fail \
    "cargo run --manifest-path backend/Cargo.toml --bin api" \
    "cargo run --manifest-path backend/Cargo.toml --bin worker" \
    "npm --prefix frontend run dev" &
  # Wait in the background so bash can react to signals and run the cleanup;
  # a foreground command would delay the traps until it exited by itself.
  wait $!
}

cmd_typegen() {
  api_health >/dev/null || fail "The API isn't running at $API_URL. Start it with ./scripts/dev.sh up or ./scripts/dev.sh dev, then try again."
  (cd frontend && npm run typegen)
}

cmd_parse_resume() {
  [ $# -ge 1 ] || fail "Usage: ./scripts/dev.sh parse-resume <file.pdf|file.docx|file.txt> [--raw]"
  need cargo "Install Rust: winget install Rustlang.Rustup"
  local file="$1"; shift
  [ -f "$file" ] || fail "No such file: $file"
  # An absolute path, since cargo runs from backend/.
  file="$(cd "$(dirname "$file")" && pwd)/$(basename "$file")"
  (cd backend && cargo run -q -p yob-core --example parse_resume -- "$file" "$@")
}

cmd_check() {
  say "cargo fmt --check"
  (cd backend && cargo fmt --check)
  say "cargo clippy"
  (cd backend && cargo clippy --all-targets -- -D warnings)
  say "frontend lint"
  (cd frontend && npm run lint)
  say "frontend TypeScript check"
  # Route types are generated; refresh them so moved or deleted pages don't
  # leave stale ones behind.
  (cd frontend && npx next typegen >/dev/null && npx tsc --noEmit)
  ok "All checks passed"
}

cmd_discover() {
  api_health >/dev/null || fail "The API isn't running at $API_URL. Start it with ./scripts/dev.sh up or ./scripts/dev.sh dev, then try again."
  if [ -n "${1:-}" ]; then
    [ -f "$1" ] || fail "No such file: $1"
    say "Queueing job-board links from $1"
  fi
  # Node is already required for the frontend; it reads the file and calls the API.
  API_URL="$API_URL" node - "${1:-}" <<'JS'
const fs = require("node:fs");
const [file] = process.argv.slice(2);
const api = process.env.API_URL;
(async () => {
  if (file) {
    const urls = fs.readFileSync(file, "utf8").split(/[\s,]+/).filter(Boolean);
    const res = await fetch(`${api}/discovery/candidates`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ urls }),
    });
    const body = await res.json();
    if (!res.ok) throw new Error(body.message ?? `HTTP ${res.status}`);
    console.log(`Queued ${body.queued} new boards (${body.recognized} recognized, ${body.unrecognized.length} not job boards).`);
    for (const u of body.unrecognized.slice(0, 10)) console.log(`  not a board: ${u}`);
  }
  const s = await (await fetch(`${api}/discovery`)).json();
  const index = s.index_pages_total == null ? `${s.index_pages_read} pages read` : `${s.index_pages_read} of ${s.index_pages_total} pages read`;
  console.log(`Discovery: ${s.pending} waiting to check, ${s.added} added (${s.added_last_week} this week), ${s.rejected} not added.`);
  console.log(`Common Crawl: ${index}.`);
})().catch((e) => { console.error(`error: ${e.message}`); process.exit(1); });
JS
}

cmd_fmt() {
  (cd backend && cargo fmt)
  ok "Rust code formatted"
}

cmd_reset_password() {
  local email pw pw2
  read -r -p "Account email: " email
  read -r -s -p "New password (at least 10 characters): " pw; echo
  read -r -s -p "Repeat it: " pw2; echo
  [ "$pw" = "$pw2" ] || fail "The passwords don't match."
  # Sent on stdin, so the password never appears in the process list.
  if [ -n "$(docker compose ps -q api 2>/dev/null)" ]; then
    printf '%s\n%s\n' "$email" "$pw" | docker compose exec -T api app reset-password
  else
    need cargo "Install Rust: winget install Rustlang.Rustup"
    printf '%s\n%s\n' "$email" "$pw" | (cd backend && cargo run -q --bin api -- reset-password)
  fi
}

cmd_coverage() {
  # Read-only report over employer_sites (filled by the worker).
  docker compose exec -T db sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -P pager=off' <<'SQL'
\echo 'Employer career sites (benchmark: US employers with 1,000+ employees; board: companies only on job boards)'
SELECT source, count(*) AS sites, count(*) FILTER (WHERE checked_at IS NOT NULL) AS checked,
       count(*) FILTER (WHERE status = 'found') AS platform_found
FROM employer_sites GROUP BY source ORDER BY source;
\echo 'Platforms behind those career sites (supported: yob reads it; tracked: the board is a company we check)'
SELECT s.platform, s.supported, count(*) AS sites, sum(s.employees) AS employees,
       count(c.id) AS tracked
FROM employer_sites s
LEFT JOIN companies c ON s.supported AND c.platform = s.platform AND lower(c.board_token) = lower(s.token)
WHERE s.status = 'found'
GROUP BY s.platform, s.supported ORDER BY sites DESC;
\echo 'Companies we check, by platform, and discovered boards waiting to be verified'
SELECT c.platform, count(*) FILTER (WHERE c.active) AS companies,
       (SELECT count(*) FROM company_candidates k WHERE k.platform = c.platform AND k.status = 'pending') AS waiting
FROM companies c WHERE c.platform <> 'external' GROUP BY c.platform ORDER BY companies DESC;
\echo 'Open jobs whose Apply link is a job board page (no employer copy found yet)'
SELECT count(*) AS board_only_jobs FROM jobs j
WHERE j.closed_at IS NULL AND j.in_scope AND j.feed IS NOT NULL;
SQL
}

cmd_psql() {
  # Uses the container's own POSTGRES_USER and POSTGRES_DB.
  docker_tty compose exec db sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB"'
}

cmd_redis() {
  docker_tty compose exec redis redis-cli
}

cmd_reset_db() {
  echo "${RED}This deletes ALL database data (jobs, profile, documents) and stops every service.${RESET}"
  read -r -p "Type yes to continue: " answer
  [ "$answer" = "yes" ] || { echo "Cancelled."; exit 0; }
  docker compose down -v
  ok "Data deleted. Run ./scripts/dev.sh up to start fresh."
}

# --- dispatch --------------------------------------------------------------

command="${1:-help}"
shift || true

case "$command" in
  help|-h|--help) usage ;;
  setup)    cmd_setup ;;
  ollama)   cmd_ollama ;;
  up)       cmd_up ;;
  down)     cmd_down ;;
  status)   cmd_status ;;
  logs)     cmd_logs "$@" ;;
  dev)      cmd_dev ;;
  stop)     stop_local; ok "No local dev processes left running" ;;
  typegen)  cmd_typegen ;;
  check)    cmd_check ;;
  fmt)      cmd_fmt ;;
  parse-resume) cmd_parse_resume "$@" ;;
  discover) cmd_discover "$@" ;;
  psql)     cmd_psql ;;
  coverage) cmd_coverage ;;
  reset-password) cmd_reset_password ;;
  redis)    cmd_redis ;;
  reset-db) cmd_reset_db ;;
  *)
    echo "Unknown command: $command" >&2
    echo >&2
    usage >&2
    exit 1
    ;;
esac
