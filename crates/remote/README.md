# Remote Service

The `remote` crate contains the hosted API. It no longer ships a web UI.

## Local Setup

Create `crates/remote/.env.remote`:

```env
# Required
VIBEKANBAN_REMOTE_JWT_SECRET=replace_with_openssl_rand_base64_48
ELECTRIC_ROLE_PASSWORD=replace_with_secure_password

# GitHub OAuth app, the only way to sign in. Its callback URL is
# <PUBLIC_BASE_URL>/v1/oauth/github/callback
GITHUB_OAUTH_CLIENT_ID=
GITHUB_OAUTH_CLIENT_SECRET=

# Optional
PUBLIC_BASE_URL=http://localhost:3000
LOOPS_EMAIL_API_KEY=

# Loops transactional email template IDs (optional — defaults are the upstream templates).
# Override these with your own Loops account template IDs if using a custom Loops account.
LOOPS_INVITE_TEMPLATE_ID=cmhvy2wgs3s13z70i1pxakij9
LOOPS_REVIEW_READY_TEMPLATE_ID=cmj47k5ge16990iylued9by17
LOOPS_REVIEW_FAILED_TEMPLATE_ID=cmj49ougk1c8s0iznavijdqpo
```

Generate the JWT secret once:

```bash
openssl rand -base64 48
```

The stack also runs session-store, which keeps the sessions that local servers
send it. Create `crates/session-store/.env`, without which the stack does not
start:

```env
SESSION_STORE_JWT_SECRET=replace_with_openssl_rand_base64_32
SESSION_STORE_POSTGRES_PASSWORD=replace_with_openssl_rand_hex_32
SESSION_STORE_CONFIG_FILE=./session-store.example.toml
SESSION_STORE_PORT=127.0.0.1:8090
SESSION_STORE_PUBLIC_URL=http://localhost:8090
```

The token in the example config is public, so keep the store on `127.0.0.1` with
it. Keep the Postgres password: the database is created with it.
To change session-store's embedding model, follow "Changing the embedding model"
in [`crates/session-store/README.md`](../session-store/README.md).
To embed with a cloud model, which sends every org's session text to its
vendor, see "Using a cloud embedder" in the same README. Its variables go in
`crates/session-store/.env`.

## Run

From the repo root:

```bash
pnpm run remote:dev
```

Full stack with local attachment storage:

```bash
pnpm run remote:dev:full
```

Equivalent manual command:

```bash
cd crates/remote
docker compose --env-file .env.remote up --build
```

This starts:

- `remote-db`
- `remote-server`
- `electric`
- `session-store`, with its own `postgres` and `qdrant`

`pnpm run remote:dev` and `remote:dev:full` delete all data of the stack when they
stop, the sessions in session-store included. To keep it, use the manual command
above with `up -d`, and stop with `docker compose --env-file .env.remote down`.

Default endpoints:

- Remote API: `http://localhost:3000`
- Postgres: `postgres://remote:remote@localhost:5433/remote`
- session-store: `http://localhost:8090` (its Postgres and Qdrant have no port on the host)

## Optional Profiles

Enable local attachment storage with Azurite:

```bash
cd crates/remote
docker compose --env-file .env.remote --profile attachments up --build
```

## Local HTTPS with Caddy (Optional)

Use [Caddy](https://caddyserver.com) as a reverse proxy to terminate TLS locally. A `Caddyfile.example` is provided in the repository root.

### Install Caddy

```bash
# macOS
brew install caddy

# Debian/Ubuntu
sudo apt install caddy
```

### Start Caddy

In a separate terminal from the repo root:

```bash
caddy run --config Caddyfile.example
```

The first time Caddy runs it installs a local CA certificate — you may be prompted for your password.

This gives you:

- `https://localhost:3001` → remote API

Update your OAuth callback URLs accordingly:

- **GitHub**: `https://localhost:3001/v1/oauth/github/callback`

Quick check:

```bash
curl -sk https://localhost:3001/v1/health
```

## Desktop App

To run the desktop/local app against this remote stack:

```bash
export VK_SHARED_API_BASE=http://localhost:3000
# Optional: send sessions to session-store. Token and org of the example config.
export SESSION_STORE_URL=http://localhost:8090
export SESSION_STORE_API_TOKEN=sst_dev_local_server_token
export SESSION_STORE_ORG_ID=00000000-0000-4000-8000-000000000001
pnpm run dev
```
