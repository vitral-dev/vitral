// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { SessionClient } from "../src/client";
import { ConsoleMessagesProvider } from "../src/i18n";
import { createConsole, type ConsoleModule } from "../src/registry";
import { ossModules } from "../src/oss";
import { ConsoleApp, LockedFeatureCard, Shell, UpgradeToCloudLink } from "../src/ui/shell";
import { CLOUD_FEATURE_IDS, CLOUD_FEATURES, CloudUpsellPage } from "../src/ui/upsell";

const UTM = (campaign: string) => `utm_source=console&utm_medium=upgrade_link&utm_campaign=${campaign}`;

const session: SessionClient = {
  signIn: async () => ({ ok: true, expiresAt: "2026-12-01T08:00:00.000Z" }),
  signOut: async () => {},
  status: async () => ({ authenticated: true }),
};

const home: ConsoleModule = { id: "host:home", title: "Home", path: "/home", render: () => <p>home page</p> };

function go(path: string) {
  window.history.replaceState(null, "", path);
}

function sidebarCta(): HTMLElement | null {
  return document.querySelector(".vc-sidebar-upsell");
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("Vitral Cloud links in the shell", () => {
  test("hidden by default", () => {
    render(
      <Shell console={createConsole({ modules: [home] })} active={null} onSignOut={() => {}}>
        <p>page</p>
      </Shell>,
    );
    expect(sidebarCta()).toBeNull();
    expect(screen.queryByText("Try Vitral Cloud")).toBeNull();
    expect(screen.queryByText("See plans")).toBeNull();
    expect(document.querySelector(".vc-sidebar-foot")?.textContent).toBe("Self-hosted");
  });

  test("hidden by default in ConsoleApp, and ossModules() has no Vitral Cloud section", async () => {
    go("/home");
    render(<ConsoleApp console={createConsole({ modules: [...ossModules().filter((m) => m.id === "logs"), home] })} session={session} />);
    await screen.findByText("home page");
    expect(sidebarCta()).toBeNull();
    const nav = screen.getByRole("navigation", { name: "Console" });
    expect(within(nav).queryByRole("link", { name: "Vitral Cloud" })).toBeNull();
    expect(document.querySelector('a[href*="vitral.dev"]')).toBeNull();
  });

  test("shown when enabled: primary CTA and a secondary See plans link, both outbound with UTM", () => {
    render(
      <Shell console={createConsole({ modules: [home] })} active={null} onSignOut={() => {}} upsell>
        <p>page</p>
      </Shell>,
    );
    const group = screen.getByRole("group", { name: "Vitral Cloud" });
    const [cta, plans] = within(group).getAllByRole("link");
    expect(cta?.textContent).toBe("Try Vitral Cloud");
    expect(cta?.className).toContain("vc-button-primary");
    expect(cta?.getAttribute("href")).toBe(`https://app.vitral.dev/signup?${UTM("cloud")}`);
    expect(plans?.textContent).toBe("See plans");
    expect(plans?.className).not.toContain("vc-button-primary");
    expect(plans?.getAttribute("href")).toBe(`https://vitral.dev/?${UTM("plans")}#plans`);
    for (const link of [cta, plans]) {
      expect(link?.getAttribute("target")).toBe("_blank");
      expect(link?.getAttribute("rel")).toBe("noopener noreferrer");
    }
    // The edition label stays.
    expect(document.querySelector(".vc-sidebar-foot")?.textContent).toBe("Self-hosted");
  });

  test("the plans link follows a Spanish locale", () => {
    render(
      <ConsoleMessagesProvider locale="es-MX">
        <Shell console={createConsole({ modules: [home] })} active={null} onSignOut={() => {}} upsell>
          <p>page</p>
        </Shell>
      </ConsoleMessagesProvider>,
    );
    expect(screen.getByRole("link", { name: "See plans" }).getAttribute("href")).toBe(`https://vitral.dev/es/?${UTM("plans")}#plans`);
  });

  test("the self-host setup: ossModules({ upsell: true }) adds the section last in the navigation, and it renders", async () => {
    go("/cloud");
    const definition = createConsole({ modules: [home, ...ossModules({ upsell: true }).filter((m) => m.path === "/cloud")] });
    render(<ConsoleApp console={definition} session={session} upsell />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    expect(within(nav).getAllByRole("link").map((link) => link.textContent)).toEqual(["Home", "Vitral Cloud"]);
    expect(await screen.findByRole("heading", { level: 1, name: "Vitral Cloud" })).toBeTruthy();
    await waitFor(() => expect(document.title).toBe("Vitral Cloud · Vitral console"));
    expect(sidebarCta()).not.toBeNull();
    fireEvent.click(within(nav).getByRole("link", { name: "Home" }));
    expect(await screen.findByText("home page")).toBeTruthy();
  });

  test("the section title follows the catalog", () => {
    go("/cloud");
    const definition = createConsole({ modules: [home, ...ossModules({ upsell: true }).filter((m) => m.path === "/cloud")] });
    render(
      <ConsoleMessagesProvider messages={{ upsell: { title: "Nube" } }}>
        <ConsoleApp console={definition} session={session} upsell />
      </ConsoleMessagesProvider>,
    );
    const nav = screen.getByRole("navigation", { name: "Console" });
    expect(within(nav).getByRole("link", { name: "Nube" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 1, name: "Nube" })).toBeTruthy();
  });
});

describe("Vitral Cloud section", () => {
  test("renders a locked card for each of the five products", () => {
    render(<CloudUpsellPage />);
    const list = screen.getByRole("list", { name: "Products on Vitral Cloud" });
    const cards = within(list).getAllByRole("article");
    expect(cards.map((card) => card.getAttribute("data-feature"))).toEqual([...CLOUD_FEATURE_IDS]);
    for (const [index, card] of cards.entries()) {
      const feature = CLOUD_FEATURES[index]!;
      expect(within(card).getByRole("heading", { level: 2 }).textContent).toBe(feature.name);
      expect(within(card).getByText("Vitral Cloud product")).toBeTruthy();
      const text = card.querySelector(".vc-cloud-card-text")?.textContent ?? "";
      expect(text.length).toBeGreaterThan(10);
      const link = within(card).getByRole("link");
      const url = new URL(link.getAttribute("href") ?? "");
      expect(url.searchParams.get("utm_campaign")).toBe(feature.id);
      expect(link.getAttribute("rel")).toBe("noopener noreferrer");
      expect(link.getAttribute("aria-label")).toContain(feature.name);
      expect(link.getAttribute("aria-label")).toContain("(opens in a new tab)");
    }
    // The page's own actions.
    const actions = document.querySelector(".vc-cloud-actions");
    expect(actions && within(actions as HTMLElement).getAllByRole("link").map((link) => link.textContent)).toEqual(["Try Vitral Cloud", "See plans"]);
  });

  test("cards link to the docs or to sign-up, per the catalog", () => {
    const hrefs: Record<string, string> = {};
    for (const id of CLOUD_FEATURE_IDS) {
      const { unmount } = render(<LockedFeatureCard feature={id} />);
      hrefs[id] = screen.getByRole("link").getAttribute("href") ?? "";
      unmount();
    }
    expect(hrefs).toEqual({
      "whatsapp-api": `https://docs.vitral.dev/whatsapp/?${UTM("whatsapp-api")}`,
      channels: `https://docs.vitral.dev/channels/?${UTM("channels")}`,
      knowledge: `https://app.vitral.dev/signup?${UTM("knowledge")}`,
      "si-gateway": `https://app.vitral.dev/signup?${UTM("si-gateway")}`,
      "connected-flows": `https://app.vitral.dev/signup?${UTM("connected-flows")}`,
    });
  });

  test("the copy has no prices, plan names, dates, limits, or availability promises", () => {
    render(<CloudUpsellPage />);
    const text = document.body.textContent ?? "";
    expect(text).toContain("Durable integrations and workflows on Vitral Cloud.");
    for (const pattern of [/[$€£]\s*\d/, /\d+\s*(%|\/\s*mo|per month)/i, /\b(free|pro|team|enterprise|starter|business plan)\b/i, /\b(20\d\d|coming soon|beta|generally available|GA\b|launch)/i, /\b(limit|quota|unlimited)\b/i, /\b(available on|runs? on vitral cloud)\b/i]) {
      expect(text).not.toMatch(pattern);
    }
  });

  test("UpgradeToCloudLink defaults to the sign-up page and the cloud campaign", () => {
    render(<UpgradeToCloudLink />);
    const link = screen.getByRole("link", { name: "Try Vitral Cloud" });
    expect(link.getAttribute("href")).toBe(`https://app.vitral.dev/signup?${UTM("cloud")}`);
    expect(link.className).toContain("vc-button-primary");
  });
});
