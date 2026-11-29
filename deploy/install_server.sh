#!/bin/bash
# ArchDesk server installer (idempotent). Run as root (directly or via sudo) on the shared host.
#
#   install_server.sh [--upload-dir DIR] [--sha256 HEX | --no-verify-hash]   install / upgrade
#   install_server.sh --check-only [--upload-dir DIR] [--sha256 HEX | --no-verify-hash]
#                     verify the uploaded binary and run its --check-config on the live config
#   install_server.sh --prepare-secret
#                     only create the proxy secret and add proxy_secret_file to the live config
#
# Inputs live in a PRIVATE upload directory (never /tmp: a local user could pre-create or swap
# files there). Default: ~/archdesk-upload of the invoking user (root, or $SUDO_USER under sudo),
# override with --upload-dir or ARCHDESK_UPLOAD_DIR. Expected files there: archdesk-server,
# archdesk-server.toml.example (only used when no live config exists), optional
# archdesk-server.sha256 (sha256sum format, the CI artifact). The directory, its parents and every
# input must be owned by root (or the sudo caller), not group/world-writable and not a symlink.
# Expected SHA-256: --sha256, else ARCHDESK_SERVER_SHA256, else archdesk-server.sha256; with none
# the script refuses unless --no-verify-hash is given.
#
# Never touches other services: adds one user, one systemd unit, one nginx snippet + include lines.
# Order: proxy secret -> --check-config with the NEW binary -> binary swap -> nginx snippet with
# X-ArchDesk-Proxy (nginx -t, reload) -> server restart. Never prints the secret; never use set -x.
set -euo pipefail

PORT=8950
NGINX_CONF=/etc/nginx/nginx.conf
SNIPPET=/etc/nginx/snippets/archdesk.conf
PROXY_SECRET=/etc/archdesk/proxy.secret
CFG=/etc/archdesk/archdesk-server.toml
BIN=/opt/archdesk/archdesk-server
BIN_NEW=/opt/archdesk/archdesk-server.new

# Files in the upload directory may belong to root or to the user who called sudo.
TRUSTED_UID=0
if [ -n "${SUDO_UID:-}" ] && [ "${SUDO_UID}" != 0 ]; then TRUSTED_UID=$SUDO_UID; fi

MODE=install
UP=${ARCHDESK_UPLOAD_DIR:-}
SHA_ARG=""
NO_VERIFY=0
EXPECTED=""
ADDED_KEY=0

die() { echo "ERROR: $*" >&2; exit 1; }

usage() { sed -n '3,9p' "$0"; }

# check_path PATH file|dir: owner root or the sudo caller, no group/other write bit, no symlink.
check_path() {
  local p=$1 kind=$2 uid mode
  if [ -L "$p" ]; then echo "ERROR: $p is a symlink" >&2; return 1; fi
  if [ "$kind" = dir ]; then
    if [ ! -d "$p" ]; then echo "ERROR: $p is missing or not a directory" >&2; return 1; fi
  elif [ ! -f "$p" ]; then
    echo "ERROR: $p is missing or not a regular file" >&2; return 1
  fi
  uid=$(stat -c %u -- "$p")
  mode=$(stat -c %a -- "$p")
  if [ "$uid" != 0 ] && [ "$uid" != "$TRUSTED_UID" ]; then
    echo "ERROR: $p is owned by uid $uid (must be root or uid $TRUSTED_UID)" >&2; return 1
  fi
  if (( 8#$mode & 8#022 )); then
    echo "ERROR: $p is group- or world-writable (mode $mode)" >&2; return 1
  fi
}

# check_upload_dir DIR: the directory and every parent pass check_path (so /tmp, /var/tmp,
# /dev/shm and anything below them are refused: they are world-writable).
check_upload_dir() {
  local d=$1 real
  check_path "$d" dir || return 1
  real=$(cd -P -- "$d" && pwd) || return 1
  while [ "$real" != / ]; do
    real=$(dirname -- "$real")
    check_path "$real" dir || { echo "ERROR: parent $real of the upload dir is not private (never use /tmp)" >&2; return 1; }
  done
}

default_upload_dir() {
  local u=root home
  if [ "$TRUSTED_UID" != 0 ] && [ -n "${SUDO_USER:-}" ]; then u=$SUDO_USER; fi
  home=$(getent passwd "$u" | cut -d: -f6)
  [ -n "$home" ] || { echo "ERROR: no home directory for $u (pass --upload-dir)" >&2; return 1; }
  printf '%s/archdesk-upload\n' "$home"
}

# Sets EXPECTED (lower-case hex or empty) from --sha256, ARCHDESK_SERVER_SHA256 or the .sha256 file.
load_expected_hash() {
  local h="" f="$UP/archdesk-server.sha256" rest
  if [ -n "$SHA_ARG" ]; then
    h=$SHA_ARG
  elif [ -n "${ARCHDESK_SERVER_SHA256:-}" ]; then
    h=$ARCHDESK_SERVER_SHA256
  elif [ -e "$f" ] || [ -L "$f" ]; then
    check_path "$f" file || return 1
    read -r h rest < "$f" || true
  fi
  EXPECTED=$(printf '%s' "$h" | tr 'A-F' 'a-f')
}

# verify_hash FILE: compares against EXPECTED; refuses without one unless --no-verify-hash.
verify_hash() {
  local f=$1 got
  if [ -z "$EXPECTED" ]; then
    if [ "$NO_VERIFY" = 1 ]; then
      echo "WARNING: --no-verify-hash: the binary is NOT checked against an expected SHA-256" >&2
      return 0
    fi
    echo "ERROR: no expected SHA-256: pass --sha256 <hex>, set ARCHDESK_SERVER_SHA256 or put" \
      "archdesk-server.sha256 next to the binary (or --no-verify-hash, not recommended)" >&2
    return 1
  fi
  if ! [[ $EXPECTED =~ ^[0-9a-f]{64}$ ]]; then
    echo "ERROR: the expected SHA-256 is not 64 hex characters" >&2; return 1
  fi
  got=$(sha256sum -- "$f" | cut -d' ' -f1)
  if [ "$got" != "$EXPECTED" ]; then
    echo "ERROR: SHA-256 mismatch: expected $EXPECTED, got $got" >&2; return 1
  fi
  echo "sha256 ok: $got"
}

# Copies the uploaded binary to a root-owned staging file and verifies the hash of THAT copy
# (nothing can change it between the check and its use).
stage_binary() {
  check_upload_dir "$UP" || exit 1
  check_path "$UP/archdesk-server" file || exit 1
  load_expected_hash || exit 1
  install -d -o root -g root -m 0755 /opt/archdesk
  rm -f /opt/archdesk/archdesk-server.new
  install -o root -g root -m 0755 "$UP/archdesk-server" "$BIN_NEW"
  if ! verify_hash "$BIN_NEW"; then
    rm -f /opt/archdesk/archdesk-server.new
    exit 1
  fi
}

ensure_user_dirs() {
  id archdesk >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin archdesk
  install -d -o root -g root -m 0755 /opt/archdesk /etc/archdesk
  install -d -o archdesk -g archdesk -m 0750 /var/lib/archdesk
}

# The one code path for the secret (install mode and --prepare-secret). Idempotent.
prepare_secret() {
  echo "== proxy secret (nginx -> server, X-ArchDesk-Proxy) =="
  # Created once; never printed. Only nginx (root) and the server (group archdesk) read it.
  if [ ! -s "$PROXY_SECRET" ]; then
    (
      umask 0077
      if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 32 > "$PROXY_SECRET.new"
      else
        head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$PROXY_SECRET.new"
      fi
    )
    mv -f "$PROXY_SECRET.new" "$PROXY_SECRET"
    echo "created $PROXY_SECRET"
  fi
  chown root:archdesk "$PROXY_SECRET"
  chmod 0640 "$PROXY_SECRET"
  if [ ! -f "$CFG" ]; then
    echo "no $CFG yet (a fresh install takes proxy_secret_file from the example config)"
    return 0
  fi
  # Existing configs: point the server at the secret (top-level key, before any [table]).
  if ! grep -qE '^[[:space:]]*proxy_secret_file[[:space:]]*=' "$CFG"; then
    if [ -s "$CFG" ]; then
      sed -i "1i proxy_secret_file = \"$PROXY_SECRET\"" "$CFG"
    else
      printf 'proxy_secret_file = "%s"\n' "$PROXY_SECRET" > "$CFG"
    fi
    ADDED_KEY=1
    echo "added proxy_secret_file to $CFG"
  fi
  # The config can hold relay-node secrets ([[nodes]] secret): never world-readable.
  chgrp archdesk "$CFG"
  chmod 0640 "$CFG"
}

# Runs the STAGED binary's --check-config; on failure undoes this run's config edit and the staging.
check_staged() {
  # As the service user: files root can read but archdesk cannot (alert token, proxy secret)
  # would pass a root check and then stop the service from starting.
  if runuser -u archdesk -- "$BIN_NEW" --config "$CFG" --check-config; then return 0; fi
  if [ "$ADDED_KEY" = 1 ]; then
    sed -i '1{/^proxy_secret_file = /d}' "$CFG"
    echo "removed the proxy_secret_file line added by this run (the old binary rejects it)"
  fi
  rm -f /opt/archdesk/archdesk-server.new
  echo "--check-config FAILED with the new binary: nothing installed"
  exit 1
}

# Tests source this file to reach the functions above; nothing below runs then.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi

while [ $# -gt 0 ]; do
  case $1 in
    --upload-dir) UP=${2:?--upload-dir needs a directory}; shift 2 ;;
    --upload-dir=*) UP=${1#*=}; shift ;;
    --sha256) SHA_ARG=${2:?--sha256 needs a hex digest}; shift 2 ;;
    --sha256=*) SHA_ARG=${1#*=}; shift ;;
    --no-verify-hash) NO_VERIFY=1; shift ;;
    --check-only) MODE=check; shift ;;
    --prepare-secret) MODE=prepare; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done
[ "$(id -u)" = 0 ] || die "run as root (or via sudo)"
if [ -z "$UP" ]; then UP=$(default_upload_dir); fi

if [ "$MODE" = prepare ]; then
  ensure_user_dirs
  prepare_secret
  echo "== prepare-secret done =="
  exit 0
fi

if [ "$MODE" = check ]; then
  stage_binary
  if [ -f "$CFG" ]; then
    check_staged
  else
    echo "no $CFG yet: nothing to pre-check"
  fi
  rm -f /opt/archdesk/archdesk-server.new
  echo "== check-only done =="
  exit 0
fi

echo "== sanity: port $PORT must be free or ours =="
if ss -ltnH "sport = :$PORT" | grep -q . && ! systemctl is-active --quiet archdesk-server; then
  echo "port $PORT is used by something else, aborting"; exit 1
fi

echo "== user, dirs, files =="
stage_binary
ensure_user_dirs
if [ ! -f "$CFG" ]; then
  check_path "$UP/archdesk-server.toml.example" file || exit 1
  install -o root -g archdesk -m 0640 "$UP/archdesk-server.toml.example" "$CFG"
fi
prepare_secret
check_staged
# The binary is swapped only after nginx sends X-ArchDesk-Proxy (below): if nginx fails, the old
# binary stays, so a crash-restart cannot start the new server behind an nginx without the header.

echo "== nginx snippet (before the server restart: the old server ignores the extra header) =="
# The snippet holds the proxy secret: 0600 root:root (the nginx master reads config as root).
SNIP_TMP=$(mktemp /etc/nginx/snippets/.archdesk.conf.XXXXXX)
cat > "$SNIP_TMP" <<'SNIP'
# ArchDesk (managed by deploy/install_server.sh). Proxied to the local archdesk-server.
location ^~ /archdesk/ {
    proxy_pass http://127.0.0.1:8950/;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-Proto https;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-ArchDesk-Proxy __ARCHDESK_PROXY_SECRET__;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
    proxy_buffering off;
    client_max_body_size 64k;
    # The WebSocket relay path carries the session's relay token: never log it.
    location ^~ /archdesk/relay/ {
        access_log off;
        proxy_pass http://127.0.0.1:8950/relay/;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-ArchDesk-Proxy __ARCHDESK_PROXY_SECRET__;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering off;
    }
    # Unlisted download area for test builds: files live in /var/www/archdesk-dl/<random>/,
    # the directory name is the "link"; no listing, no indexing, no proxying.
    location ^~ /archdesk/dl/ {
        alias /var/www/archdesk-dl/;
        autoindex off;
        add_header X-Robots-Tag "noindex, nofollow" always;
        add_header Cache-Control "no-store" always;
        # Same origin as the API: never let a browser sniff or run uploaded files as active content.
        add_header X-Content-Type-Options nosniff always;
        add_header Content-Security-Policy "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; sandbox allow-downloads" always;
        types { text/html html; text/plain txt; application/zip zip; }
        default_type application/octet-stream;
    }
}
SNIP
# The secret goes from the file into the snippet inside awk (never on a command line).
(
  umask 0077
  awk -v f="$PROXY_SECRET" 'BEGIN { getline s < f; close(f) } { gsub(/__ARCHDESK_PROXY_SECRET__/, s); print }' "$SNIP_TMP" > "$SNIP_TMP.out"
)
rm -f "${SNIP_TMP:?}"
if grep -q '__ARCHDESK_PROXY_SECRET__' "$SNIP_TMP.out"; then
  echo "proxy secret not filled into the nginx snippet, aborting"; rm -f "${SNIP_TMP:?}.out"; exit 1
fi
install -o root -g root -m 0600 "$SNIP_TMP.out" "$SNIPPET"
rm -f "${SNIP_TMP:?}.out"

if grep -rqs 'snippets/archdesk.conf' "$NGINX_CONF" /etc/nginx/sites-enabled /etc/nginx/conf.d; then
  echo "nginx include already present"
  # Must stop here on failure: a server restarted behind an nginx without the
  # new X-ArchDesk-Proxy header would count every client as 127.0.0.1.
  if ! nginx -t; then
    echo "nginx -t FAILED: server not restarted (fix nginx, re-run)"; exit 1
  fi
  systemctl reload nginx
elif [ -z "${ARCHDESK_NGINX_ANCHOR:-}" ]; then
  echo "Add 'include $SNIPPET;' inside the TLS server { } block of your vhost, then: nginx -t && systemctl reload nginx"
  echo "(or re-run with ARCHDESK_NGINX_ANCHOR=<an existing include line's file> to insert it after that include in $NGINX_CONF)"
else
  BK="$NGINX_CONF.bak-archdesk-$(date +%Y%m%d_%H%M%S)"
  cp -a "$NGINX_CONF" "$BK"
  # add the include right after each existing include of the anchor file (same vhosts)
  ANCHOR=$(printf '%s' "$ARCHDESK_NGINX_ANCHOR" | sed 's/[.[\*^$#]/\\&/g')
  sed -i "s#^\(\s*\)include $ANCHOR;#&\n\1include /etc/nginx/snippets/archdesk.conf;#" "$NGINX_CONF"
  if ! grep -q 'snippets/archdesk.conf' "$NGINX_CONF"; then
    echo "anchor include not found, restoring"; cp -a "$BK" "$NGINX_CONF"; exit 1
  fi
  if nginx -t 2>&1; then
    systemctl reload nginx
    echo "nginx reloaded, backup: $BK"
  else
    echo "nginx -t FAILED, restoring backup"; cp -a "$BK" "$NGINX_CONF"; nginx -t; exit 1
  fi
fi

mv -f "$BIN_NEW" "$BIN"

echo "== systemd unit =="
cat > /etc/systemd/system/archdesk-server.service <<'UNIT'
[Unit]
Description=ArchDesk signaling/relay server
After=network-online.target
Wants=network-online.target

[Service]
User=archdesk
Group=archdesk
ExecStart=/opt/archdesk/archdesk-server --config /etc/archdesk/archdesk-server.toml
Restart=on-failure
RestartSec=3
MemoryMax=150M
TasksMax=256
LimitNOFILE=8192
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
ReadWritePaths=/var/lib/archdesk
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
Nice=5

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable archdesk-server
systemctl restart archdesk-server
sleep 1
systemctl is-active archdesk-server
curl -fsS "http://127.0.0.1:$PORT/healthz" && echo

echo "== done =="
systemctl status archdesk-server --no-pager | head -8
