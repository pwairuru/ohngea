<?xml version="1.0" encoding="UTF-8"?>
<!-- Live-C one-shot REGISTER for __USER__ (templated by sipp-entrypoint.sh).
     The Contact pins the sibling UAS listener port (__SPORT__), NOT the
     ephemeral socket this one-shot sends from — so refreshes never steal
     the dialog port. Expires 180s; the entrypoint re-runs this every ~120s.
     Before the test seeds the extension row, FS answers 403 and this exits
     nonzero (the loop retries); after seeding it is 401 -> authed 200. -->
<scenario name="live-c-register-__USER__">
  <send retrans="500">
    <![CDATA[
      REGISTER sip:live-b.local SIP/2.0
      Via: SIP/2.0/[transport] [local_ip]:[local_port];branch=[branch]
      From: <sip:__USER__@live-b.local>;tag=[pid]reg[call_number]
      To: <sip:__USER__@live-b.local>
      Call-ID: [call_id]
      CSeq: 1 REGISTER
      Contact: <sip:__USER__@[local_ip]:__SPORT__>
      Expires: 180
      Max-Forwards: 70
      User-Agent: live-c-sipp
      Content-Length: 0
    ]]>
  </send>

  <recv response="401" auth="true" />

  <send retrans="500">
    <![CDATA[
      REGISTER sip:live-b.local SIP/2.0
      Via: SIP/2.0/[transport] [local_ip]:[local_port];branch=[branch]
      From: <sip:__USER__@live-b.local>;tag=[pid]reg[call_number]
      To: <sip:__USER__@live-b.local>
      Call-ID: [call_id]
      CSeq: 2 REGISTER
      Contact: <sip:__USER__@[local_ip]:__SPORT__>
      [authentication username=__USER__ password=1234]
      Expires: 180
      Max-Forwards: 70
      User-Agent: live-c-sipp
      Content-Length: 0
    ]]>
  </send>

  <recv response="200" />
</scenario>
