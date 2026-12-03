// @vitest-environment jsdom
// The course page's sign-up behind the platform's guard (SignUp.tsx), driven in a page: the solved challenge goes with
// the role and passes, the post waits until the challenge is old enough, a refused challenge is asked for again, and
// two presses send one request. The guard's solver, `fetch` and `api.post` are stand-ins.

import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, api } from "@ferrum/client";
import { SignUp } from "./SignUp";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const guardAsked: string[] = [];
const posted: { path: string; body: unknown }[] = [];
let refuse: ApiError | null = null;

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
  guardAsked.length = 0;
  posted.length = 0;
  refuse = null;
  document.body.innerHTML = "";
  window.ferrumGuard = { solve: async () => "42" };
  vi.stubGlobal("fetch", async (url: string) => {
    guardAsked.push(String(url));
    return new Response(JSON.stringify({ token: "g1.x", bits: 18 }), { status: 200, headers: { "content-type": "application/json" } });
  });
  vi.spyOn(api, "post").mockImplementation(async (path: string, body?: unknown) => {
    posted.push({ path, body });
    if (refuse) throw refuse;
    return { sent: true } as never;
  });
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  delete window.ferrumGuard;
});

const later = async (ms: number) => void (await act(async () => void (await vi.advanceTimersByTimeAsync(ms))));
async function mount() {
  const host = document.createElement("div");
  document.body.append(host);
  await act(async () => {
    createRoot(host).render(<SignUp workspace="acme" signup={{ role: "Online Learner", passes: { course: "open-rust" } }} course="Open Rust" />);
  });
  await later(0);
}
const text = () => (document.body.textContent ?? "").replace(/\s+/g, " ");
const type = async (name: string, value: string) =>
  void (await act(async () => {
    const input = document.querySelector(`input[name="${name}"]`) as HTMLInputElement;
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), "value")?.set?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }));
const button = (label: string) => [...document.querySelectorAll("button")].find((b) => b.textContent?.trim().endsWith(label)) as HTMLButtonElement;
const press = async (label: string) => void (await act(async () => button(label).click()));
async function fill() {
  await type("name", "Ann");
  await type("email", "ann@outside.test");
}

describe("signing up for a course on its public page", () => {
  it("sign_up_posts_the_solved_challenge_with_role_and_passes", async () => {
    await mount();
    expect(guardAsked).toEqual(["/api/auth/guard?tenant=acme&scope=portal.sign_up"]);
    await fill();
    await press("Sign up");
    await later(3500);
    expect(posted).toEqual([
      {
        path: "/api/auth/code/sign-up",
        body: { tenant: "acme", role: "Online Learner", name: "Ann", email: "ann@outside.test", passes: { course: "open-rust" }, guard: { token: "g1.x", nonce: "42", website: "" } },
      },
    ]);
    expect(text()).toContain("Check your mail");
    expect(text()).toContain("We sent a sign-in code to");
  });

  it("sign_up_waits_until_the_challenge_is_old_enough", async () => {
    await mount();
    await fill();
    await later(1000);
    await press("Sign up");
    await later(2400);
    expect(posted).toHaveLength(0);
    await later(100);
    expect(posted).toHaveLength(1);
  });

  it("a_refused_challenge_is_asked_again", async () => {
    const words = "the page's challenge is not solved: reload it and try again";
    refuse = new ApiError(422, "invalid", words, [{ field: "guard", message: words }]);
    await mount();
    await fill();
    await press("Sign up");
    await later(3500);
    expect(text()).toContain(words);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(words);
    expect(guardAsked).toHaveLength(1);
    await press("Try again");
    await later(0);
    expect(guardAsked).toHaveLength(2);
  });

  it("two_presses_send_one_request", async () => {
    await mount();
    await fill();
    await press("Sign up");
    await press("Sign up");
    await later(3500);
    expect(posted).toHaveLength(1);
  });
});
