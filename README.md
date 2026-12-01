# book_bot

A Telegram bot that serves book search, download, and annotation lookups, backed by a set of internal microservices.

## Architecture

- **`bots_manager`** (`book_bot/src/bots_manager`) — polls a manager service (`MANAGER_URL`) for the list of approved bot tokens and spins up one Telegram long-polling bot instance per token.
- **Approved bot** (`book_bot/src/bots/approved_bot`) — the actual command/callback handlers (search, download, annotations, settings, update history, random).
- **Webhook server** (`axum`, in `book_bot/src/bots_manager/axum_server.rs`, started from `main.rs`) — exposes a `/health` endpoint (used by the Docker `HEALTHCHECK`) and Prometheus metrics via `axum-prometheus`.
- **External services** the bot talks to over HTTP, each with its own base URL + API key: a book manager/registration service, a user-settings service, a book-library/annotations service, a cache service, and a batch-downloader service. See the env table below.
- Errors are tracked via Sentry (`sentry` + `sentry-tracing`) when `SENTRY_DSN` is set; logs go through `tracing`, filtered by `RUST_LOG`.

## Configuration

All variables below are read once at startup by `Config::load()` in `book_bot/src/config.rs`. Missing a required one panics at startup with `Cannot get the <NAME> env variable`.

| Variable | Required | Purpose |
|---|---|---|
| `TELEGRAM_BOT_API_ROOT` | yes | Base URL of the Telegram Bot API server (local `telegram-bot-api` instance or `https://api.telegram.org`) |
| `TELEGRAM_API_READINESS_URL` | no | Explicit health endpoint that must return HTTP 2xx before startup. If unset, startup only checks that `TELEGRAM_BOT_API_ROOT` responds; any HTTP status counts (local Bot API roots often return 404). |
| `WEBHOOK_BASE_URL` | unless `PUBLIC_WEBHOOK_BASE_URL` is set | Legacy public webhook base; `WEBHOOK_PORT` is appended |
| `PUBLIC_WEBHOOK_BASE_URL` | no | Public webhook base including any public port; independent of the listen port |
| `WEBHOOK_PORT` | yes | Port the webhook/health/metrics server binds to |
| `WEBHOOK_SECRET_TOKEN` | yes | Non-empty secret (1-256 chars of `A-Za-z0-9_-`) used to validate incoming webhook requests |
| `MANAGER_URL` | yes | Base URL of the bots-manager service (source of approved bot tokens) |
| `MANAGER_API_KEY` | yes | API key for `MANAGER_URL` (optional leading `Bearer ` is stripped; sent as `Authorization: Bearer`) |
| `USER_SETTINGS_URL` | yes | Base URL of the user-settings service (scheme+host+port only, no path — see the comment in `config.rs`) |
| `USER_SETTINGS_API_KEY` | yes | API key for `USER_SETTINGS_URL` |
| `BOOK_SERVER_URL` | yes | Base URL of the book-library/annotations service |
| `BOOK_SERVER_API_KEY` | yes | API key for `BOOK_SERVER_URL` |
| `ANNOTATION_IMAGES_BASE_URL` | no | Base URL for relative image paths (use a trailing `/` for a directory); relative images are skipped if unset |
| `CACHE_SERVER_URL` | yes | Base URL of the channel-cache service |
| `CACHE_SERVER_API_KEY` | yes | API key for `CACHE_SERVER_URL` |
| `BATCH_DOWNLOADER_URL` | yes | Internal base URL of the batch-downloader service |
| `PUBLIC_BATCH_DOWNLOADER_URL` | yes | Publicly reachable base URL of the batch-downloader service |
| `BATCH_DOWNLOADER_API_KEY` | yes | API key for the batch-downloader service |
| `DONATE_CARD_NUMBER` | no | Card number shown by `/donate`; line hidden if unset |
| `DONATE_PHONE` | no | Phone number shown by `/donate`; line hidden if unset |
| `ARCHIVE_WAIT_MAX_SECS` | no | Total deadline for waiting on an archive task (default 1800) |
| `SENTRY_DSN` | no | Sentry DSN; error reporting is skipped entirely if unset |
| `RUST_LOG` | no | `tracing`/`EnvFilter` directive (e.g. `debug,tower_http=warn`); defaults to `info` |

`test_env/` is a **gitignored, developer-local** directory (see `.gitignore`) for local-only secrets and mock-service scaffolding — it is never committed, so it does not exist after a fresh clone. Set it up yourself as described below.

## Running locally

1. Recreate `test_env/docker-compose.yml` with a local Telegram Bot API server and a mock manager service:
   ```yaml
   services:
     telegram_bot_api:
       image: aiogram/telegram-bot-api:latest
       environment:
         TELEGRAM_LOCAL: 1
         TELEGRAM_API_ID: 39920
         TELEGRAM_API_HASH: 0f4dd1c80b30e70e2af60ef61f6ded02
       ports:
         - 8081:8081
         - 8082:8082

     json_server:
       image: clue/json-server
       command: --watch /data/db.json
       ports:
         - 3000:80
       volumes:
         - ./db.json:/data/db.json
   ```
   (`TELEGRAM_API_ID`/`TELEGRAM_API_HASH` above are the standard public test credentials used with a local `telegram-bot-api` instance, not a secret specific to this project.)

2. Add `test_env/db.json`. `json-server` exposes each top-level key of this file as its own route, so the `api` key below is served at `/api` — set `MANAGER_URL=http://localhost:3000/api` accordingly (unlike the other `*_URL` variables, `MANAGER_URL` is used as-is with no path appended, so it must include `/api`):
   ```json
   {
     "api": [
       { "id": 1, "token": "<your test bot token>", "status": "approved", "cache": "no_cache" }
     ]
   }
   ```

3. Start the mocks:
   ```bash
   cd test_env && docker compose up
   ```

4. Create `test_env/dev.env` with `export VAR=value` lines for **every required variable** in the table above (all 15 — a partial file will panic at startup on the first missing one), then load it and run the bot:
   ```bash
   source test_env/dev.env
   cargo run --bin book_bot
   ```

## Running in Docker

The production image is built from `docker/build.dockerfile` (multi-stage: `cargo-chef` dependency caching, then a `debian:bookworm-slim` runtime image running as a non-root `app` user):

```bash
docker build -f docker/build.dockerfile -t book_bot .
docker run --env-file <(sed 's/^export //' test_env/dev.env) -p <WEBHOOK_PORT>:<WEBHOOK_PORT> book_bot
```

Docker's `--env-file` expects plain `KEY=VALUE` lines and does not strip a leading `export ` — the `sed` above converts `test_env/dev.env`'s `export KEY=VALUE` lines (needed for `source` in "Running locally") into the format `--env-file` accepts.

Map the port to whatever `WEBHOOK_PORT` you set in `test_env/dev.env` — the container's `HEALTHCHECK` polls `http://localhost:${WEBHOOK_PORT}/health`.

## Tests

```bash
cargo test --workspace
```

## Dependency hygiene

- `Cargo.lock` currently pins duplicate major versions of a few transitive crates (e.g. two `http` majors pulled in by `axum`/`reqwest`/`teloxide`, three `rand` majors, multiple `windows-sys` majors, two `syn` majors via `thiserror-impl`). This is expected in a 380+ package dependency tree with several independently-versioned ecosystems (axum vs. teloxide vs. reqwest) and isn't independently fixable without upstream changes.
- Periodically run `cargo update` and `cargo tree -d` to check whether any duplication has become prunable, and `cargo tree -i <crate>@<version>` to find which direct dependency pulls in a specific duplicate.
