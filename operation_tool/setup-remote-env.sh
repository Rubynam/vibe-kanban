#!/usr/bin/env bash
# Create crates/remote/.env.remote for a self-hosted remote server on localhost.
#
# Usage:
#   operation_tool/setup-remote-env.sh          # write the file with login admin / admin
#   operation_tool/setup-remote-env.sh --force  # replace an existing file (generates new secrets)
#
# Env: REMOTE_EMAIL=admin and REMOTE_PASSWORD=admin for the login, REMOTE_PORT=3100,
#      REMOTE_ENV_FILE to write somewhere else. The admin / admin default is only for a
#      server bound to 127.0.0.1; set your own password before exposing the port.

source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

force=false
case "${1:-}" in
  --force | -f) force=true ;;
  "") ;;
  -h | --help) sed -n '2,10p' "$0"; exit 0 ;;
  *) die "Unknown option: $1 (use --force or --help)" ;;
esac

env_file="${REMOTE_ENV_FILE:-$REPO_DIR/crates/remote/.env.remote}"
port="${REMOTE_PORT:-3100}"
email="${REMOTE_EMAIL:-admin}"
password="${REMOTE_PASSWORD:-admin}"

[ "$force" = true ] || [ ! -e "$env_file" ] ||
  die "$env_file already exists. Use --force to replace it."
command -v openssl >/dev/null 2>&1 || die "openssl not found on PATH"
[[ "$port" =~ ^[0-9]+$ ]] || die "REMOTE_PORT must be a number"

# Values are single-quoted in the file so that docker compose keeps $ and # as is.
[[ "$email$password" != *"'"* ]] || die "Email and password must not contain a single quote (')"

jwt_secret="$(openssl rand -base64 48)"
electric_password="$(openssl rand -hex 24)"

# Write to a private temp file first, so a failure never leaves a partial config.
umask 077
tmp_file="$(mktemp "$env_file.XXXXXX")"
trap 'rm -f "$tmp_file"' EXIT
cat >"$tmp_file" <<EOF
VIBEKANBAN_REMOTE_JWT_SECRET='$jwt_secret'
ELECTRIC_ROLE_PASSWORD='$electric_password'
SELF_HOST_LOCAL_AUTH_EMAIL='$email'
SELF_HOST_LOCAL_AUTH_PASSWORD='$password'
PUBLIC_BASE_URL=http://localhost:$port
REMOTE_SERVER_PORTS=127.0.0.1:$port:8081
EOF
mv "$tmp_file" "$env_file"

log "Wrote $env_file (readable only by you, do not commit it)"
log "Login: $email (password: SELF_HOST_LOCAL_AUTH_PASSWORD in that file)"
log "Next, from $REPO_DIR:"
echo "  docker compose -f crates/remote/docker-compose.yml -f operation_tool/remote-localhost.override.yml --env-file crates/remote/.env.remote up --build -d"
echo "  VK_SHARED_API_BASE=http://localhost:$port operation_tool/restart.sh"
