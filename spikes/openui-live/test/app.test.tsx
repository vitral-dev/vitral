import { expect, test } from "bun:test";
import { VitralProvider } from "@vitral-dev/client/react";
import type { VitralClient } from "@vitral-dev/client";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { App } from "../src/App";
import { client, fake } from "../src/client";
import { SAMPLES } from "../src/fixtures/canned-screens";
import { createFakeLlm } from "../src/fixtures/fake-llm";
import type { Generate } from "../src/llm";
import { click, useDom } from "./dom";

useDom();

test("the page in fixture mode: sample button, streamed source, rendered screen, pause button", async () => {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () => {
    root.render(
      <VitralProvider client={client as VitralClient}>
        <App />
      </VitralProvider>,
    );
  });
  expect(container.querySelector("h1")?.textContent).toBe("Generated screens on live queries");
  expect(container.textContent).toContain("Mode fixture");
  expect(container.querySelector("label[for=request]")?.textContent).toBe("What do you want to see?");

  const sample = [...container.querySelectorAll(".samples button")].find((button) => button.textContent?.startsWith("open tasks"))!;
  await click(sample);
  // The fake model streams for a moment: wait until the screen is there.
  for (let i = 0; i < 100 && !container.querySelector("svg"); i++) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
  }
  expect(container.querySelector("table")).not.toBeNull();
  expect(container.querySelector("svg")).not.toBeNull();
  expect(container.querySelector("details pre")?.textContent).toContain('root = Screen("Tasks and deal value"');
  expect(container.querySelector("details")?.hasAttribute("open")).toBe(false);

  const pause = [...container.querySelectorAll("header button")].find((button) => button.textContent?.includes("data changes"))!;
  expect(pause.textContent).toContain("Pause");
  await click(pause);
  expect(container.querySelector("header button")?.textContent).toContain("Resume");

  await act(async () => root.unmount());
  container.remove();
});

/** Renders the page with `generate` in place of the fixture model; the fixture data does not change on its own. */
async function renderApp(generate: Generate) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () => {
    root.render(
      <VitralProvider client={client as VitralClient}>
        <App generate={generate} />
      </VitralProvider>,
    );
  });
  // The page starts the data timer; stop it so only the test changes the data.
  await act(async () => fake!.pause());
  return {
    container,
    sample: () => [...container.querySelectorAll(".samples button")].find((button) => button.textContent === SAMPLES[0]!.request)!,
    unmount: async () => {
      await act(async () => root.unmount());
      container.remove();
    },
  };
}

const settle = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 30));
  });

const alertTexts = (container: HTMLElement) => [...container.querySelectorAll('[role="alert"]')].map((element) => element.textContent ?? "");

test("the page asks the model once for a screen, and a change of the data does not ask again", async () => {
  const model = createFakeLlm({ chunkChars: 40, delayMs: 0 });
  const calls: string[] = [];
  const page = await renderApp((request, options) => {
    calls.push(request);
    return model(request, options);
  });
  await click(page.sample());
  for (let i = 0; i < 100 && !page.container.querySelector("tbody"); i++) await settle();
  await settle();
  expect(calls).toEqual([SAMPLES[0]!.request]);
  const before = page.container.querySelector("tbody")?.textContent;
  expect(before).toBeTruthy();

  await act(async () => fake!.change());
  await settle();
  expect(page.container.querySelector("tbody")?.textContent).not.toBe(before);
  expect(calls).toHaveLength(1);
  await page.unmount();
});

test("an answer that ends early leaves the partial screen, marked incomplete, and no skeleton that says it is still being written", async () => {
  const half = SAMPLES[0]!.screen.slice(0, SAMPLES[0]!.screen.indexOf("table"));
  const page = await renderApp(async (_request, { onText }) => {
    onText(half);
    throw new Error("The answer ended early.");
  });
  await click(page.sample());
  await settle();
  const alerts = alertTexts(page.container);
  expect(alerts.filter((text) => text.includes("This screen is incomplete: The answer ended early."))).toHaveLength(1);
  expect(alerts.join(" ")).not.toContain("Could not generate");
  expect(page.container.querySelector(".skeleton")).toBeNull();
  expect(page.container.querySelector("details pre")?.textContent).toBe(half);
  expect(page.container.querySelector(".screen-pane")?.getAttribute("aria-busy")).toBe("false");
  await page.unmount();
});

test("an error before any text is a plain failure, with no screen", async () => {
  const page = await renderApp(async () => {
    throw new Error("The model service timed out.");
  });
  await click(page.sample());
  await settle();
  expect(alertTexts(page.container)).toEqual(["Could not generate the screen: The model service timed out."]);
  expect(page.container.querySelector("table, svg")).toBeNull();
  await page.unmount();
});

test("the Stop button leaves what arrived, marked incomplete", async () => {
  const page = await renderApp(
    (_request, { signal, onText }) =>
      new Promise((_resolve, reject) => {
        onText("root = Screen(");
        signal?.addEventListener("abort", () => reject(new Error("aborted")));
      }),
  );
  await click(page.sample());
  await settle();
  const stop = [...page.container.querySelectorAll(".controls button")].find((button) => button.textContent === "Stop")!;
  await click(stop);
  await settle();
  expect(alertTexts(page.container).some((text) => text.includes("This screen is incomplete: You stopped it."))).toBe(true);
  await page.unmount();
});

test("Stop before anything arrived shows a neutral note, not a failure", async () => {
  const page = await renderApp(
    (_request, { signal }) =>
      new Promise((_resolve, reject) => {
        signal?.addEventListener("abort", () => reject(new Error("aborted")));
      }),
  );
  await click(page.sample());
  await settle();
  const stop = [...page.container.querySelectorAll(".controls button")].find((button) => button.textContent === "Stop")!;
  await click(stop);
  await settle();
  expect(page.container.textContent).toContain("Stopped.");
  expect(alertTexts(page.container)).toEqual([]);
  expect(page.container.textContent).not.toContain("Could not generate");
  await page.unmount();
});
