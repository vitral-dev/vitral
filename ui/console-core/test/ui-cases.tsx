// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { parseRowsResponse, parseTablesResponse, type TablesResponse } from "@vitral-dev/data-browser/core";
import type { SessionClient } from "../src/client";
import type { ConsoleDataAdapters } from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp, DEFAULT_SHELL_LABELS, LoginPage, navigate, Shell } from "../src/ui/shell";
import { dataBrowserModule } from "../src/ui/pages/data-browser";

const fixtures = join(import.meta.dir, "../node_modules/@vitral-dev/data-browser/contract/fixtures");

function fixture<T>(name: string, parse: (value: unknown) => T | null): T {
  const parsed = parse(JSON.parse(readFileSync(join(fixtures, name), "utf8")));
  if (!parsed) throw new Error(`fixture ${name}`);
  return parsed;
}

function mockAdapters(tables: TablesResponse = fixture("tables-response.json", parseTablesResponse)): ConsoleDataAdapters {
  const rows = fixture("rows-response.json", parseRowsResponse);
  return {
    adapter: {
      tables: async () => tables,
      rows: async () => rows,
      row: async (_table, id) => ({ id, tenantId: "acme", values: { title: "x" }, bytes: 10, version: 1 }),
      count: async () => ({ value: 2, exact: true, capped: false }),
      reveal: async () => null,
    },
    writeAdapter: {
      writes: async () => ({ results: [], commit: 1, auditId: "a1" }),
    },
  };
}

function mockSession(overrides: Partial<SessionClient> = {}) {
  const calls = { signIn: [] as string[], signOut: 0 };
  const session: SessionClient = {
    signIn: async (token) => {
      calls.signIn.push(token);
      return { ok: true, expiresAt: "2026-12-01T08:00:00.000Z" };
    },
    signOut: async () => {
      calls.signOut += 1;
    },
    status: async () => ({ authenticated: true }),
    ...overrides,
  };
  return { session, calls };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

beforeEach(() => {
  document.documentElement.setAttribute("data-theme", "dark");
  document.cookie = "vitral_console_theme=; Max-Age=0; Path=/";
});

afterEach(() => {
  cleanup();
  go("/");
});

describe("login screen", () => {
  test("submits the trimmed token once and clears it from the form", async () => {
    const { session, calls } = mockSession();
    let signedIn = 0;
    render(<LoginPage session={session} onSignedIn={() => (signedIn += 1)} />);
    const input = screen.getByLabelText("Admin token") as HTMLInputElement;
    expect(input.type).toBe("password");
    expect(input.autocomplete).toBe("off");
    fireEvent.change(input, { target: { value: "  adm-0123456789abcdef  " } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(signedIn).toBe(1));
    expect(calls.signIn).toEqual(["adm-0123456789abcdef"]);
    expect(input.value).toBe("");
  });

  test("shows an English error and does not call the server for a short token", async () => {
    const { session, calls } = mockSession({ signIn: async () => ({ ok: false, error: "invalid_token" }) });
    render(<LoginPage session={session} onSignedIn={() => {}} />);
    const input = screen.getByLabelText("Admin token");
    fireEvent.change(input, { target: { value: "short" } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    expect((await screen.findByRole("alert")).textContent).toContain("at least 16 characters");
    expect(calls.signIn).toEqual([]);

    fireEvent.change(input, { target: { value: "adm-0123456789abcdef" } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("did not accept this admin token"));
  });

  test("the console app shows the login screen at /login and goes to `next` after sign-in", async () => {
    go(`/login?next=${encodeURIComponent("/data?table=deals")}`);
    const { session } = mockSession();
    const definition = createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] });
    render(<ConsoleApp console={definition} session={session} />);
    expect(screen.getByRole("heading", { name: "Sign in to the console" })).toBeTruthy();
    expect(screen.queryByRole("navigation")).toBeNull();
    fireEvent.change(screen.getByLabelText("Admin token"), { target: { value: "adm-0123456789abcdef" } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(window.location.pathname).toBe("/data"));
    expect(window.location.search).toBe("?table=deals");
    await screen.findByRole("navigation", { name: "Console" });
  });

  test("an external `next` is ignored", async () => {
    go(`/login?next=${encodeURIComponent("//evil.example/x")}`);
    const { session } = mockSession();
    render(<ConsoleApp console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] })} session={session} />);
    fireEvent.change(screen.getByLabelText("Admin token"), { target: { value: "adm-0123456789abcdef" } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(window.location.pathname).toBe("/data"));
  });
});

describe("shell", () => {
  test("mounts the shell and the data browser with English copy", async () => {
    go("/data");
    const { session } = mockSession();
    const definition = createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] });
    render(<ConsoleApp console={definition} session={session} />);

    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser"]);
    expect(links[0]?.getAttribute("aria-current")).toBe("page");
    // One page heading: the data browser's own. The shell does not repeat it.
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["Data browser"]);
    expect(document.title).toBe("Data browser · Vitral console");
    expect(screen.getByRole("img", { name: "Vitral" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Sign out" })).toBeTruthy();

    // The data browser rail lists the fixture tables.
    await screen.findAllByText("deals");
    expect(document.querySelector(".vdb")).not.toBeNull();
  });

  test("edit mode is offered when the engine reports writes", async () => {
    go("/data?table=deals");
    const tables = fixture("tables-response.json", parseTablesResponse);
    const writable: TablesResponse = {
      ...tables,
      tables: tables.tables.map((table) => ({ ...table, access: "normal" as const })),
      capabilities: { writes: true, writeOps: ["patch", "insert", "delete", "replace"], version: true },
    };
    const { session } = mockSession();
    render(<ConsoleApp console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters(writable) })] })} session={session} />);
    const group = await screen.findByRole("group", { name: "Mode" });
    expect(within(group).getByRole("button", { name: "Edit" })).toBeTruthy();
  });

  test("the OSS console mounts at / and redirects to the data browser", async () => {
    go("/");
    const { session } = mockSession();
    render(<ConsoleApp console={createOssConsole({ dataBrowser: { adapters: mockAdapters() } })} session={session} />);
    await waitFor(() => expect(window.location.pathname).toBe("/data"));
    await screen.findByRole("heading", { level: 1, name: "Data browser" });
  });

  test("a host can add a module; navigation and routes follow the registry", async () => {
    go("/data");
    const { session } = mockSession();
    const definition = createConsole({
      modules: [
        dataBrowserModule({ adapters: mockAdapters() }),
        { id: "host:example", title: "Example", path: "/example", render: (context) => <p>Example page at {context.pathname}</p> },
      ],
    });
    render(<ConsoleApp console={definition} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    expect(within(nav).getAllByRole("link").map((link) => link.textContent)).toEqual(["Data browser", "Example"]);
    fireEvent.click(within(nav).getByRole("link", { name: "Example" }));
    expect(await screen.findByText("Example page at /example")).toBeTruthy();
    expect(window.location.pathname).toBe("/example");
    act(() => navigate("/nowhere"));
    expect(await screen.findByRole("heading", { level: 1, name: "Not found" })).toBeTruthy();
    expect(screen.getByText("This page does not exist.")).toBeTruthy();
  });

  test("sign out ends the session and returns to /login", async () => {
    go("/data");
    const { session, calls } = mockSession();
    render(<ConsoleApp console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] })} session={session} />);
    fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(window.location.pathname).toBe("/login"));
    expect(calls.signOut).toBe(1);
    expect(await screen.findByLabelText("Admin token")).toBeTruthy();
  });

  test("the self-host labels are the defaults", async () => {
    go("/data");
    const { session } = mockSession();
    render(<ConsoleApp console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] })} session={session} />);
    await screen.findAllByText("deals");
    expect(document.querySelector(".vc-sidebar-foot")?.textContent).toBe("Self-hosted");
    const badge = document.querySelector(".vc-operator");
    expect(badge?.textContent).toBe("Operator");
    expect(badge?.getAttribute("title")).toBe("Signed in with the admin token");
  });

  test("a host can replace the edition and identity labels", async () => {
    go("/data");
    const { session } = mockSession();
    render(
      <ConsoleApp
        console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] })}
        session={session}
        editionLabel={<span data-testid="edition">Hosted edition</span>}
        identityLabel="ada@example.com"
        identityTitle="Signed in as ada@example.com"
      />,
    );
    await screen.findAllByText("deals");
    expect(screen.getByTestId("edition").textContent).toBe("Hosted edition");
    const badge = document.querySelector(".vc-operator");
    expect(badge?.textContent).toBe("ada@example.com");
    expect(badge?.getAttribute("title")).toBe("Signed in as ada@example.com");
    expect(screen.queryByText("Self-hosted")).toBeNull();
    expect(screen.queryByText("Operator")).toBeNull();
  });

  test("Shell renders the slots on its own too", () => {
    const definition = createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] });
    const { unmount } = render(
      <Shell console={definition} active={null} onSignOut={() => {}}>
        <p>page</p>
      </Shell>,
    );
    expect(screen.getByText("Self-hosted")).toBeTruthy();
    expect(screen.getByText("Operator")).toBeTruthy();
    unmount();
    render(
      <Shell console={definition} active={null} onSignOut={() => {}} editionLabel="Edition X" identityLabel="Member">
        <p>page</p>
      </Shell>,
    );
    expect(screen.getByText("Edition X")).toBeTruthy();
    expect(screen.getByText("Member")).toBeTruthy();
    expect(document.querySelector(".vc-operator")?.getAttribute("title")).toBe(DEFAULT_SHELL_LABELS.identityTitle);
  });

  test("the theme toggle switches data-theme and stores only the theme", async () => {
    go("/data");
    const { session } = mockSession();
    render(<ConsoleApp console={createConsole({ modules: [dataBrowserModule({ adapters: mockAdapters() })] })} session={session} />);
    await screen.findAllByText("deals");
    fireEvent.click(screen.getByRole("button", { name: "Switch to light theme" }));
    expect(document.documentElement.getAttribute("data-theme")).toBe("light");
    expect(document.cookie).toContain("vitral_console_theme=light");
    fireEvent.click(screen.getByRole("button", { name: "Switch to dark theme" }));
    expect(document.documentElement.getAttribute("data-theme")).toBe("dark");
    expect(window.localStorage.length).toBe(0);
  });
});
