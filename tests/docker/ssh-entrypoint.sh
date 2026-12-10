#!/bin/sh
# Key-only sshd for the user `rover`, whose authorized key is
# $RROVER_FIXTURE_PUBKEY, and a Redis on 127.0.0.1:6399 (with requirepass
# when $RROVER_FIXTURE_PASSWORD is set). sshd is restarted if it is killed,
# so a test can cut the tunnel without stopping the container.
set -eu

: "${RROVER_FIXTURE_PUBKEY:?the fixture needs a public key}"
PASSWORD="${RROVER_FIXTURE_PASSWORD:-}"

ssh-keygen -A >/dev/null
id rover >/dev/null 2>&1 || adduser -D -s /bin/sh rover
# A locked account (`!`) can't log in even with a key; `*` only has no password.
echo 'rover:*' | chpasswd -e
install -d -m 700 -o rover -g rover /home/rover/.ssh
printf '%s\n' "$RROVER_FIXTURE_PUBKEY" > /home/rover/.ssh/authorized_keys
chown rover:rover /home/rover/.ssh/authorized_keys
chmod 600 /home/rover/.ssh/authorized_keys

cat > /etc/ssh/sshd_config <<'CONF'
Port 22
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
AllowTcpForwarding yes
AllowStreamLocalForwarding yes
X11Forwarding no
CONF

if [ -n "$PASSWORD" ]; then
    redis-server --bind 127.0.0.1 --port 6399 --daemonize yes --requirepass "$PASSWORD"
else
    redis-server --bind 127.0.0.1 --port 6399 --daemonize yes
fi

touch /data/ready
while true; do
    /usr/sbin/sshd -D -e || true
    sleep 0.2
done
