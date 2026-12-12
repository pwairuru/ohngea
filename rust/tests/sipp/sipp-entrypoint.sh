#!/bin/sh
# Live-C sipp entrypoint: keep 1001/1002 REGISTERed on the live FreeSWITCH
# and answer bridged INVITEs with 200 OK + PCMU SDP.
#
# Layout per user (ports must not collide):
#   - registrar: one-shot REGISTER loop (ephemeral source port; the Contact
#     pins the sibling UAS listen port). Refresh every 120s (expires 180s);
#     retry every 10s until the test seeds the extension rows (403 first).
#   - uas: answer loop on the pinned port (-m 1: one answered call, then
#     restart and wait for the next INVITE).
#
# Env: FS_HOST (default `freeswitch`), FS_PORT (default 5060).

set -u

FS_HOST="${FS_HOST:-freeswitch}"
FS_PORT="${FS_PORT:-5060}"

mk_reg() {
  # $1 = user, $2 = uas listen port
  sed -e "s/__USER__/$1/g" -e "s/__SPORT__/$2/g" \
    /scenarios/register.xml.tpl > "/tmp/reg_$1.xml"
}

registrar_loop() {
  # $1 = user, $2 = uas listen port
  while true; do
    if timeout -s KILL 60 sipp "$FS_HOST:$FS_PORT" \
      -sf "/tmp/reg_$1.xml" -m 1 \
      -timeout 10s -timeout_error \
      >/tmp/sipp_reg_$1.log 2>&1; then
      sleep 120
    else
      sleep 10
    fi
  done
}

uas_loop() {
  # $1 = uas listen port, $2/$3 = rtp range
  while true; do
    timeout -s KILL 300 sipp "$FS_HOST:$FS_PORT" \
      -sf /scenarios/uas_answer.xml -p "$1" -m 1 \
      -min_rtp_port "$2" -max_rtp_port "$3" \
      -timeout 290s -timeout_error \
      >"/tmp/sipp_uas_$1.log" 2>&1
    sleep 2
  done
}

mk_reg 1001 5071
mk_reg 1002 5072

registrar_loop 1001 5071 &
registrar_loop 1002 5072 &
uas_loop 5071 6200 6210 &
uas_loop 5072 6220 6230 &

wait
