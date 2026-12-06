// A DOM for the tests that render: happy-dom, registered for one test file (`useDom`) so the other
// files (the proxy, the catalog) keep Bun's own `fetch` and globals. Pinned in package.json.
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { Renderer } from "@openuidev/react-lang";
import { VitralProvider } from "@vitral-dev/client/react";
import type { VitralClient } from "@vitral-dev/client";
import { afterAll, beforeAll } from "bun:test";
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { library } from "../src/library";
import { TenantProvider } from "../src/live";
import { FakeVitralClient } from "../src/fixtures/fake-client";

export function useDom() {
  beforeAll(() => {
    GlobalRegistrator.register({ url: "http://localhost:5173/" });
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  });
  afterAll(async () => {
    await GlobalRegistrator.unregister();
  });
}

export interface Mounted {
  container: HTMLElement;
  client: FakeVitralClient;
  /** Renders `response` again (as one more piece of a stream, when `isStreaming`). */
  show(response: string | null, isStreaming?: boolean): Promise<void>;
  /** Lets pending answers of the fake client reach the screen. */
  settle(): Promise<void>;
  /** The last OpenUI source this page was asked to render (what `show` or `mount` passed to the Renderer). */
  source(): string | null;
  /** The text of the page, with spaces collapsed. */
  text(): string;
  unmount(): Promise<void>;
}

/** Renders a screen inside a provider for the fake client, as src/App.tsx does. */
export async function mount(
  response: string | null,
  { client = new FakeVitralClient(), tenantId = "acme", isStreaming = false, onError }: {
    client?: FakeVitralClient;
    tenantId?: string;
    isStreaming?: boolean;
    onError?: (errors: unknown[]) => void;
  } = {},
): Promise<Mounted> {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root: Root = createRoot(container);
  const tree = (text: string | null, streaming: boolean): ReactNode => (
    <VitralProvider client={client as unknown as VitralClient}>
      <TenantProvider tenantId={tenantId}>
        <Renderer library={library} response={text} isStreaming={streaming} onError={onError} />
      </TenantProvider>
    </VitralProvider>
  );
  const settle = async () => {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  };
  let last: string | null = response;
  const show = async (text: string | null, streaming = false) => {
    last = text;
    await act(async () => {
      root.render(tree(text, streaming));
    });
    await settle();
  };
  await show(response, isStreaming);
  return {
    container,
    client,
    show,
    settle,
    source: () => last,
    text: () => (container.textContent ?? "").replace(/\s+/g, " ").trim(),
    unmount: async () => {
      await act(async () => root.unmount());
      container.remove();
    },
  };
}

/** Clicks an element the way a person does. */
export async function click(element: Element | null): Promise<void> {
  if (!element) throw new Error("nothing to click");
  await act(async () => {
    element.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  });
}
