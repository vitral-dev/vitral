import { expect, test } from "bun:test";
import { VitralProvider } from "@vitral-dev/client/react";
import type { VitralClient } from "@vitral-dev/client";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { App } from "../src/App";
import { client } from "../src/client";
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
