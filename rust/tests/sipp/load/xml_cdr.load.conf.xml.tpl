<?xml version="1.0" encoding="utf-8"?>
<!-- LOAD-STACK credential override TEMPLATE (T9): byte-identical to stock
     autoload_configs/xml_cdr.conf.xml EXCEPT the userinfo password, which must
     be the live-stack rotation value instead of factory ClueCon (the release
     API refuses ClueCon Basic auth — A1 fail-closed gate — so stock creds 401
     every directory fetch and CDR post). Generate the real file (gitignored by
     policy — it carries the live secret, NEVER commit it):
       sed "s/__FS_XML_PASSWORD__/$FS_XML_PASSWORD/" \
         xml_cdr.load.conf.xml.tpl > xml_cdr.load.conf.xml
     Mounted over the stock path by rust/live-load.compose.yml; EFFECTIVE ONLY
     under the overlay. TEMPORARY: remove these mounts when the operator
     performs the permanent Integration-TODO rotation (strong creds in the base
     confs + env). -->
<configuration name="xml_cdr.conf" description="XML CDR POST to Ohngea PBX">
  <settings>
    <!-- mod_xml_cdr sends no auth headers; userinfo becomes Basic auth,
         matching gateway-credentials in xml_curl.conf.xml (load-stack
         rotation — see header). The import endpoint rejects
         credential-less posts with 401. -->
    <param name="url" value="http://freeswitch:__FS_XML_PASSWORD__@api:8000/api/v1/cdr/import"/>
    <param name="encode" value="false"/>
    <param name="leg" value="both"/>
    <param name="log-dir" value=""/>
    <param name="err-log-dir" value="/tmp"/>
  </settings>
</configuration>
