#!/bin/bash
# ArchDesk primary server: production extras (idempotent, run as root AFTER
# install_server.sh). Touches only ArchDesk's own units/files:
#  - journald drop-in limiting the journal the server writes to (the server
#    logs to journald only, so no logrotate config is needed);
#  - daily backup of the redb database with 14-day retention (timer);
#  - healthcheck timer: restarts the service if /healthz stops answering;
#  - restart policy hardening for archdesk-server.service.
set -euo pipefail

DB=/var/lib/archdesk/archdesk.redb
BK=/var/backups/archdesk

echo "== journald limits (ArchDesk only: per-unit rate limit + global caps stay as configured) =="
install -d -m 0755 /etc/systemd/system/archdesk-server.service.d
cat > /etc/systemd/system/archdesk-server.service.d/50-hardening.conf <<'EOF'
[Unit]
StartLimitIntervalSec=300
StartLimitBurst=10

[Service]
Restart=always
RestartSec=3
LogRateLimitIntervalSec=30s
LogRateLimitBurst=2000
EOF

echo "== daily backup (14 days) =="
install -d -o root -g root -m 0700 "$BK"
cat > /usr/local/sbin/archdesk-backup <<EOF
#!/bin/bash
# Consistent copy: redb commits are atomic; copy to a temp name, then rename.
set -euo pipefail
ts=\$(date +%Y%m%d-%H%M%S)
[ -f "$DB" ] || exit 0
cp --reflink=auto "$DB" "$BK/archdesk-\$ts.redb.tmp"
mv "$BK/archdesk-\$ts.redb.tmp" "$BK/archdesk-\$ts.redb"
find "$BK" -name 'archdesk-*.redb' -mtime +14 -delete
EOF
chmod 0750 /usr/local/sbin/archdesk-backup
cat > /etc/systemd/system/archdesk-backup.service <<'EOF'
[Unit]
Description=ArchDesk database backup

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/archdesk-backup
Nice=10
IOSchedulingClass=idle
EOF
cat > /etc/systemd/system/archdesk-backup.timer <<'EOF'
[Unit]
Description=Daily ArchDesk database backup

[Timer]
OnCalendar=*-*-* 04:20:00
RandomizedDelaySec=900
Persistent=true

[Install]
WantedBy=timers.target
EOF

echo "== healthcheck (every 2 min) =="
cat > /usr/local/sbin/archdesk-healthcheck <<'EOF'
#!/bin/bash
# Restarts archdesk-server when /healthz fails twice in a row.
if ! curl -fsS --max-time 5 http://127.0.0.1:8950/healthz >/dev/null; then
  sleep 5
  curl -fsS --max-time 5 http://127.0.0.1:8950/healthz >/dev/null || systemctl restart archdesk-server
fi
EOF
chmod 0750 /usr/local/sbin/archdesk-healthcheck
cat > /etc/systemd/system/archdesk-healthcheck.service <<'EOF'
[Unit]
Description=ArchDesk server healthcheck

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/archdesk-healthcheck
EOF
cat > /etc/systemd/system/archdesk-healthcheck.timer <<'EOF'
[Unit]
Description=ArchDesk server healthcheck timer

[Timer]
OnBootSec=2min
OnUnitActiveSec=2min

[Install]
WantedBy=timers.target
EOF

systemctl daemon-reload
systemctl enable --now archdesk-backup.timer archdesk-healthcheck.timer
systemctl restart archdesk-server
systemctl is-active archdesk-server
echo "== done: backups in $BK, timers: $(systemctl list-timers 'archdesk-*' --no-pager | grep -c archdesk) =="
