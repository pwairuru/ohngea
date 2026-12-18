#!/bin/sh
# Generate the live-stack FreeSWITCH credential confs from .env.
# The release API fail-closes on factory ClueCon credentials, so the stock
# confs can never authenticate: these generated copies (all git-ignored)
# carry FS_XML_PASSWORD / FS_ESL_PASSWORD and are mounted over the stock
# files by rust/docker-compose.creds.yml.
#
# Usage (from repo root):
#   sh rust/setup-fs-creds.sh
#
# Regenerate whenever FS_XML_PASSWORD or FS_ESL_PASSWORD changes, then
#   docker compose --env-file .env -f rust/live-compose.yml \
#     -f rust/docker-compose.frontend.yml -f rust/docker-compose.creds.yml \
#     up -d --force-recreate freeswitch
set -eu
umask 077
cd "$(dirname "$0")"

ENV_FILE="../.env"
if [ ! -f "$ENV_FILE" ]; then
  echo "missing ../.env (copy ../.env.example first)" >&2
  exit 1
fi
# shellcheck disable=SC1091
. "$ENV_FILE"

: "${FS_XML_PASSWORD:?set FS_XML_PASSWORD in .env (openssl rand -hex 32)}"
: "${FS_ESL_PASSWORD:?set FS_ESL_PASSWORD in .env (openssl rand -hex 32)}"
case "$FS_XML_PASSWORD" in
ClueCon | CHANGE_ME | "") echo "refusing factory/placeholder FS_XML_PASSWORD" >&2; exit 1 ;;
esac
case "$FS_ESL_PASSWORD" in
ClueCon | CHANGE_ME | "") echo "refusing factory/placeholder FS_ESL_PASSWORD" >&2; exit 1 ;;
esac

# These secrets end up in XML attributes and URL userinfo; whitespace,
# control chars, '/', and '\' would corrupt the generated confs. XML
# metacharacters (& < > " ') are escaped below instead of rejected.
validate_secret() {
  _name=$1
  _val=$2
  if printf '%s' "$_val" | grep -q '[[:space:][:cntrl:]/]' || \
     printf '%s' "$_val" | grep -q '\\'; then
    echo "refusing $_name: whitespace, control chars, '/', or '\\' are not allowed" >&2
    exit 1
  fi
}
validate_secret FS_XML_PASSWORD "$FS_XML_PASSWORD"
validate_secret FS_ESL_PASSWORD "$FS_ESL_PASSWORD"

xml_escape() {
  printf '%s' "$1" | sed \
    -e 's/&/\&amp;/g' \
    -e 's/</\&lt;/g' \
    -e 's/>/\&gt;/g' \
    -e 's/"/\&quot;/g' \
    -e "s/'/\&apos;/g"
}

# Literal (not regex) placeholder replacement via awk ENVIRON values so '&'
# and backslashes in secrets are never interpreted by sed/awk replacement
# syntax. Writes a same-dir temp file, chmods it, then atomically renames.
render_literal() {
  _src=$1
  _dest=$2
  _search=$3
  _replace=$4
  _mode=${5:-600}
  _tmp=$(mktemp "${_dest}.tmp.XXXXXX")
  if ! SEARCH="$_search" REPLACE="$_replace" awk '
    BEGIN { s = ENVIRON["SEARCH"]; r = ENVIRON["REPLACE"] }
    {
      out = ""
      line = $0
      while ((i = index(line, s)) > 0) {
        out = out substr(line, 1, i - 1) r
        line = substr(line, i + length(s))
      }
      print out line
    }' "$_src" >"$_tmp"; then
    rm -f "$_tmp"
    echo "failed to render $_dest" >&2
    exit 1
  fi
  chmod "$_mode" "$_tmp"
  mv -f "$_tmp" "$_dest"
}

LOAD=tests/sipp/load
mkdir -p "$LOAD"
XML_PASSWORD_XML=$(xml_escape "$FS_XML_PASSWORD")
render_literal "$LOAD/xml_curl.load.conf.xml.tpl" "$LOAD/xml_curl.load.conf.xml" \
  "__FS_XML_PASSWORD__" "$XML_PASSWORD_XML"
render_literal "$LOAD/xml_cdr.load.conf.xml.tpl" "$LOAD/xml_cdr.load.conf.xml" \
  "__FS_XML_PASSWORD__" "$XML_PASSWORD_XML"
ESL_PASSWORD_XML=$(xml_escape "$FS_ESL_PASSWORD")
render_literal ../docker/freeswitch/conf/autoload_configs/event_socket.conf.xml \
  "$LOAD/event_socket.load.conf.xml" \
  'value="ClueCon"' "value=\"${ESL_PASSWORD_XML}\""
echo "wrote $LOAD/xml_curl.load.conf.xml $LOAD/xml_cdr.load.conf.xml $LOAD/event_socket.load.conf.xml"

# Stamp the host LAN IP into the static Sofia profiles (ext signaling +
# media address), only while the committed __LAN_IP__ placeholder is still
# present. An already-stamped/customized sofia.conf.xml is left untouched so
# a differing .env LAN_IP never rewrites a hardcoded address.
: "${LAN_IP:?set LAN_IP in .env to the host LAN IP phones use (e.g. 192.168.100.139)}"
if ! printf '%s' "$LAN_IP" | grep -Eq '^[0-9A-Fa-f:.]+$'; then
  echo "refusing LAN_IP: expected an IPv4/IPv6 address literal" >&2
  exit 1
fi
SOFIA=../docker/freeswitch/conf/autoload_configs/sofia.conf.xml
if grep -q '__LAN_IP__' "$SOFIA"; then
  _sofia_mode=$(stat -c '%a' "$SOFIA" 2>/dev/null || stat -f '%Lp' "$SOFIA" 2>/dev/null || printf '644')
  render_literal "$SOFIA" "$SOFIA" "__LAN_IP__" "$(xml_escape "$LAN_IP")" "$_sofia_mode"
  echo "stamped LAN_IP=$LAN_IP into $SOFIA"
else
  echo "no __LAN_IP__ placeholder in $SOFIA; leaving existing ext IP unchanged"
fi
