#!/bin/sh
# Live-LOAD sipp entrypoint: keep COUNT auto-answering UAs REGISTERed on the
# live FreeSWITCH and answering bridged INVITEs with 200 OK + PCMU SDP.
#
# Layout per user i (0-based): ext=BASE_EXT+i, uas listen port=BASE_SPORT+i,
# rtp slice=[BASE_RTP+10*i, BASE_RTP+10*i+9] (10 ports per UAS, no overlap).
#   - registrar: one-shot REGISTER loop (ephemeral source port; the Contact
#     pins the sibling UAS listen port). Refresh every 120s (expires 180s);
#     retry every 10s until the driver seeds the extension rows (403 first).
#   - uas: answer-hold loop on the pinned port (-m 1: one answered call,
#     then restart and wait for the next INVITE). Teardown authority is
#     FS-side (driver uuid_kill -> BYE); sipp never hangs up first.
# Per-user logs: /tmp/sipp_load_reg_<user>.log, /tmp/sipp_load_uas_<sport>.log.
#
# Env: FS_HOST (default `freeswitch`), FS_PORT (default 5060),
#   COUNT (default 50), BASE_EXT (default 2001), BASE_SPORT (default 5081),
#   BASE_RTP (default 6400), DOMAIN (default `live-b.local` — shared live
#   tenant; the farm isolates by extension RANGE, see the driver header for
#   why a second tenant is not seedable via public API),
#   SIP_PASS (default 1234, must match the driver's seeded extension pw),
#   REG_REFRESH_SECS (default 120), REG_RETRY_SECS (default 10).

set -u

FS_HOST="${FS_HOST:-freeswitch}"
FS_PORT="${FS_PORT:-5060}"
COUNT="${COUNT:-50}"
BASE_EXT="${BASE_EXT:-2001}"
BASE_SPORT="${BASE_SPORT:-5081}"
BASE_RTP="${BASE_RTP:-6400}"
DOMAIN="${DOMAIN:-live-b.local}"
SIP_PASS="${SIP_PASS:-1234}"
REG_REFRESH_SECS="${REG_REFRESH_SECS:-120}"
REG_RETRY_SECS="${REG_RETRY_SECS:-10}"

echo "live-load sipp: COUNT=$COUNT BASE_EXT=$BASE_EXT BASE_SPORT=$BASE_SPORT BASE_RTP=$BASE_RTP DOMAIN=$DOMAIN FS=$FS_HOST:$FS_PORT"

mk_reg() {
  # $1 = user, $2 = uas listen port
  sed -e "s/__USER__/$1/g" -e "s/__SPORT__/$2/g" \
      -e "s/__DOMAIN__/$DOMAIN/g" -e "s/__PASS__/$SIP_PASS/g" \
    /scenarios/register_N.xml.tpl > "/tmp/load_reg_$1.xml"
}

registrar_loop() {
  # $1 = user, $2 = uas listen port
  while true; do
    if timeout -s KILL 60 sipp "$FS_HOST:$FS_PORT" \
      -sf "/tmp/load_reg_$1.xml" -m 1 \
      -timeout 10s -timeout_error \
      >"/tmp/sipp_load_reg_$1.log" 2>&1; then
      sleep "$REG_REFRESH_SECS"
    else
      sleep "$REG_RETRY_SECS"
    fi
  done
}

uas_loop() {
  # $1 = uas listen port, $2/$3 = rtp range
  while true; do
    timeout -s KILL 300 sipp "$FS_HOST:$FS_PORT" \
      -sf /scenarios/uas_answer_hold.xml -p "$1" -m 1 \
      -min_rtp_port "$2" -max_rtp_port "$3" \
      -timeout 290s -timeout_error \
      >"/tmp/sipp_load_uas_$1.log" 2>&1
    sleep 2
  done
}

i=0
while [ "$i" -lt "$COUNT" ]; do
  user=$((BASE_EXT + i))
  sport=$((BASE_SPORT + i))
  rtp_lo=$((BASE_RTP + 10 * i))
  rtp_hi=$((rtp_lo + 9))
  mk_reg "$user" "$sport"
  registrar_loop "$user" "$sport" &
  uas_loop "$sport" "$rtp_lo" "$rtp_hi" &
  i=$((i + 1))
done

wait
