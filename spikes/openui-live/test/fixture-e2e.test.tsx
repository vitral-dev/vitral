import { expect, test } from "bun:test";
import { act } from "react";
import { SAMPLES } from "../src/fixtures/canned-screens";
import { createFakeLlm } from "../src/fixtures/fake-llm";
import type { Generate } from "../src/llm";
import { library } from "../src/library";
import { mount, useDom } from "./dom";

useDom();

const alerts = (container: HTMLElement) => container.querySelectorAll('[role="alert"]').length;
const titles = (container: HTMLElement) => [...container.querySelectorAll("tbody tr td:first-child")].map((cell) => cell.textContent);

test("a canned screen streams through the fake model into the Renderer, shows the fixture rows, and redraws when the data changes, with the same source", async () => {
  const generate: Generate = createFakeLlm({ chunkChars: 9, delayMs: 0 });
  const page = await mount(null, { isStreaming: true });

  // The page does this in src/App.tsx: ask once and keep every piece.
  const pieces: string[] = [];
  await generate(SAMPLES[0]!.request, { onText: (piece) => void pieces.push(piece) });
  expect(pieces.length).toBeGreaterThan(5);
  // Render again after each piece: no error may show at any point of the stream.
  let written = "";
  for (const piece of pieces) {
    written += piece;
    await page.show(written, true);
    expect(alerts(page.container)).toBe(0);
  }
  expect(written).toBe(SAMPLES[0]!.screen);
  await page.show(written, false);

  // The table shows the fixture rows, newest move first within each stage.
  expect(page.container.querySelectorAll("tbody tr")).toHaveLength(9);
  expect(titles(page.container)).toContain("Northwind annual plan");
  expect(titles(page.container)).toContain("Initech migration");
  expect(titles(page.container)).not.toContain("Northwind pilot extension");

  // The data changes (what the timer does): a new deal arrives in "lead". The page hands the Renderer
  // the same source as before (that App asks the model once is checked in app.test.tsx).
  const sourceBefore = page.source();
  const tableBefore = page.container.querySelector("tbody")?.textContent;
  expect(sourceBefore).toBe(SAMPLES[0]!.screen);
  await act(async () => page.client.change());
  await page.settle();
  expect(page.container.querySelectorAll("tbody tr")).toHaveLength(10);
  expect(titles(page.container)).toContain("Northwind pilot extension");
  // The screen changed because the data did: the DOM differs and the source string does not.
  expect(page.container.querySelector("tbody")?.textContent).not.toBe(tableBefore);
  expect(page.source()).toBe(sourceBefore);

  // A stage move: the oldest "lead" deal goes to "qualified"; its row's stage cell follows.
  await act(async () => page.client.change());
  await page.settle();
  const stageOf = (title: string) =>
    [...page.container.querySelectorAll("tbody tr")].find((row) => row.firstElementChild?.textContent === title)?.children[1]?.textContent;
  expect(stageOf("Northwind annual plan")).toBe("qualified");

  expect(page.source()).toBe(sourceBefore);
  expect(alerts(page.container)).toBe(0);
  await page.unmount();
});

test("every canned screen parses against the library and renders without an error", async () => {
  for (const sample of SAMPLES) {
    const errors: unknown[][] = [];
    const page = await mount(sample.screen, { onError: (found) => void errors.push(found) });
    expect(errors.at(-1) ?? []).toEqual([]);
    expect(alerts(page.container)).toBe(0);
    expect(page.container.querySelector(".skeleton")).toBeNull();
    expect(page.container.querySelector("table, svg, .stat")).not.toBeNull();
    await page.unmount();
  }
  expect(Object.keys(library.components)).toContain("Screen");
});

test("the fallback screen for an unknown request renders and says that fixture mode only knows the samples", async () => {
  const chunks: string[] = [];
  await createFakeLlm({ delayMs: 0 })("show me the weather", { onText: (piece) => void chunks.push(piece) });
  const page = await mount(chunks.join(""));
  expect(page.text()).toContain("Fixture mode only knows the samples");
  expect(page.text()).toContain("only the sample requests");
  expect(alerts(page.container)).toBe(0);
  await page.unmount();
});
