#!/bin/bash
# ArchDesk relay-only node installer (idempotent). Run as root (directly or via sudo) on the node.
#
#   install_relay_node.sh [--upload-dir DIR] [--sha256 HEX | --no-verify-hash]
#
# Inputs live in a PRIVATE upload directory (never /tmp: a local user could pre-create or swap
# files there). Default: ~/archdesk-upload of the invoking user (root, or $SUDO_USER under sudo),
# override with --upload-dir or ARCHDESK_UPLOAD_DIR. Expected files there: archdesk-server (musl
# binary), relay.toml (filled-in deploy/relay.toml.example; only used when
# /etc/archdesk/relay.toml does not exist yet), optional archdesk-server.sha256 (sha256sum
# format, the CI artifact). The directory, its parents and every input must be owned by root (or
# the sudo caller), not group/world-writable and not a symlink. Expected SHA-256: --sha256, else
# ARCHDESK_SERVER_SHA256, else archdesk-server.sha256; with none the script refuses unless
# --no-verify-hash is given. A relay-only node needs no proxy secret (no HTTP, no nginx).
# Never touches other services and never runs ufw/iptables itself: it prints
# the firewall commands the owner must approve. Never use set -x.
set -euo pipefail

CFG=/etc/archdesk/relay.toml
BIN=/opt/archdesk/archdesk-server
BIN_NEW=/opt/archdesk/archdesk-server.new

# Same checks as deploy/install_server.sh (keep the two copies in sync).
TRUSTED_UID=0
if [ -n "${SUDO_UID:-}" ] && [ "${SUDO_UID}" != 0 ]; then TRUSTED_UID=$SUDO_UID; fi

UP=${ARCHDESK_UPLOAD_DIR:-}
SHA_ARG=""
NO_VERIFY=0
EXPECTED=""

die() { echo "ERROR: $*" >&2; exit 1; }

usage() { sed -n '3,4p' "$0"; }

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

# Copies the uploaded binary to a root-owned staging file and verifies the hash of THAT copy.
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

# Tests source this file to reach the functions above; nothing below runs then.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi

while [ $# -gt 0 ]; do
  case $1 in
    --upload-dir) UP=${2:?--upload-dir needs a directory}; shift 2 ;;
    --upload-dir=*) UP=${1#*=}; shift ;;
    --sha256) SHA_ARG=${2:?--sha256 needs a hex digest}; shift 2 ;;
    --sha256=*) SHA_ARG=${1#*=}; shift ;;
    --no-verify-hash) NO_VERIFY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done
[ "$(id -u)" = 0 ] || die "run as root (or via sudo)"
if [ -z "$UP" ]; then UP=$(default_upload_dir); fi

echo "== user, dirs, files =="
stage_binary
id archdesk >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin archdesk
install -d -o root -g root -m 0755 /opt/archdesk /etc/archdesk
if [ ! -f "$CFG" ]; then
  check_path "$UP/relay.toml" file || exit 1
  install -o root -g archdesk -m 0640 "$UP/relay.toml" "$CFG"
fi
# The node secret is in the config: never world-readable.
chgrp archdesk "$CFG"
chmod 0640 "$CFG"
if grep -q REPLACE_WITH "$CFG"; then
  rm -f /opt/archdesk/archdesk-server.new
  echo "edit $CFG: put the secret from 'archdesk-server --gen-node-secret' (run on the primary)"; exit 1
fi
# Check the NEW binary against the live config before it replaces the running one.
# As the service user: a file only root can read (alert token) would pass a root check
# and then stop the service from starting.
if ! runuser -u archdesk -- "$BIN_NEW" --config "$CFG" --relay-only --check-config; then
  rm -f /opt/archdesk/archdesk-server.new
  echo "--check-config FAILED with the new binary: nothing installed"; exit 1
fi
mv -f "$BIN_NEW" "$BIN"

echo "== systemd unit =="
cat > /etc/systemd/system/archdesk-relay.service <<'UNIT'
[Unit]
Description=ArchDesk relay-only node
After=network-online.target
Wants=network-online.target

[Service]
User=archdesk
Group=archdesk
ExecStart=/opt/archdesk/archdesk-server --config /etc/archdesk/relay.toml --relay-only
Restart=always
RestartSec=3
MemoryMax=64M
TasksMax=32
LimitNOFILE=1024
CPUQuota=80%
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
Nice=5

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable archdesk-relay
systemctl restart archdesk-relay
sleep 1
systemctl is-active archdesk-relay

echo "== firewall (NOT applied by this script) =="
echo "The owner must open these ports (review, then run if ufw is in use):"
echo "  ufw allow 8953/udp comment 'ArchDesk relay'"
echo "  ufw allow 8954/udp comment 'ArchDesk NAT probe'"
echo "and in the provider's firewall / security group: inbound UDP 8953 and 8954."
echo "== done =="
systemctl status archdesk-relay --no-pager | head -8
