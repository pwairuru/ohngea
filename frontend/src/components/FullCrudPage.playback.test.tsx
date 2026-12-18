import { describe, it, expect, vi } from "vitest";
import { isSafePlaybackUrl, openSafePlaybackUrl } from "./FullCrudPage";

describe("playback URL safety", () => {
  it("allows only http(s), blob, or root-relative URLs", () => {
    expect(isSafePlaybackUrl("/api/v1/recordings/x/playback?download=1")).toBe(true);
    expect(isSafePlaybackUrl("https://pbx.example/a.wav")).toBe(true);
    expect(isSafePlaybackUrl("http://pbx.example/a.wav")).toBe(true);
    expect(isSafePlaybackUrl("blob:http://localhost:5173/uuid")).toBe(true);
    expect(isSafePlaybackUrl("//evil.example/x")).toBe(false);
    expect(isSafePlaybackUrl("javascript:alert(1)")).toBe(false);
    expect(isSafePlaybackUrl("JaVaScRiPt:alert(1)")).toBe(false);
    expect(isSafePlaybackUrl("data:audio/wav;base64,AAAA")).toBe(false);
    expect(isSafePlaybackUrl("java\nscript:alert(1)")).toBe(false);
    expect(isSafePlaybackUrl("")).toBe(false);
    expect(isSafePlaybackUrl(null)).toBe(false);
  });

  it("opens safe URLs with noopener,noreferrer and blocks unsafe schemes", () => {
    const spy = vi.spyOn(window, "open").mockReturnValue(null);
    expect(openSafePlaybackUrl("/api/v1/recordings/x/playback")).toBe(true);
    expect(spy).toHaveBeenCalledWith(
      "/api/v1/recordings/x/playback",
      "_blank",
      "noopener,noreferrer",
    );
    spy.mockClear();
    expect(openSafePlaybackUrl("javascript:alert(1)")).toBe(false);
    expect(spy).not.toHaveBeenCalled();
    spy.mockRestore();
  });
});
