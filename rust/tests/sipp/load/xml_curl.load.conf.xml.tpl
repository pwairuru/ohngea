<!-- LOAD-STACK credential override TEMPLATE (T9): byte-identical to stock
     autoload_configs/xml_curl.conf.xml EXCEPT gateway-credentials, which must
     be the live-stack rotation value instead of factory ClueCon (the release
     API refuses ClueCon Basic auth — A1 fail-closed gate — so stock creds 401
     every directory/dialplan/configuration fetch). Generate the real file
     (gitignored by policy — it carries the live secret, NEVER commit it):
       sed "s/__FS_XML_PASSWORD__/$FS_XML_PASSWORD/" \
         xml_curl.load.conf.xml.tpl > xml_curl.load.conf.xml
     Mounted over the stock path by rust/live-load.compose.yml; EFFECTIVE ONLY
     under the overlay. TEMPORARY: remove this mount when the operator performs
     the permanent Integration-TODO rotation (strong creds in the base confs
     + env). -->
<configuration name="xml_curl.conf" description="cURL XML Gateway">
  <bindings>
    <binding name="ohngea">
      <param name="gateway-url" value="http://api:8000/api/internal/freeswitch/xml" bindings="directory|dialplan|configuration|languages"/>
      <param name="gateway-credentials" value="freeswitch:__FS_XML_PASSWORD__"/>
      <param name="auth-scheme" value="basic"/>
      <param name="disable-100-continue" value="true"/>
      <param name="timeout" value="10"/>
    </binding>
  </bindings>
</configuration>
