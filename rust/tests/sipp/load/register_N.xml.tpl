<?xml version="1.0" encoding="UTF-8"?>
<!-- Live-LOAD one-shot REGISTER for __USER__ (rendered per user by
     sipp-load-entrypoint.sh from COUNT/BASE_EXT/BASE_SPORT/DOMAIN/SIP_PASS).
     Placeholders: __USER__ (extension), __SPORT__ (sibling UAS listen port
     pinned in Contact — refreshes never steal the dialog port), __DOMAIN__
     (SIP tenant domain — live-b.local on the shared live stack, e.g. a
     dedicated domain if seedable), __PASS__ (seeded ext pw).
     Expires 180s; the entrypoint re-runs this every ~120s. Before the driver
     seeds the extension row, FS answers 403 and this exits nonzero (the
     loop retries every 10s); after seeding it is 401 -> authed 200. -->
<scenario name="live-load-register-__USER__">
  <send retrans="500">
    <![CDATA[
      REGISTER sip:__DOMAIN__ SIP/2.0
      Via: SIP/2.0/[transport] [local_ip]:[local_port];branch=[branch]
      From: <sip:__USER__@__DOMAIN__>;tag=[pid]reg[call_number]
      To: <sip:__USER__@__DOMAIN__>
      Call-ID: [call_id]
      CSeq: 1 REGISTER
      Contact: <sip:__USER__@[local_ip]:__SPORT__>
      Expires: 180
      Max-Forwards: 70
      User-Agent: live-load-sipp
      Content-Length: 0
    ]]>
  </send>

  <recv response="401" auth="true" />

  <send retrans="500">
    <![CDATA[
      REGISTER sip:__DOMAIN__ SIP/2.0
      Via: SIP/2.0/[transport] [local_ip]:[local_port];branch=[branch]
      From: <sip:__USER__@__DOMAIN__>;tag=[pid]reg[call_number]
      To: <sip:__USER__@__DOMAIN__>
      Call-ID: [call_id]
      CSeq: 2 REGISTER
      Contact: <sip:__USER__@[local_ip]:__SPORT__>
      [authentication username=__USER__ password=__PASS__]
      Expires: 180
      Max-Forwards: 70
      User-Agent: live-load-sipp
      Content-Length: 0
    ]]>
  </send>

  <recv response="200" />
</scenario>
