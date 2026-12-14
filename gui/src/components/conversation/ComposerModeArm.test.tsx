// @vitest-environment jsdom
//
// Regression cover for issue #10, problem 3: an armed non-goal mode used to
// leave ComposerModeEyebrow mounted next to the next-suggestion ghost. The
// ghost overlay is absolutely positioned at the textarea's top while the
// eyebrow renders in normal flow just above it, so both landed on one line.
//
// Radix popovers need a full pointer sequence in jsdom (pointerdown → up →
// click); fireEvent.click alone leaves them closed. The mode list items are
// `button[role="menuitemradio"]` carrying `data-mode-id`.
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { TooltipProvider } from "@radix-ui/react-tooltip";
import { afterEach, describe, expect, it, vi } from "vitest";

// src/test/setup.ts mocks @tauri-apps/api/core with invoke only; Composer's
// drag-drop hook calls isTauri(), so supply it per-file rather than widening
// the shared mock for every other test.
vi.mock("@tauri-apps/api/core", () => ({
  invoke: () => Promise.resolve(undefined),
  isTauri: () => false,
}));

import { CopyProvider } from "@/lib/i18n";

import { Composer } from "./Composer";
import type { ComposerProps } from "./composer-props";

const GHOST = "下一步建议原文";

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

const POINTER = {
  button: 0,
  pointerType: "mouse",
  bubbles: true,
  cancelable: true,
  detail: 1,
} as const;

async function press(el: Element) {
  fireEvent.pointerDown(el, POINTER);
  fireEvent.pointerUp(el, POINTER);
  fireEvent.click(el, { detail: 1 });
  await wait(90);
}

function renderComposer(overrides: Partial<ComposerProps> = {}) {
  const props = {
    llmDisplayName: "deepseek",
    // Uncontrolled on purpose: the submit path reads the composer's own text
    // state, and a fixed value="" would keep the draft empty forever.
    onChange: () => {},
    onSubmit: () => true,
    gaRuntimeReady: true,
    ...overrides,
  } as unknown as ComposerProps;
  return render(
    <CopyProvider language="zh-CN">
      <TooltipProvider>
        <Composer {...props} />
      </TooltipProvider>
    </CopyProvider>,
  );
}

function modeTrigger() {
  return screen
    .getAllByRole("button")
    .find((b) => /模式/.test(b.getAttribute("aria-label") ?? ""))!;
}

/** Arm a mode through the real menu: trigger → mode row → arm button. */
async function armMode(modeId: string) {
  await press(modeTrigger());
  const row = document.querySelector<HTMLButtonElement>(
    `[role="menuitemradio"][data-mode-id="${modeId}"]`,
  );
  expect(row, `mode row ${modeId} in menu`).toBeTruthy();
  await press(row!);

  const arm = document.querySelector<HTMLButtonElement>('[data-testid="mode-arm"]');
  expect(arm, "arm button in the params step").toBeTruthy();
  await press(arm!);
}

/** ComposerModeEyebrow's summary line is the armed-mode marker. */
const eyebrowMounted = () =>
  Boolean(document.querySelector('[data-testid="mode-eyebrow-summary"]'));

const ghostVisible = () => Boolean(screen.queryByText(GHOST));

const textbox = () => screen.getByRole("textbox") as HTMLTextAreaElement;

function pressEnter(box: HTMLTextAreaElement) {
  fireEvent.keyDown(box, {
    key: "Enter",
    code: "Enter",
    keyCode: 13,
    shiftKey: false,
  });
}

afterEach(cleanup);

describe("Composer armed mode (issue #10)", () => {
  it("shows the next-suggestion ghost when nothing is armed", () => {
    renderComposer({ ghostSuggestion: GHOST });
    expect(ghostVisible()).toBe(true);
  });

  it("hides the ghost while a non-goal mode is armed", async () => {
    renderComposer({ ghostSuggestion: GHOST });
    expect(ghostVisible()).toBe(true);

    await armMode("hive");

    // The eyebrow now owns the line the ghost overlay would have covered.
    expect(ghostVisible()).toBe(false);
  });

  it("submits the armed framing as a /hive command", async () => {
    const onSubmit = vi.fn<(text: string) => boolean>(() => true);
    renderComposer({ onSubmit, gaRuntimeReady: true, ghostSuggestion: GHOST });

    await armMode("hive");
    const box = textbox();
    fireEvent.change(box, { target: { value: "整理下这次的日志" } });
    pressEnter(box);
    await wait(120);

    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(String(onSubmit.mock.calls[0][0])).toMatch(/^\/hive\b/);
  });

  it("disarms the mode once the submit is accepted", async () => {
    const onSubmit = vi.fn<(text: string) => boolean>(() => true);
    renderComposer({ onSubmit, gaRuntimeReady: true, ghostSuggestion: GHOST });

    await armMode("hive");
    expect(eyebrowMounted()).toBe(true);

    const box = textbox();
    fireEvent.change(box, { target: { value: "整理下这次的日志" } });
    pressEnter(box);
    await wait(120);

    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(eyebrowMounted()).toBe(false);
    // Empty composer and no armed mode → the suggestion is back.
    expect(ghostVisible()).toBe(true);
  });
});