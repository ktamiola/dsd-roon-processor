#!/usr/bin/env bash
# One-time (re-runnable) setup of the SMB drop folder for room-correction
# files, plus mDNS discovery so the server shows up in Finder's sidebar.
#
#   sudo deploy/setup-share.sh
#
# Creates /srv/dsd-engine/inbox (guest-writable from 192.168.0.x only, forced
# to dsdengine:audio) and exposes /etc/dsd-engine/filters read-only.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
  echo "run with sudo" >&2
  exit 1
fi

HERE="$(cd "$(dirname "$0")" && pwd)"

echo "=== packages"
export DEBIAN_FRONTEND=noninteractive
apt-get install -y --no-install-recommends samba smbclient avahi-daemon >/dev/null

echo "=== inbox directory"
install -d -o dsdengine -g audio -m 2775 /srv/dsd-engine /srv/dsd-engine/inbox /srv/dsd-engine/inbox/Imported

echo "=== smb.conf"
if [ -f /etc/samba/smb.conf ] && ! cmp -s "$HERE/samba/smb.conf" /etc/samba/smb.conf; then
  cp -p /etc/samba/smb.conf "/etc/samba/smb.conf.bak.$(date +%Y%m%d%H%M%S)"
  echo "existing /etc/samba/smb.conf backed up alongside it"
fi
install -m644 "$HERE/samba/smb.conf" /etc/samba/smb.conf
testparm -s >/dev/null

echo "=== avahi service (Finder sidebar)"
cat > /etc/avahi/services/smb.service <<'EOF'
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name replace-wildcards="yes">%h</name>
  <service>
    <type>_smb._tcp</type>
    <port>445</port>
  </service>
  <service>
    <type>_device-info._tcp</type>
    <port>0</port>
    <txt-record>model=RackMac</txt-record>
  </service>
</service-group>
EOF

echo "=== services"
# No NetBIOS: smbd only (SMB2/3 on 445) + avahi for discovery.
systemctl disable --now nmbd >/dev/null 2>&1 || true
systemctl enable --now smbd avahi-daemon >/dev/null
systemctl restart smbd avahi-daemon

echo "=== verify"
smbclient -N -L localhost 2>/dev/null | grep -E "dsd-(inbox|profiles)" || {
  echo "shares not visible!" >&2
  exit 1
}
ADDR="$(hostname -I 2>/dev/null | awk '{print $1}')"
echo "OK: connect from Finder with  Cmd+K  ->  smb://${ADDR:-<server-ip>}/dsd-inbox  (or smb://$(hostname).local)"
