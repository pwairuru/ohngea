import "@testing-library/jest-dom/vitest";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor, fireEvent, act } from "@testing-library/react";
import { WebPhoneProvider, useWebPhone, validateWssUrl, isValidDialDestination } from "../../context/WebPhoneContext";
import { WebPhoneContext } from "../../context/WebPhoneContext";
import { WebPhoneButton } from "./WebPhoneButton";
import { WebPhonePopup } from "./WebPhonePopup";
import { apiFetch } from "../../lib/api";

const sipState = vi.hoisted(() => ({ lastUA: null as any }));

vi.mock("sip.js", () => ({
  UserAgent: class { static makeURI(s: string){return s} constructor(_o:any){ sipState.lastUA = this; } start=vi.fn(()=>Promise.resolve()); stop=vi.fn(); delegate:any={}; },
  Registerer: class { state="Initial"; constructor(_a:any){} register=vi.fn(()=>Promise.resolve()); unregister=vi.fn(); stateChange=new (class{addListener(){}}); },
  SessionState: { Initial: "Initial", Establishing:"Establishing", Established:"Established", Terminated:"Terminated" },
  Inviter: class { state="Initial"; constructor(_a:any,_b:any,_c:any){} invite=vi.fn(()=>Promise.resolve()); stateChange=new (class{addListener(){}}); },
}));

vi.mock("../../lib/api", async () => {
  const actual = await vi.importActual("../../lib/api") as any;
  return {
    ...actual,
    apiFetch: vi.fn((path: string, opts?: any) => {
      if (path.includes("/webrtc_settings")) return Promise.resolve({ enabled: true, auth_mode: "both", wss_url: "wss://pbx.example.com/wss", ice_servers: [] });
      if (path.includes("/extensions")) return Promise.resolve({ data: [{ extension_uuid: "u1", extension: "1001", effective_caller_id_name: "Alice" }, { extension_uuid: "u2", extension: "1002", effective_caller_id_name: "Bob" }] });
      if (path === "/webrtc/credentials") return Promise.resolve({ sip_uri: "sip:1001@example.com", wss_url: "wss://pbx.example.com/wss", auth_user: "1001", password: "secret" });
      return Promise.resolve({});
    }),
  };
});

function Probe(){ const {registrationState}=useWebPhone(); return <span data-testid="reg">{registrationState}</span>; }

describe("WebPhoneContext", ()=>{
  it("starts unconfigured when no localStorage", async()=>{
    localStorage.clear();
    render(<WebPhoneProvider><Probe/></WebPhoneProvider>);
    expect(screen.getByTestId("reg").textContent).toBe("unconfigured");
  });
  it("exposes connect", async()=>{
    localStorage.clear();
    render(<WebPhoneProvider><Probe/></WebPhoneProvider>);
    // connect not called yet still unconfigured
    expect(screen.getByTestId("reg").textContent).toBe("unconfigured");
  });
});

describe("WebPhoneButton", ()=>{
  it("shows green dot when registered", async()=>{
    const Wrapper=({state}:{state:any})=>(
      <WebPhoneContext.Provider value={{registrationState:state, registrationError:null, callState:"idle", currentSession:null, config:null, isMuted:false,isHeld:false, connect:async()=>{}, disconnect:async()=>{}, call:async()=>{}, hangup:async()=>{}, answer:async()=>{}, reject:async()=>{}, mute:()=>{}, hold:()=>{}, sendDTMF:()=>{}, duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhoneButton onOpen={()=>{}} />
      </WebPhoneContext.Provider>
    );
    const {rerender}=render(<Wrapper state="registered"/>);
    expect(screen.getByTestId("webphone-registration-dot").className).toContain("bg-green-500");
    rerender(<Wrapper state="failed"/>);
    expect(screen.getByTestId("webphone-registration-dot").className).toContain("bg-red-500");
    rerender(<Wrapper state="connecting"/>);
    expect(screen.getByTestId("webphone-registration-dot").className).toContain("bg-yellow-500");
  });
});

describe("WebPhonePopup", ()=>{
  beforeEach(()=>{
    localStorage.clear();
    const payload = { domain_id: "test-domain", sub: "test-user" };
    const token = `h.${btoa(JSON.stringify(payload))}.s`;
    localStorage.setItem("token", token);
    localStorage.setItem("domain_id", "test-domain");
    vi.clearAllMocks();
  });

  it("shows config form when unconfigured and dialpad when configured", async()=>{
    const UnconfiguredWrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"unconfigured", registrationError:null, callState:"idle", currentSession:null, config:null, isMuted:false,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:vi.fn(async()=>{}), hangup:vi.fn(async()=>{}), answer:vi.fn(async()=>{}), reject:vi.fn(async()=>{}), mute:vi.fn(), hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    const {unmount} = render(<UnconfiguredWrapper/>);
    expect(await screen.findByTestId("webphone-config-form")).toBeInTheDocument();
    expect(screen.queryByTestId("webphone-dialpad")).not.toBeInTheDocument();
    unmount();

    const ConfiguredWrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"registered", registrationError:null, callState:"idle", currentSession:null, config:{sip_uri:"sip:1001@example.com", wss_url:"wss://pbx.example.com/wss", auth_user:"1001", password:"secret"}, isMuted:false,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:vi.fn(async()=>{}), hangup:vi.fn(async()=>{}), answer:vi.fn(async()=>{}), reject:vi.fn(async()=>{}), mute:vi.fn(), hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    render(<ConfiguredWrapper/>);
    expect(await screen.findByTestId("webphone-dialpad")).toBeInTheDocument();
    expect(screen.queryByTestId("webphone-config-form")).not.toBeInTheDocument();
  });

  it("config form validates wss_url", async()=>{
    const Wrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"unconfigured", registrationError:null, callState:"idle", currentSession:null, config:null, isMuted:false,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:vi.fn(async()=>{}), hangup:vi.fn(async()=>{}), answer:vi.fn(async()=>{}), reject:vi.fn(async()=>{}), mute:vi.fn(), hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    render(<Wrapper/>);
    await screen.findByTestId("webphone-config-form");
    // switch to Custom SIP to show wss input (auth_mode both -> button)
    const customBtn = await screen.findByText("Custom SIP");
    fireEvent.click(customBtn);
    // find wss input by placeholder
    const wssInput = screen.getByPlaceholderText("wss://pbx.example.com/wss");
    fireEvent.change(wssInput, {target:{value:"http://bad.example.com"}});
    const saveBtn = screen.getByTestId("save-register");
    fireEvent.click(saveBtn);
    expect(await screen.findByText(/WSS URL must start with wss:\/\//i)).toBeInTheDocument();
    // URL parser rejects query-string host confusion and non-exact hostnames
    fireEvent.change(wssInput, {target:{value:"ws://evil?localhost"}});
    fireEvent.click(saveBtn);
    expect(await screen.findByText(/ws:\/\/ only allowed for localhost/i)).toBeInTheDocument();
    fireEvent.change(wssInput, {target:{value:"ws://localhost.evil.com:5066"}});
    fireEvent.click(saveBtn);
    expect(await screen.findByText(/ws:\/\/ only allowed for localhost/i)).toBeInTheDocument();
    // exact loopback host is accepted (connect is stubbed)
    fireEvent.change(wssInput, {target:{value:"ws://localhost:5066"}});
    fireEvent.click(saveBtn);
    await waitFor(() => expect(screen.queryByText(/ws:\/\/ only allowed for localhost/i)).not.toBeInTheDocument());
  });

  it("shows incoming banner with Answer/Reject and dialpad grid/call controls", async()=>{
    const answer = vi.fn(async()=>{}); const reject = vi.fn(async()=>{}); const callFn = vi.fn(async()=>{}); const hangup = vi.fn(async()=>{}); const muteFn = vi.fn();
    const Wrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"registered", registrationError:null, callState:"incoming", currentSession:{} as any, config:{sip_uri:"sip:1001@example.com", wss_url:"wss://pbx.example.com/wss", auth_user:"1001", password:"secret"}, isMuted:false,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:callFn, hangup, answer, reject, mute:muteFn, hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    render(<Wrapper/>);
    expect(await screen.findByTestId("incoming-banner")).toBeInTheDocument();
    expect(screen.getByText("Answer")).toBeInTheDocument();
    expect(screen.getByText("Reject")).toBeInTheDocument();
    fireEvent.click(screen.getByText("Answer"));
    expect(answer).toHaveBeenCalled();
    // dialpad
    expect(screen.getByTestId("webphone-dialpad")).toBeInTheDocument();
    expect(screen.getByTestId("dial-input")).toBeInTheDocument();
    expect(screen.getByTestId("hangup-btn")).toBeInTheDocument();
    // mute visible when not idle (incoming qualifies)
    expect(screen.getByText("Mute")).toBeInTheDocument();
    fireEvent.click(screen.getByText("Mute"));
    expect(muteFn).toHaveBeenCalledWith(true);
  });

  it("dialpad grid appends digits and call/hangup toggles", async()=>{
    const callFn = vi.fn(async()=>{}); const hangup = vi.fn(async()=>{});
    const IdleWrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"registered", registrationError:null, callState:"idle", currentSession:null, config:{sip_uri:"sip:1001@example.com", wss_url:"wss://pbx.example.com/wss", auth_user:"1001", password:"secret"}, isMuted:false,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:callFn, hangup, answer:vi.fn(async()=>{}), reject:vi.fn(async()=>{}), mute:vi.fn(), hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    const {unmount} = render(<IdleWrapper/>);
    const dialInput = await screen.findByTestId("dial-input") as HTMLInputElement;
    fireEvent.click(screen.getByText("1"));
    fireEvent.click(screen.getByText("2"));
    expect(dialInput.value).toBe("12");
    // call button disabled when empty? now has value, should be enabled
    const callBtn = screen.getByTestId("call-btn");
    expect(callBtn).not.toBeDisabled();
    fireEvent.click(callBtn);
    expect(callFn).toHaveBeenCalledWith("12");
    unmount();

    const ActiveWrapper = ()=>(
      <WebPhoneContext.Provider value={{registrationState:"registered", registrationError:null, callState:"confirmed", currentSession:{} as any, config:{sip_uri:"sip:1001@example.com", wss_url:"wss://pbx.example.com/wss", auth_user:"1001", password:"secret"}, isMuted:true,isHeld:false, connect:vi.fn(async()=>{}), disconnect:vi.fn(async()=>{}), call:callFn, hangup, answer:vi.fn(async()=>{}), reject:vi.fn(async()=>{}), mute:vi.fn(), hold:vi.fn(), sendDTMF:vi.fn(), duration:0, remoteAudioRef:{current:null} as any, history: [], contacts: [], addHistory: vi.fn(), clearHistory: vi.fn(), getHistoryKey: ()=>null}}>
        <WebPhonePopup open onOpenChange={()=>{}} />
      </WebPhoneContext.Provider>
    );
    render(<ActiveWrapper/>);
    expect(await screen.findByTestId("hangup-btn")).toBeInTheDocument();
    expect(screen.getByText("Unmute")).toBeInTheDocument();
  });
});

function SecurityProbe({cfg, callDest, onCallError}:{cfg:any; callDest:string; onCallError:(msg:string)=>void}){
  const {connect, disconnect, call, registrationState, registrationError} = useWebPhone();
  return (
    <>
      <span data-testid="sec-reg">{registrationState}</span>
      <span data-testid="sec-err">{registrationError || ""}</span>
      <button onClick={()=>void connect(cfg)}>do-connect</button>
      <button onClick={()=>void disconnect()}>do-disconnect</button>
      <button onClick={()=>{ void call(callDest).catch((e:any)=> onCallError(e?.message || String(e))); }}>do-call</button>
    </>
  );
}

function CallStateProbe({cfg}:{cfg:any}){
  const {connect, hangup, callState, registrationState} = useWebPhone();
  return (
    <>
      <span data-testid="call-state">{callState}</span>
      <span data-testid="call-reg">{registrationState}</span>
      <button onClick={()=>void connect(cfg)}>call-connect</button>
      <button onClick={()=>void hangup()}>call-hangup</button>
    </>
  );
}

describe("WebPhone security validation", ()=>{
  beforeEach(()=>{
    localStorage.clear();
    sessionStorage.clear();
    const payload = { domain_id: "test-domain", sub: "test-user" };
    const token = `h.${btoa(JSON.stringify(payload))}.s`;
    localStorage.setItem("token", token);
    localStorage.setItem("domain_id", "test-domain");
    sipState.lastUA = null;
  });

  it("validates WSS URLs with exact loopback exception", ()=>{
    expect(validateWssUrl("wss://pbx.example.com/wss")).toBeNull();
    expect(validateWssUrl("ws://localhost:5066")).toBeNull();
    expect(validateWssUrl("ws://127.0.0.1:5066")).toBeNull();
    expect(validateWssUrl("ws://[::1]:5066")).toBeNull();
    expect(validateWssUrl("http://pbx.example.com")).toMatch(/WSS URL must start with wss:\/\//i);
    expect(validateWssUrl("ws://evil?localhost")).toMatch(/only allowed for localhost/i);
    expect(validateWssUrl("ws://localhost.evil.com:5066")).toMatch(/only allowed for localhost/i);
    expect(validateWssUrl("")).toBe("WSS URL is required");
  });

  it("validates dial destinations", ()=>{
    expect(isValidDialDestination("1001")).toBe(true);
    expect(isValidDialDestination("+1*23#sip.user-1")).toBe(true);
    expect(isValidDialDestination("1001@evil.com")).toBe(false);
    expect(isValidDialDestination("1001;transport=tcp")).toBe(false);
    expect(isValidDialDestination("10 01")).toBe(false);
    expect(isValidDialDestination("1001\n")).toBe(false);
    expect(isValidDialDestination("")).toBe(false);
    expect(isValidDialDestination("a".repeat(65))).toBe(false);
  });

  it("rejects non-loopback ws in connect, keeps password out of localStorage, and clears on disconnect", async()=>{
    const badCfg = { sip_uri: "sip:1001@example.com", wss_url: "ws://evil?localhost", auth_user: "1001", password: "secret" };
    let callError = "";
    const { unmount } = render(<WebPhoneProvider><SecurityProbe cfg={badCfg} callDest="1002" onCallError={(m)=>callError=m}/></WebPhoneProvider>);
    fireEvent.click(screen.getByText("do-connect"));
    await waitFor(()=> expect(screen.getByTestId("sec-reg").textContent).toBe("failed"));
    expect(screen.getByTestId("sec-err").textContent).toMatch(/ws:\/\/ only allowed for localhost/i);
    unmount();

    const key = "webphone:cfg:test-domain:test-user";
    const secretKey = "webphone:secret:test-domain:test-user";
    const goodCfg = { sip_uri: "sip:1001@example.com", wss_url: "wss://pbx.example.com/wss", auth_user: "1001", password: "secret" };
    render(<WebPhoneProvider><SecurityProbe cfg={goodCfg} callDest="1001@evil.com" onCallError={(m)=>callError=m}/></WebPhoneProvider>);
    fireEvent.click(screen.getByText("do-connect"));
    await waitFor(()=> expect(screen.getByTestId("sec-reg").textContent).toBe("registered"));

    const stored = JSON.parse(localStorage.getItem(key) || "{}");
    expect(stored.password).toBeUndefined();
    expect(stored.auth_user).toBe("1001");
    expect(sessionStorage.getItem(secretKey)).toBe("secret");

    fireEvent.click(screen.getByText("do-call"));
    await waitFor(()=> expect(callError).toBe("Invalid destination"));

    fireEvent.click(screen.getByText("do-disconnect"));
    await waitFor(()=> expect(screen.getByTestId("sec-reg").textContent).toBe("unconfigured"));
    expect(localStorage.getItem(key)).toBeNull();
    expect(sessionStorage.getItem(secretKey)).toBeNull();
  });

  it("migrates legacy inline SIP password to sessionStorage during hydrate", async()=>{
    const key = "webphone:cfg:test-domain:test-user";
    const secretKey = "webphone:secret:test-domain:test-user";
    localStorage.setItem(key, JSON.stringify({ sip_uri: "sip:1001@example.com", wss_url: "wss://pbx.example.com/wss", auth_user: "1001", password: "legacy" }));
    render(<WebPhoneProvider><Probe/></WebPhoneProvider>);
    await waitFor(()=> expect(sessionStorage.getItem(secretKey)).toBe("legacy"));
    const stored = JSON.parse(localStorage.getItem(key) || "{}");
    expect(stored.password).toBeUndefined();
  });

  it("rejects incoming call via reject() instead of bye() on hangup", async()=>{
    const cfg = { sip_uri: "sip:1001@example.com", wss_url: "wss://pbx.example.com/wss", auth_user: "1001", password: "secret" };
    render(<WebPhoneProvider><CallStateProbe cfg={cfg}/></WebPhoneProvider>);
    fireEvent.click(screen.getByText("call-connect"));
    await waitFor(()=> expect(screen.getByTestId("call-reg").textContent).toBe("registered"));
    const reject = vi.fn(async()=>{});
    const bye = vi.fn(async()=>{});
    const invitation = {
      stateChange: { addListener: vi.fn() },
      reject,
      bye,
      remoteIdentity: { uri: { user: "1002" } },
    };
    act(()=>{ sipState.lastUA.delegate.onInvite(invitation); });
    await waitFor(()=> expect(screen.getByTestId("call-state").textContent).toBe("incoming"));
    fireEvent.click(screen.getByText("call-hangup"));
    await waitFor(()=> expect(reject).toHaveBeenCalledTimes(1));
    expect(bye).not.toHaveBeenCalled();
    await waitFor(()=> expect(screen.getByTestId("call-state").textContent).toBe("idle"));
  });
});
