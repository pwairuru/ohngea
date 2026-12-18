import * as React from "react";
import { apiFetch, AUTH_CHANGED_EVENT } from "../lib/api";
import type { AuthChangedDetail } from "../lib/api";
import { reducer, initial, historyKey, getDeviceKey } from "./webphoneStore";
import type { CallRecord, Contact } from "./webphoneStore";

export type RegistrationState = "unconfigured"|"connecting"|"registered"|"unregistered"|"failed";
export type CallState = "idle"|"trying"|"proceeding"|"early"|"confirmed"|"terminated"|"incoming";
export type WebPhoneConfig = { sip_uri:string; wss_url:string; auth_user:string; password:string; display_name?:string; ice_servers?: any[] };

const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "::1", "[::1]"]);
const DIAL_DESTINATION_RE = /^[0-9*#+A-Za-z._-]{1,64}$/;

/** Validate WebRTC signalling URL. Plain ws:// is allowed only for exact loopback hosts. */
export function validateWssUrl(rawUrl: string): string | null {
  const candidate = String(rawUrl ?? "").trim();
  if (!candidate) return "WSS URL is required";
  let parsed: URL;
  try {
    parsed = new URL(candidate);
  } catch {
    return "WSS URL must start with wss:// or ws://";
  }
  if (parsed.protocol === "wss:") return null;
  if (parsed.protocol === "ws:") {
    if (LOOPBACK_HOSTS.has(parsed.hostname.toLowerCase())) return null;
    return "ws:// only allowed for localhost — use wss:// for production";
  }
  return "WSS URL must start with wss:// or ws://";
}

/** Dial strings: digits, * # + and limited SIP user chars; no @ : ; whitespace or delimiters. */
export function isValidDialDestination(dest: string): boolean {
  return typeof dest === "string" && DIAL_DESTINATION_RE.test(dest);
}

type Ctx = {
  registrationState: RegistrationState;
  registrationError: string|null;
  callState: CallState;
  currentSession: any | null;
  config: WebPhoneConfig|null;
  isMuted:boolean; isHeld:boolean;
  connect:(cfg:WebPhoneConfig)=>Promise<void>;
  disconnect:()=>Promise<void>;
  call:(dest:string)=>Promise<void>;
  hangup:()=>Promise<void>;
  answer:()=>Promise<void>;
  reject:()=>Promise<void>;
  mute:(v:boolean)=>void;
  hold:(v:boolean)=>void;
  sendDTMF:(tone:string)=>void;
  duration:number;
  remoteAudioRef: React.RefObject<HTMLAudioElement | null>;
  history: CallRecord[];
  contacts: Contact[];
  addHistory:(rec:CallRecord)=>void;
  clearHistory:()=>void;
  getHistoryKey:()=>string|null;
  // TODO(phase2): hold-retrieve sync to FS via re-INVITE 3pcc deferred — phase1 local only
};

export const WebPhoneContext = React.createContext<Ctx|null>(null);
export function useWebPhone(){ const c=React.useContext(WebPhoneContext); if(!c) throw new Error("missing provider"); return c; }

export function WebPhoneProvider({children}:{children:React.ReactNode}){
  const [registrationState,setRegistrationState]=React.useState<RegistrationState>("unconfigured");
  const [registrationError,setRegistrationError]=React.useState<string|null>(null);
  const [callState,setCallState]=React.useState<CallState>("idle");
  const [config,setConfig]=React.useState<WebPhoneConfig|null>(null);
  const [isMuted,setIsMuted]=React.useState(false);
  const [isHeld,setIsHeld]=React.useState(false);
  const [duration,setDuration]=React.useState(0);
  const [currentSession,setCurrentSession]=React.useState<any>(null);
  const uaRef=React.useRef<any>(null);
  const regRef=React.useRef<any>(null);
  const sessionRef=React.useRef<any>(null);
  const remoteAudioRef=React.useRef<HTMLAudioElement>(null);
  const ringtoneRef=React.useRef<HTMLAudioElement|null>(null);
  const connectSeqRef=React.useRef(0);
  const configRef=React.useRef<WebPhoneConfig|null>(null);
  const callStateRef=React.useRef<CallState>("idle");
  const [authTick,setAuthTick]=React.useState(0);

  const [storeState, dispatch] = React.useReducer(reducer, initial);
  const history = storeState.history as CallRecord[];
  const contacts = ((storeState as any).contacts ?? []) as Contact[];
  const durationRef = React.useRef(0);
  React.useEffect(()=>{ durationRef.current = duration; },[duration]);
  React.useEffect(()=>{ configRef.current = config; },[config]);
  React.useEffect(()=>{ callStateRef.current = callState; },[callState]);

  function getStorageKey(): string | null {
    try{ const token=localStorage.getItem("token"); if(!token) return null; const payload=JSON.parse(atob(token.split(".")[1])); return `webphone:cfg:${payload.domain_id}:${payload.sub}`; }catch{return null}
  }

  function getHistoryKey(): string | null {
    try{ const token=localStorage.getItem("token"); if(!token) return null; const payload=JSON.parse(atob(token.split(".")[1])); return historyKey(payload.domain_id, payload.sub); }catch{return null}
  }

  function secretKeyFor(cfgKey: string): string {
    return cfgKey.replace(/^webphone:cfg:/, "webphone:secret:");
  }

  // Public config lives in localStorage; SIP password is tab-scoped in sessionStorage.
  // Legacy configs with inline plaintext password are migrated transparently on read.
  function readStoredConfig(key: string): WebPhoneConfig | null {
    try{
      const raw = localStorage.getItem(key);
      if(!raw) return null;
      const parsed = JSON.parse(raw);
      if(!parsed || typeof parsed !== "object") return null;
      const secretKey = secretKeyFor(key);
      let secret = "";
      try{ secret = sessionStorage.getItem(secretKey) || ""; }catch{}
      if(typeof parsed.password === "string" && parsed.password){
        try{ sessionStorage.setItem(secretKey, parsed.password); }catch{}
        const migrated = { ...parsed, password: parsed.password };
        const publicCfg = { ...parsed };
        delete publicCfg.password;
        try{ localStorage.setItem(key, JSON.stringify(publicCfg)); }catch{}
        return migrated as WebPhoneConfig;
      }
      if(secret) return { ...parsed, password: secret } as WebPhoneConfig;
      return parsed as WebPhoneConfig;
    }catch{ return null; }
  }

  function persistConfig(cfg: WebPhoneConfig){
    const key = getStorageKey();
    if(!key) return;
    try{
      const publicCfg: any = { ...cfg };
      delete publicCfg.password;
      localStorage.setItem(key, JSON.stringify(publicCfg));
    }catch{}
    try{
      const secretKey = secretKeyFor(key);
      if(cfg.password) sessionStorage.setItem(secretKey, cfg.password);
      else sessionStorage.removeItem(secretKey);
    }catch{}
  }

  function clearStoredConfig(key: string | null){
    if(!key) return;
    try{ localStorage.removeItem(key); }catch{}
    try{ sessionStorage.removeItem(secretKeyFor(key)); }catch{}
  }

  function resetSessionState(){
    connectSeqRef.current += 1;
    stopRingtone();
    const reg = regRef.current;
    const ua = uaRef.current;
    regRef.current = null; uaRef.current = null;
    try{ Promise.resolve(reg?.unregister?.()).catch(()=>{}); }catch{}
    try{ Promise.resolve(ua?.stop?.()).catch(()=>{}); }catch{}
    sessionRef.current = null; setCurrentSession(null);
    setConfig(null);
    setRegistrationState("unconfigured");
    setRegistrationError(null);
    setCallState("idle");
    setDuration(0);
    setIsMuted(false);
    setIsHeld(false);
    dispatch({type:"HISTORY_LOAD", history:[]});
    if(remoteAudioRef.current) remoteAudioRef.current.srcObject=null;
  }

  // storageKey recomputed each render (no stale memo). Hydrate effect deps trigger when token appears after login.
  const storageKey = getStorageKey();

  // hydrate when token changes (login/logout dispatch auth event; storage event covers other tabs)
  React.useEffect(()=>{
    const key = getStorageKey();
    if(key){
      const cfg = readStoredConfig(key);
      if(cfg){
        setConfig(cfg);
        setRegistrationState(s => (s==="registered" || s==="connecting") ? s : "unregistered");
      }
    }
    const hk = getHistoryKey();
    if(hk){
      try{
        const rawH = localStorage.getItem(hk);
        if(rawH){
          const h = JSON.parse(rawH);
          if(Array.isArray(h)) dispatch({type:"HISTORY_LOAD", history:h});
        }
      }catch{}
    }
  },[storageKey, authTick]);

  // persist history to localStorage on every HISTORY_APPEND/CLEAR/LOAD via effect.
  // E2E: skip mount write when state is still initial-empty but storage holds
  // seeded data (StrictMode double-effects otherwise wipe the seed before the
  // hydrate effect above dispatches HISTORY_LOAD). Explicit clearHistory()
  // writes [] itself, so genuine clears still persist.
  React.useEffect(()=>{
    const hk = getHistoryKey();
    if(!hk) return;
    try{
      const next = JSON.stringify(storeState.history);
      const cur = localStorage.getItem(hk);
      if(cur !== null && cur !== "[]" && storeState.history.length === 0) return;
      if(cur !== next) localStorage.setItem(hk, next);
    }catch{}
  },[storeState.history]);

  // TODO(phase2): BroadcastChannel single-UA enforcement — parked per final review.
  function addHistory(rec: CallRecord){
    try{
      const hk = getHistoryKey();
      if(hk){
        try{
          const raw = localStorage.getItem(hk);
          const current: CallRecord[] = raw ? JSON.parse(raw) : [];
          const next = [...current, rec].slice(-100);
          localStorage.setItem(hk, JSON.stringify(next));
        }catch{}
      }
    }catch{}
    dispatch({type:"HISTORY_APPEND", rec});
  }
  function clearHistory(){
    try{
      const hk = getHistoryKey();
      if(hk) try{ localStorage.setItem(hk, JSON.stringify([])); }catch{}
    }catch{}
    dispatch({type:"HISTORY_CLEAR"});
  }
  function getHistoryKeyCb(): string | null { return getHistoryKey(); }

  const historyLenRef = React.useRef(storeState.history.length);
  React.useEffect(()=>{ historyLenRef.current = storeState.history.length; },[storeState.history.length]);

  // React to same-tab auth changes (login/logout events) and cross-tab storage/focus changes.
  React.useEffect(()=>{
    const onAuthChanged = (e: Event)=>{
      const detail = (e as CustomEvent<AuthChangedDetail>).detail;
      if(detail && detail.authenticated === false) resetSessionState();
      setAuthTick(t=>t+1);
    };
    window.addEventListener(AUTH_CHANGED_EVENT, onAuthChanged);
    return ()=> window.removeEventListener(AUTH_CHANGED_EVENT, onAuthChanged);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  },[]);

  React.useEffect(()=>{
    const onStorage = (e: StorageEvent)=>{
      if(e.key === "token" && !e.newValue){
        resetSessionState();
        setAuthTick(t=>t+1);
        return;
      }
      if(e.key === "token" || e.key?.startsWith("webphone:cfg:") || e.key?.startsWith("webphone:history:") || e.key?.startsWith("webphone:secret:")){
        setAuthTick(t=>t+1);
      }
    };
    const onFocus = ()=>{
      const k = getStorageKey();
      if(k){
        const cfg = readStoredConfig(k);
        if(cfg && !configRef.current){
          setConfig(cfg);
          setRegistrationState(s => s==="unconfigured" ? "unregistered" : s);
        }
        const hk = getHistoryKey();
        if(hk){
          try{
            const rawH = localStorage.getItem(hk);
            if(rawH){
              const h = JSON.parse(rawH);
              if(Array.isArray(h) && h.length && historyLenRef.current === 0) dispatch({type:"HISTORY_LOAD", history:h});
            }
          }catch{}
        }
      }
    };
    window.addEventListener("storage", onStorage);
    window.addEventListener("focus", onFocus);
    return ()=>{
      window.removeEventListener("storage", onStorage);
      window.removeEventListener("focus", onFocus);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  },[]);

  // auto-connect if config + enabled (skip when a UA is already active/connecting)
  React.useEffect(()=>{
    if(!config) return;
    const domainId = localStorage.getItem("domain_id") || (()=>{
      try{ return JSON.parse(atob(localStorage.getItem("token")!.split(".")[1])).domain_id }catch{return null}
    })();
    if(!domainId) return;
    let cancelled = false;
    apiFetch(`/domains/${domainId}/webrtc_settings`).then((s:any)=>{
      if(cancelled) return;
      if(s?.enabled && !uaRef.current) connect(config);
    }).catch(()=>{
      // settings lookup failure leaves the phone unregistered; UI exposes state
    });
    return ()=>{ cancelled = true; };
    // eslint-disable-next-line
  },[config?.sip_uri]);

  // provider unmount cleanup
  React.useEffect(()=>{
    return ()=>{
      connectSeqRef.current += 1;
      const reg = regRef.current;
      const ua = uaRef.current;
      regRef.current = null; uaRef.current = null;
      try{ Promise.resolve(reg?.unregister?.()).catch(()=>{}); }catch{}
      try{ Promise.resolve(ua?.stop?.()).catch(()=>{}); }catch{}
      stopRingtone();
      if(remoteAudioRef.current) remoteAudioRef.current.srcObject=null;
    };
  },[]);

  function startRingtone(){
    try{
      if(ringtoneRef.current) return;
      const a=document.createElement("audio");
      a.loop=true;
      a.volume=0.6;
      // minimal silent wav loop fallback; real ringtone can be replaced via /ringtone.mp3 if present
      a.src="data:audio/wav;base64,UklGRigAAABXQVZFZm10IBAAAAABAAEARKwAAIhYAQACABAAZGF0YQQAAAAAAA==";
      a.play().catch(()=>{});
      ringtoneRef.current=a;
      if(typeof Notification !== "undefined"){
        if(Notification.permission==="granted"){
          try{ new Notification("Incoming call", { body: "WebPhone incoming call" }); }catch{}
        } else if(Notification.permission!=="denied"){
          try{ Notification.requestPermission().catch(()=>{}); }catch{}
        }
      }
    }catch{}
  }
  function stopRingtone(){
    try{ ringtoneRef.current?.pause(); if(ringtoneRef.current?.src?.startsWith("blob:")) URL.revokeObjectURL(ringtoneRef.current.src); ringtoneRef.current=null; }catch{}
  }

  function attachRemoteStream(session:any){
    try{
      const sdh = session?.sessionDescriptionHandler;
      const pc: RTCPeerConnection | undefined = sdh?.peerConnection;
      if(!pc) return;
      const doAttach = (stream: MediaStream)=>{
        const el = remoteAudioRef.current || (document.getElementById("webphone-remote-audio") as HTMLAudioElement | null);
        if(el){
          el.srcObject = stream;
          // apply persisted output device via setSinkId if supported
          try{
            const key=getDeviceKey();
            if(!key) throw new Error("no key");
            const raw=localStorage.getItem(key);
            if(raw){ const d=JSON.parse(raw); if(d.outputId && typeof (el as any).setSinkId==="function") (el as any).setSinkId(d.outputId).catch(()=>{}); }
          }catch{}
          // ensure audio element is visible to autoplay
          el.play().catch(()=>{});
        }
      };
      // attach existing receivers (for late binding after Established already fired)
      if(pc.getReceivers){
        try{
          const receivers = pc.getReceivers();
          if(receivers?.length){
            const ms = new MediaStream();
            receivers.forEach((r:any)=>{ if(r.track) ms.addTrack(r.track); });
            if(ms.getTracks().length) doAttach(ms);
          }
        }catch{}
      }
      const handler = (e:any)=>{
        const s = e.streams?.[0] || new MediaStream([e.track]);
        doAttach(s);
      };
      // @ts-ignore
      pc.ontrack = handler;
    }catch{}
  }

  async function cleanupConnection(){
    stopRingtone();
    const reg = regRef.current;
    const ua = uaRef.current;
    regRef.current = null; uaRef.current = null;
    sessionRef.current = null; setCurrentSession(null);
    setCallState("idle"); setDuration(0); setIsMuted(false); setIsHeld(false);
    if(remoteAudioRef.current) remoteAudioRef.current.srcObject = null;
    try{ await reg?.unregister?.(); }catch{}
    try{ await ua?.stop?.(); }catch{}
  }

  async function connect(cfg:WebPhoneConfig){
    const gen = ++connectSeqRef.current;
    let ua:any = null;
    try{
      await cleanupConnection();
      if(gen !== connectSeqRef.current) return;
      const urlError = validateWssUrl(cfg?.wss_url || "");
      if(urlError) throw new Error(urlError);
      setRegistrationState("connecting"); setRegistrationError(null);
      const { UserAgent, Registerer } = await import("sip.js");
      const uri = UserAgent.makeURI(cfg.sip_uri);
      if(!uri) throw new Error("Invalid SIP URI");
      ua = new UserAgent({
        uri,
        transportOptions: { server: cfg.wss_url, iceServers: cfg.ice_servers },
        authorizationUsername: cfg.auth_user,
        authorizationPassword: cfg.password,
        displayName: cfg.display_name,
      } as any);
      if(gen !== connectSeqRef.current){ try{ await ua.stop(); }catch{} return; }
      ua.delegate = {
        onInvite: (inv:any)=>{
          if(gen !== connectSeqRef.current) return;
          sessionRef.current=inv;
          setCurrentSession(inv);
          setCallState("incoming");
          startRingtone();
          inv.stateChange.addListener((st:any)=>{
            if(gen !== connectSeqRef.current) return;
            if(st==="Established"){ setCallState("confirmed"); stopRingtone(); attachRemoteStream(inv); }
            if(st==="Terminated") {
              stopRingtone();
              // append history: direction from whether session was inbound vs outbound, peer from remoteIdentity or dest, disposition answered vs missed if duration 0 and direction in
              try{
                const tokenRaw = localStorage.getItem("token");
                let domain_id = "";
                let user_uuid = "";
                try{ const p=JSON.parse(atob(tokenRaw!.split(".")[1])); domain_id=p.domain_id; user_uuid=p.sub; }catch{}
                const peerRaw = inv.remoteIdentity?.uri?.user || inv.remoteIdentity?.uri?.toString?.() || "";
                const peer = String(peerRaw || "unknown");
                const peerName = inv.remoteIdentity?.displayName || null;
                const disposition = durationRef.current>0 ? "answered" as const : "missed" as const;
                const rec: CallRecord = { id: String(Date.now())+Math.random().toString(36).slice(2,7), direction:"in", peer, peerName, startedAt:new Date().toISOString(), duration: durationRef.current, disposition, domain_id, user_uuid };
                addHistory(rec);
              }catch{}
              setCallState("idle"); sessionRef.current=null; setCurrentSession(null); setDuration(0); if(remoteAudioRef.current) remoteAudioRef.current.srcObject=null;
            }
          });
          // also handle track directly on invite's SDH once available
          setTimeout(()=>attachRemoteStream(inv), 0);
        }
      };
      await ua.start();
      if(gen !== connectSeqRef.current){ try{ await ua.stop(); }catch{} return; }
      const registerer = new Registerer(ua);
      uaRef.current = ua; regRef.current = registerer;
      // @ts-ignore
      registerer.stateChange.addListener((state:string)=>{
        if(gen !== connectSeqRef.current) return;
        if(state==="Registered") setRegistrationState("registered");
        else if(state==="Unregistered") setRegistrationState("unregistered");
        else if(state==="Terminated") setRegistrationState("failed");
      });
      await registerer.register();
      if(gen !== connectSeqRef.current){
        if(uaRef.current === ua){ uaRef.current = null; regRef.current = null; }
        try{ await registerer.unregister(); }catch{}
        try{ await ua.stop(); }catch{}
        return;
      }
      persistConfig(cfg);
      setConfig(cfg);
      setRegistrationState("registered");
    }catch(e:any){
      if(ua){
        if(uaRef.current === ua){ uaRef.current = null; regRef.current = null; }
        try{ await ua.stop(); }catch{}
      }
      if(gen === connectSeqRef.current){
        setRegistrationState("failed"); setRegistrationError(e?.message?.slice(0,300) || "connect failed");
      }
    }
  }

  async function disconnect(){
    connectSeqRef.current += 1;
    stopRingtone();
    await cleanupConnection();
    setRegistrationState("unconfigured"); setRegistrationError(null); setCallState("idle"); setDuration(0);
    const key = getStorageKey();
    clearStoredConfig(key);
    setConfig(null);
  }
  async function call(dest:string){
    if(!isValidDialDestination(dest)) throw new Error("Invalid destination");
    if(!uaRef.current) throw new Error("not registered");
    const { Inviter, SessionState, UserAgent } = await import("sip.js");
    const sipDomain = config?.sip_uri?.split("@")[1] ?? configRef.current?.sip_uri?.split("@")[1];
    if(!sipDomain) throw new Error("Invalid SIP URI");
    const uri = UserAgent.makeURI(`sip:${dest}@${sipDomain}`);
    if(!uri) throw new Error("bad dest");
    let audioConstraint: any = true;
    try{
      const key=getDeviceKey();
      if(key){
        const raw=localStorage.getItem(key);
        if(raw){ const d=JSON.parse(raw); if(d.inputId) audioConstraint = { deviceId: { ideal: d.inputId } }; }
      }
    }catch{}
    const inv = new Inviter(uaRef.current, uri, { sessionDescriptionHandlerOptions: { constraints: {audio: audioConstraint, video:false}}});
    sessionRef.current=inv;
    setCurrentSession(inv);
    setCallState("trying");
    setDuration(0);
    inv.stateChange.addListener((s:string)=>{
      if(s===SessionState.Establishing) setCallState("proceeding");
      else if(s===SessionState.Established){ setCallState("confirmed"); attachRemoteStream(inv); }
      else if(s===SessionState.Terminated){
        stopRingtone();
        try{
          const tokenRaw = localStorage.getItem("token");
          let domain_id = "";
          let user_uuid = "";
          try{ const p=JSON.parse(atob(tokenRaw!.split(".")[1])); domain_id=p.domain_id; user_uuid=p.sub; }catch{}
          const peer = String(dest);
          const peerName: string|null = null;
          const disposition = durationRef.current>0 ? "answered" as const : "failed" as const;
          const rec: CallRecord = { id: String(Date.now())+Math.random().toString(36).slice(2,7), direction:"out", peer, peerName, startedAt:new Date().toISOString(), duration: durationRef.current, disposition, domain_id, user_uuid };
          addHistory(rec);
        }catch{}
        setCallState("idle"); sessionRef.current=null; setCurrentSession(null); setDuration(0); if(remoteAudioRef.current) remoteAudioRef.current.srcObject=null;
      }
    });
    // also attach on early media (if peerConnection available before Established)
    setTimeout(()=>attachRemoteStream(inv), 100);
    await inv.invite();
  }
  async function hangup(){
    stopRingtone();
    const session = sessionRef.current;
    const state = callStateRef.current;
    try{
      if(session){
        if(state==="incoming" || (typeof session.reject === "function" && typeof session.bye !== "function")){
          await session.reject();
        } else if((state==="trying" || state==="proceeding") && typeof session.cancel === "function"){
          await session.cancel();
        } else if(typeof session.bye === "function"){
          await session.bye();
        } else if(typeof session.reject === "function"){
          await session.reject();
        }
      }
    }catch{}
    setCallState("idle"); sessionRef.current=null; setCurrentSession(null); setDuration(0); if(remoteAudioRef.current) remoteAudioRef.current.srcObject=null;
  }
  async function answer(){ stopRingtone(); try{ await sessionRef.current?.accept(); setCallState("confirmed"); if(sessionRef.current) attachRemoteStream(sessionRef.current); }catch{} }
  async function reject(){ stopRingtone(); try{ await sessionRef.current?.reject(); }catch{} setCallState("idle"); sessionRef.current=null; setCurrentSession(null); setDuration(0); }
  function mute(v:boolean){ try{ const pc=sessionRef.current?.sessionDescriptionHandler?.peerConnection; pc?.getSenders().forEach((s:any)=>{ if(s.track?.kind==="audio") s.track.enabled=!v; }); }catch{} setIsMuted(v); }
  function hold(v:boolean){
    // TODO(phase2): sync hold-retrieve to FreeSWITCH via re-INVITE with a=inactive / 3pcc.
    // Phase 1 is local-only: just flip UI state. Future will call session.hold() or send Re-INVITE with hold.
    // Non-goal per spec: hold-retrieve sync to FS (3pcc) deferred.
    setIsHeld(v);
  }
  function sendDTMF(tone:string){ try{ sessionRef.current?.sessionDescriptionHandler?.sendDtmf(tone); }catch{} }

  // duration ticker
  React.useEffect(()=>{
    if(callState!=="confirmed") {
      if(callState==="idle" || callState==="terminated") setDuration(0);
      return;
    }
    const id=setInterval(()=>setDuration(d=>d+1),1000);
    return()=>clearInterval(id);
  },[callState]);

  return <WebPhoneContext.Provider value={{registrationState, registrationError, callState, currentSession, config, isMuted, isHeld, connect, disconnect, call, hangup, answer, reject, mute, hold, sendDTMF, duration, remoteAudioRef, history, contacts, addHistory, clearHistory, getHistoryKey: getHistoryKeyCb}}>{children}</WebPhoneContext.Provider>;
}
