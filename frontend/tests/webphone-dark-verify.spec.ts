import { test, expect } from "@playwright/test";
const DOMAIN="test.example.com", USER="admin", PASS="admin";
async function login(page:any){
  const res=await page.request.post("/api/v1/auth/login",{data:{username:USER,password:PASS,domain:DOMAIN}});
  const j=await res.json();
  const payload=JSON.parse(Buffer.from(j.access_token.split(".")[1],"base64").toString());
  await page.addInitScript(({tok,did}:any)=>{
    localStorage.setItem("token",tok);
    localStorage.setItem("domain_id",did);
    localStorage.setItem("theme","dark");
    document.documentElement.classList.add("dark");
  },{tok:j.access_token,did:payload.domain_id});
  return payload;
}
test("DevicePicker respects dark theme", async ({page, context})=>{
  await context.grantPermissions(["microphone"]);
  // inject real config so Settings shows DevicePicker (isConfigured true)
  const res=await page.request.post("/api/v1/auth/login",{data:{username:"admin",password:"admin",domain:"test.example.com"}});
  const j=await res.json();
  const payload=JSON.parse(Buffer.from(j.access_token.split(".")[1],"base64").toString());
  const cfgKey=`webphone:cfg:${payload.domain_id}:${payload.sub}`;
  const cfg={sip_uri:`sip:1001@test.example.com`, wss_url:"ws://localhost:5066", auth_user:"1001", password:"1234", display_name:"1001"};
  await page.addInitScript(({tok,did,cfgKey,cfg}:any)=>{
    localStorage.setItem("token",tok);
    localStorage.setItem("domain_id",did);
    localStorage.setItem("theme","dark");
    localStorage.setItem(cfgKey, JSON.stringify(cfg));
  },{tok:j.access_token,did:payload.domain_id,cfgKey,cfg});
  await page.goto("/");
  await page.waitForTimeout(800);
  await page.evaluate(()=>{ document.documentElement.classList.add("dark"); });
  // open dock
  const dock=page.getByTestId("webphone-dock");
  await expect(dock).toBeVisible({timeout:8000});
  await dock.getByTestId("dock-expand").click({ force: true });
  await expect(page.locator('[role="dialog"]')).toBeVisible({timeout:8000});
  await page.getByRole("tab",{name:"Settings"}).click();
  await page.waitForTimeout(500);
  const inputSel=page.getByTestId("device-input-select");
  const outputSel=page.getByTestId("device-output-select");
  await expect(inputSel).toBeVisible({timeout:8000});
  await expect(outputSel).toBeVisible();
  // check classes contain bg-background and border-input and text-foreground
  const inputClass=await inputSel.getAttribute("class")||"";
  const outputClass=await outputSel.getAttribute("class")||"";
  console.log("inputClass",inputClass);
  console.log("outputClass",outputClass);
  expect(inputClass).toContain("bg-background");
  expect(inputClass).toContain("text-foreground");
  expect(inputClass).toContain("border-input");
  expect(outputClass).toContain("bg-background");
  expect(outputClass).toContain("text-foreground");
  // check computed background in dark mode is dark (approx rgb 10,10,15 or similar for hsl 240 6% 4%)
  const bg=await inputSel.evaluate((el)=> getComputedStyle(el).backgroundColor);
  const color=await inputSel.evaluate((el)=> getComputedStyle(el).color);
  console.log("bg",bg,"color",color);
  // dark bg should not be white (255,255,255)
  expect(bg).not.toBe("rgb(255, 255, 255)");
  expect(bg).not.toBe("rgba(0, 0, 0, 0)");
  // also check ext-select in config form when unconfigured (need to test light vs dark for ext-select)
  // ext-select is in Settings when unconfigured, but we are configured? For unconfigured we need to clear config
  await page.evaluate(()=>{
    const tok=localStorage.getItem("token");
    if(tok){
      const payload=JSON.parse(atob(tok.split(".")[1]));
      const key=`webphone:cfg:${payload.domain_id}:${payload.sub}`;
      localStorage.removeItem(key);
    }
  });
  await page.reload();
  await page.waitForTimeout(800);
  await page.evaluate(()=>{ localStorage.setItem("theme","dark"); document.documentElement.classList.add("dark"); });
  await dock.getByTestId("dock-expand").click({ force: true }).catch(()=>{});
  await page.waitForTimeout(500);
  // ext-select may be visible if auth_mode both and not configured
  const extSel=page.getByTestId("ext-select");
  if(await extSel.isVisible().catch(()=>false)){
    const extClass=await extSel.getAttribute("class")||"";
    console.log("extClass",extClass);
    expect(extClass).toContain("bg-background");
    expect(extClass).toContain("text-foreground");
    const extBg=await extSel.evaluate((el)=> getComputedStyle(el).backgroundColor);
    console.log("extBg",extBg);
    expect(extBg).not.toBe("rgb(255, 255, 255)");
  } else {
    console.log("ext-select not visible, skipping");
  }
});
test("full sip phone features still work after dark fix", async ({page, context})=>{
  // Live SIP registration needs a real FreeSWITCH WSS on :5066 with mailbox
  // 1001/1234; default runs skip so the E2E gate does not depend on external
  // telephony services. Set E2E_LIVE_SIP=1 in a live FS environment.
  test.skip(process.env.E2E_LIVE_SIP !== "1", "requires live FreeSWITCH WSS on :5066");
  await context.grantPermissions(["microphone"]);
  const res=await page.request.post("/api/v1/auth/login",{data:{username:USER,password:PASS,domain:DOMAIN}});
  const j=await res.json();
  const payload=JSON.parse(Buffer.from(j.access_token.split(".")[1],"base64").toString());
  const cfgKey=`webphone:cfg:${payload.domain_id}:${payload.sub}`;
  const histKey=`webphone:history:${payload.domain_id}:${payload.sub}`;
  const cfg={sip_uri:`sip:1001@${DOMAIN}`, wss_url:"ws://localhost:5066", auth_user:"1001", password:"1234", display_name:"1001"};
  await page.addInitScript(({tok,did,cfgKey,cfg,histKey}:any)=>{
    localStorage.setItem("token",tok);
    localStorage.setItem("domain_id",did);
    localStorage.setItem(cfgKey, JSON.stringify(cfg));
    localStorage.removeItem(histKey);
  },{tok:j.access_token,did:payload.domain_id,cfgKey,cfg,histKey});
  await page.goto("/");
  await page.waitForTimeout(2500);
  const dot=page.getByTestId("webphone-dock-dot");
  await expect.poll(async()=>await dot.getAttribute("class")||"",{timeout:20000}).toMatch(/green/);
  console.log("registered green");
  // open dock
  await page.getByTestId("webphone-dock").getByTestId("dock-expand").click();
  await expect(page.getByTestId("webphone-dialpad")).toBeVisible({timeout:8000});
  // dialpad
  const dial=page.getByTestId("dial-input");
  await expect(dial).toBeVisible();
  await dial.fill("1002");
  await expect(page.getByTestId("call-btn")).toBeEnabled();
  // history - wait for panel to settle
  await page.waitForTimeout(500);
  await page.getByRole("tab",{name:"History"}).click();
  await page.waitForTimeout(500);
  await expect(page.getByTestId("history-list")).toBeVisible({timeout:8000});
  // contacts
  await page.getByRole("tab",{name:"Contacts"}).click();
  await page.waitForTimeout(500);
  await expect(page.getByTestId("contacts-list")).toBeVisible({timeout:8000});
  await expect(page.getByTestId("contacts-search")).toBeVisible();
  // device picker
  await page.getByRole("tab",{name:"Settings"}).click();
  await page.waitForTimeout(500);
  await expect(page.getByTestId("device-picker")).toBeVisible({timeout:5000});
  await expect(page.getByTestId("device-input-select")).toBeVisible();
  await expect(page.getByTestId("device-output-select")).toBeVisible();
  // shortcuts Ctrl+K
  await page.getByRole("tab",{name:"Dialpad"}).click();
  await page.waitForTimeout(300);
  await page.keyboard.press("Control+k");
  await expect(dial).toBeFocused({timeout:3000});
  // /phone page
  await page.goto("/phone");
  await expect(page.getByTestId("phone-page")).toBeVisible({timeout:8000});
  await expect(page.getByTestId("webphone-panel")).toBeVisible();
});
